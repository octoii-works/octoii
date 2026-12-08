//! Confined script snapshots and deterministic configuration evaluation.

mod approval;
pub(in crate::manager) use approval::ScriptChange;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Write},
    os::fd::AsFd,
    os::unix::fs::MetadataExt,
    path::{Component, Path},
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering},
};

use octoii_core::schedule::ScheduleTarget;
use octoii_protocol::config::{
    CheckedConfig, ConfigError, MAX_REGISTRATIONS, MAX_SOURCE_BYTES, REGISTRATION_FUNCTIONS,
    SourceLocation, declarations, valid_module_component,
};
use octoii_sandbox::fs::read_regular_bounded_checked;
use octoii_script::{
    EntryPoint, Host, Limits, ModuleLoader, ModuleSource, Progress, RunOptions, Script, Settlement,
    SettlementOutcome, SourceFormat, Thrown,
};
use rustix::{
    fs::{AtFlags, Dir, FileType, Mode, OFlags, fsync, open, openat, renameat, statat, unlinkat},
    io::Errno,
};

const ENTRY: &str = "scripts/init.ts";
const MAX_TOTAL_SOURCE: usize = 512 * 1024;
const MAX_MODULES: usize = 64;
const MAX_DIRECTORY_ENTRIES: usize = 512;
const MAX_DEPTH: usize = 8;

#[derive(Debug, Default)]
struct ConfigModules(BTreeMap<String, ModuleSource>);

impl ModuleLoader for ConfigModules {
    fn resolve(&self, importer: &str, requested: &str) -> Option<String> {
        if !(requested.starts_with("./") || requested.starts_with("../")) || requested.len() > 240 {
            return None;
        }
        let importer = importer.strip_prefix("scripts/")?;
        let mut parts = importer
            .rsplit_once('/')
            .into_iter()
            .flat_map(|(parent, _)| parent.split('/'))
            .collect::<Vec<_>>();
        for part in requested.split('/') {
            match part {
                "." => {}
                ".." if parts.pop().is_some() => {}
                part if valid_module_component(part) => parts.push(part),
                _ => return None,
            }
        }
        if !is_source(parts.last()?) {
            return None;
        }
        let path = format!("scripts/{}", parts.join("/"));
        (path.len() < 256).then_some(path)
    }

    fn load(&self, canonical_specifier: &str) -> Result<ModuleSource, Thrown> {
        self.0
            .get(canonical_specifier)
            .cloned()
            .ok_or_else(|| Thrown {
                name: "ReferenceError".into(),
                message: "module is outside the frozen configuration snapshot".into(),
                stack: String::new(),
                tool_error: None,
            })
    }
}

fn script_error(error: Thrown) -> ConfigError {
    ConfigError::new(format!(
        "{} {}",
        error.message,
        error.stack.lines().next().unwrap_or("")
    ))
}

pub fn check_graph(root: &Path) -> Result<CheckedConfig, ConfigError> {
    evaluate(&snapshot(root)?)
}

/// Check the result of changing one relative source without editing the disk.
pub fn preview_overlay(
    root: &Path,
    relative: &Path,
    contents: Option<&str>,
) -> Result<CheckedConfig, ConfigError> {
    let name = source_name(relative)?;
    let mut sources = snapshot(root)?;
    if let Some(contents) = contents {
        if contents.len() > MAX_SOURCE_BYTES {
            return Err(ConfigError::new("Each script has a 64 KiB source limit"));
        }
        sources.insert(name, contents.into());
    } else {
        sources.remove(&name);
    }
    evaluate(&sources)
}

type Sources = BTreeMap<String, String>;

fn source_name(relative: &Path) -> Result<String, ConfigError> {
    let invalid = || ConfigError::new("Use a relative .ts source path within scripts/");
    let parts = relative
        .components()
        .map(|part| match part {
            Component::Normal(name) => name
                .to_str()
                .filter(|name| valid_module_component(name))
                .ok_or_else(invalid),
            _ => Err(invalid()),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let name = format!("scripts/{}", parts.join("/"));
    if parts.len() <= MAX_DEPTH + 1
        && name.len() < 256
        && is_source(&name)
        && relative.to_str() == Some(&name["scripts/".len()..])
    {
        Ok(name)
    } else {
        Err(invalid())
    }
}

fn is_source(name: &str) -> bool {
    name.ends_with(".ts") && !name.ends_with(".d.ts")
}

const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn snapshot(root: &Path) -> Result<Sources, ConfigError> {
    let mut sources = Sources::new();
    let directory = match open(root, DIRECTORY_FLAGS, Mode::empty()) {
        Ok(directory) => directory,
        Err(Errno::NOENT) => return Ok(sources),
        Err(error) => return Err(path_error("scripts/", error)),
    };
    walk(directory, "scripts", 0, &mut 0, &mut 0, &mut sources)?;
    Ok(sources)
}

fn walk(
    directory: impl AsFd,
    parent: &str,
    depth: usize,
    scanned: &mut usize,
    size: &mut usize,
    sources: &mut Sources,
) -> Result<(), ConfigError> {
    if depth > MAX_DEPTH {
        return Err(ConfigError::new(
            "scripts/ exceeds its directory depth limit",
        ));
    }
    let entries = Dir::read_from(&directory).map_err(|error| path_error(parent, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| path_error(parent, error))?;
        let file = entry.file_name();
        if matches!(file.to_bytes(), b"." | b"..") {
            continue;
        }
        *scanned += 1;
        if *scanned > MAX_DIRECTORY_ENTRIES {
            return Err(ConfigError::new("scripts/ has too many directory entries"));
        }
        let name = file
            .to_str()
            .map_err(|_| ConfigError::new("Invalid filename in scripts/"))?;
        if !valid_module_component(name) {
            return Err(ConfigError::new("Invalid filename in scripts/"));
        }
        let path = format!("{parent}/{name}");
        let mode = statat(&directory, file, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|error| path_error(&path, error))?
            .st_mode;
        match FileType::from_raw_mode(mode) {
            FileType::Directory => {
                let nested = openat(&directory, file, DIRECTORY_FLAGS, Mode::empty())
                    .map_err(|error| path_error(&path, error))?;
                walk(nested, &path, depth + 1, scanned, size, sources)?;
            }
            FileType::RegularFile if is_source(name) => {
                if path.len() >= 256 || sources.len() >= MAX_MODULES {
                    return Err(ConfigError::new(
                        "scripts/ exceeds its module or filename limit",
                    ));
                }
                let limit = MAX_SOURCE_BYTES.min(MAX_TOTAL_SOURCE - *size);
                let bytes = read_regular_bounded_checked(
                    directory.as_fd(),
                    Path::new(name),
                    limit,
                    |metadata| {
                        if metadata.nlink() != 1 {
                            return Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "a script module must be a regular file without hard links",
                            ));
                        }
                        Ok(())
                    },
                )
                .map_err(|error| {
                    if error.kind() == io::ErrorKind::InvalidData {
                        ConfigError::new("scripts/ exceeds its source budget")
                    } else {
                        path_error(&path, error)
                    }
                })?;
                let source = String::from_utf8(bytes).map_err(|error| path_error(&path, error))?;
                *size += source.len();
                sources.insert(path, source);
            }
            FileType::Symlink => return Err(path_error(&path, "symbolic links are forbidden")),
            FileType::RegularFile => {}
            _ => return Err(path_error(&path, "expected a regular file or directory")),
        }
    }
    Ok(())
}

fn path_error(path: &str, error: impl std::fmt::Display) -> ConfigError {
    ConfigError::new(format!("{path}: {error}"))
}

fn evaluate(sources: &Sources) -> Result<CheckedConfig, ConfigError> {
    if sources.len() > MAX_MODULES
        || sources.values().map(String::len).sum::<usize>() > MAX_TOTAL_SOURCE
    {
        return Err(ConfigError::new(
            "scripts/ exceeds its module or source budget",
        ));
    }
    let mut modules = ConfigModules::default();
    let mut filenames = BTreeSet::new();
    let mut hash = blake3::Hasher::new_derive_key("octoii/v1/checked-script-config");
    for (name, source) in sources {
        if !filenames.insert(name.to_ascii_lowercase()) {
            return Err(path_error(name, "case-insensitive module name collision"));
        }
        hash.update(&(name.len() as u64).to_le_bytes());
        hash.update(name.as_bytes());
        hash.update(&(source.len() as u64).to_le_bytes());
        hash.update(source.as_bytes());
        if name != ENTRY {
            let prepared = ModuleSource::prepare(source, SourceFormat::TypeScript, name)
                .map_err(script_error)?;
            modules.0.insert(name.clone(), prepared);
        }
    }
    let mut checked = CheckedConfig::default();
    if let Some(entry) = sources.get(ENTRY) {
        dry_run(entry, Rc::new(modules), &mut checked)?;
    }
    let wire = serde_json::to_vec(&checked).map_err(|error| ConfigError::new(error.to_string()))?;
    hash.update(&wire);
    checked.digest = *hash.finalize().as_bytes();
    Ok(checked)
}

fn dry_run(
    entry: &str,
    modules: Rc<ConfigModules>,
    checked: &mut CheckedConfig,
) -> Result<(), ConfigError> {
    let host = Host {
        namespace: "octoii",
        functions: REGISTRATION_FUNCTIONS,
        limits: Limits {
            memory_max: 8 << 20,
            steps_max: 20_000,
        },
        seed: 0,
        search: None,
    };
    let (mut script, mut progress) = Script::start_configured(
        entry,
        &host,
        RunOptions {
            format: SourceFormat::TypeScript,
            entry: EntryPoint::Module,
            modules: Some(modules),
            module_name: Some(ENTRY),
            ..RunOptions::default()
        },
        0,
    );
    let mut registered = 0;
    loop {
        let calls = match progress {
            Progress::Returned(None) if script.call_cursor() as usize == registered => {
                return Ok(());
            }
            Progress::Returned(None) => {
                return Err(ConfigError::new("Await every config registration"));
            }
            Progress::Returned(Some(_)) => {
                return Err(ConfigError::new(
                    "Register configuration through octoii.config",
                ));
            }
            Progress::Waiting(calls) if !calls.is_empty() => calls,
            Progress::Threw(error) => return Err(script_error(error)),
            _ => {
                return Err(ConfigError::new(
                    "Configuration dry run exceeded its execution budget",
                ));
            }
        };
        registered += calls.len();
        if registered > MAX_REGISTRATIONS {
            return Err(ConfigError::new("Too many config registrations"));
        }
        let mut settled = Vec::new();
        for call in calls {
            let (line, _) = script
                .call_location(call.id)
                .ok_or_else(|| ConfigError::new("Missing registration location"))?;
            let path = script
                .call_source(call.id)
                .ok_or_else(|| ConfigError::new("Missing registration path"))?;
            let source = SourceLocation {
                path,
                line: line as usize,
            };
            let next_schedule = checked.schedules.len();
            checked.register(&call.function, &call.arguments, source)?;
            if let Some(schedule) = checked.schedules.get(next_schedule)
                && let ScheduleTarget::Script { source } = &schedule.spec.target
            {
                octoii_script::validate_source(
                    source,
                    SourceFormat::TypeScript,
                    EntryPoint::AsyncBody,
                    &schedule.source.path,
                )
                .map_err(script_error)?;
            }
            settled.push(Settlement {
                id: call.id,
                outcome: SettlementOutcome::Fulfilled("null"),
            });
        }
        progress = script
            .settle(&settled, 0)
            .map_err(|error| ConfigError::new(error.to_string()))?;
    }
}

/// Replace the generated declarations inside an existing scripts directory.
fn write_declarations(root: &Path) -> Result<(), ConfigError> {
    static NEXT_FILE: AtomicUsize = AtomicUsize::new(0);
    const NAME: &str = "octoii.d.ts";
    let directory = open(root, DIRECTORY_FLAGS, Mode::empty())
        .map_err(|error| path_error("scripts/", error))?;
    let temporary = format!(
        ".octoii.d.ts-{}-{}",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::Relaxed)
    );
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut file = File::from(
        openat(
            &directory,
            temporary.as_str(),
            flags,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|error| path_error(NAME, error))?,
    );
    let result = (|| {
        file.write_all(declarations().as_bytes())
            .map_err(|error| path_error(NAME, error))?;
        file.sync_all().map_err(|error| path_error(NAME, error))?;
        renameat(&directory, temporary.as_str(), &directory, NAME)
            .map_err(|error| path_error(NAME, error))?;
        fsync(&directory).map_err(|error| path_error(NAME, error))
    })();
    if result.is_err() {
        // The temporary file cannot be the installed declarations.
        let _ = unlinkat(&directory, temporary.as_str(), AtFlags::empty());
    }
    result
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::*;

    #[test]
    fn relative_imports_register_typed_config_at_the_actual_source_location() {
        let scripts = tempfile::tempdir().unwrap();
        let root = scripts.path();
        fs::create_dir(root.join("parts")).unwrap();
        fs::write(
            root.join("shared.ts"),
            "export const title: string = 'Navigation';",
        )
        .unwrap();
        fs::write(root.join("parts/picker.ts"), "import { title } from '../shared.ts';\nawait octoii.config.picker({id: 'navigation', title, items: [{label:'Show', action: 'chrome.show_navigation'}]});").unwrap();
        fs::write(root.join("init.ts"), r#"
            import './parts/picker.ts';
            await octoii.config.shortcut({chord: 'mod+alt+n', action: 'chrome.show_navigation'});
            await octoii.config.schedule({id: 'remind', session: '10101010101010101010101010101010',
                title: 'Reminder', trigger: {Once: {at_ms: 1000}}, target: {Notify: {title: 'Time', body: ''}}});
        "#).unwrap();
        let candidate = check_graph(root).unwrap();
        assert_eq!(
            hex::encode(candidate.digest),
            "6614572b6ae6fc49a78539f547145a9046c8c3e031eb8e68bb7f70c788d65a9e",
        );
        assert_eq!(candidate.shortcuts[0].source.line, 3);
        assert_eq!(candidate.pickers[0].source.path, "scripts/parts/picker.ts");
        assert_eq!(candidate.pickers[0].source.line, 2);
        assert_eq!(candidate.schedules[0].id, "remind");

        let revised = "export const title: string = 'New title';";
        let preview = preview_overlay(root, Path::new("shared.ts"), Some(revised)).unwrap();
        assert_eq!(check_graph(root).unwrap(), candidate);
        assert_ne!(candidate.digest, preview.digest);
        fs::write(root.join("shared.ts"), revised).unwrap();
        assert_eq!(check_graph(root).unwrap(), preview);
        assert_eq!(preview.pickers[0].title, "New title");
    }

    #[test]
    fn imports_and_overlays_cannot_escape_the_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("scripts");
        fs::create_dir(&root).unwrap();
        let outside = directory.path().join("outside.ts");
        fs::write(&outside, "export const outside = true;").unwrap();
        for bad in [
            "../outside.ts",
            "/outside.ts",
            "file:/outside.ts",
            "outside.ts",
            "./octoii.d.ts",
        ] {
            fs::write(root.join("init.ts"), format!("import '{bad}';")).unwrap();
            assert!(check_graph(&root).is_err(), "unexpected import {bad}");
        }
        assert!(preview_overlay(&root, Path::new("../outside.ts"), Some("")).is_err());
        assert!(preview_overlay(&root, Path::new("./init.ts"), Some("")).is_err());
        fs::write(root.join("init.ts"), "import './linked.ts';").unwrap();
        symlink(&outside, root.join("linked.ts")).unwrap();
        assert!(check_graph(&root).is_err());
        fs::remove_file(root.join("linked.ts")).unwrap();
        fs::hard_link(outside, root.join("linked.ts")).unwrap();
        assert!(check_graph(&root).is_err());
    }

    #[test]
    fn generated_types_describe_the_registrations_without_changing_the_digest() {
        let scripts = tempfile::tempdir().unwrap();
        let root = scripts.path();
        let checked = check_graph(root).unwrap();
        write_declarations(root).unwrap();
        let generated = fs::read_to_string(root.join("octoii.d.ts")).unwrap();
        assert_eq!(generated, declarations());
        assert!(generated.contains("\"chrome.show_navigation\""));
        assert!(generated.contains("schedule(value: Schedule): Promise<null>"));
        assert_eq!(check_graph(root).unwrap(), checked);
    }

    #[test]
    fn dry_run_rejects_effects_and_unawaited_registrations() {
        let directory = tempfile::tempdir().unwrap();
        for source in [
            "await octoii.proc.spawn({});",
            "octoii.config.shortcut({chord: 'mod+alt+a', action: 'peek.close'});",
            "await octoii.config.shortcut({chord: 'enter', action: 'peek.close'});",
            "await octoii.config.shortcut({chord: 'mod+alt+a', action: 'proc.mode_cycle'});",
            "while (true) {}",
        ] {
            let error =
                preview_overlay(directory.path(), Path::new("init.ts"), Some(source)).unwrap_err();
            assert_eq!(error.diagnostic().lines().count(), 1);
        }
    }
}
