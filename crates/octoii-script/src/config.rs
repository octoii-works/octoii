//! Confined script snapshots and the side-effect-free configuration dry run.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Write},
    os::fd::AsFd,
    os::unix::fs::MetadataExt,
    path::{Component, Path},
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering},
};

use octoii_core::schedule::{SchedulePolicy, ScheduleSpec, ScheduleTarget, Trigger};
use rustix::{
    fs::{AtFlags, Dir, FileType, Mode, OFlags, fsync, open, openat, renameat, statat, unlinkat},
    io::Errno,
};
use serde::{Deserialize, Serialize};

use crate::{
    EntryPoint, Host, Limits, ModuleCatalog, Progress, RunOptions, Script, Settlement,
    SettlementOutcome, SourceFormat, Thrown, prepare, valid_module_component,
};

const ENTRY: &str = "scripts/init.ts";
pub const MAX_SOURCE_BYTES: usize = 64 * 1024;
const MAX_TOTAL_SOURCE: usize = 512 * 1024;
const MAX_MODULES: usize = 64;
const MAX_DIRECTORY_ENTRIES: usize = 512;
const MAX_DEPTH: usize = 8;
const MAX_SHORTCUTS: usize = 16;
const MAX_PICKERS: usize = 8;
const MAX_PICKER_ITEMS: usize = 32;
const MAX_SCHEDULES: usize = 32;
const MAX_REGISTRATIONS: usize = MAX_SHORTCUTS + MAX_PICKERS + MAX_SCHEDULES;
const FUNCTIONS: &[&str] = &["config.shortcut", "config.picker", "config.schedule"];
const ACTIONS: &[&str] = &[
    "chrome.focus",
    "chrome.show_navigation",
    "chrome.sidebar",
    "chrome.toggle_layout",
    "pane.balance",
    "pane.focus_next",
    "pane.focus_prev",
    "pane.zoom",
    "peek.close",
    "radar.toggle",
    "session.overview",
];

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceLocation {
    pub path: String,
    pub line: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShortcutRegistration {
    pub chord: String,
    pub action: String,
    pub source: SourceLocation,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PickerItem {
    pub label: String,
    pub action: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PickerRegistration {
    pub id: String,
    pub title: String,
    pub items: Vec<PickerItem>,
    pub source: SourceLocation,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScheduleRegistration {
    pub id: String,
    pub spec: ScheduleSpec,
    pub source: SourceLocation,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CheckedConfig {
    pub digest: [u8; 32],
    pub shortcuts: Vec<ShortcutRegistration>,
    pub pickers: Vec<PickerRegistration>,
    pub schedules: Vec<ScheduleRegistration>,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(String);

impl ConfigError {
    pub fn diagnostic(&self) -> String {
        self.0.clone()
    }

    fn new(message: impl AsRef<str>) -> Self {
        let safe: String = message
            .as_ref()
            .chars()
            .map(|ch| if unsafe_text(ch) { ' ' } else { ch })
            .take(280)
            .collect();
        Self(safe.split_whitespace().collect::<Vec<_>>().join(" "))
    }

    fn thrown(error: Thrown) -> Self {
        Self::new(format!(
            "{} {}",
            error.message,
            error.stack.lines().next().unwrap_or("")
        ))
    }
}

fn unsafe_text(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// The checked configuration currently in use. Reload checks the exact approved digest first.
#[derive(Default)]
pub struct ScriptConfig(CheckedConfig);

impl ScriptConfig {
    pub fn current(&self) -> &CheckedConfig {
        &self.0
    }

    pub fn reload(&mut self, root: &Path, approved_digest: [u8; 32]) -> Result<bool, ConfigError> {
        let checked = check_graph(root)?;
        if checked.digest != approved_digest {
            return Err(ConfigError::new("Script edits await review"));
        }
        Ok(self.activate(checked))
    }

    /// Install an immutable snapshot after the host has authorized this exact digest.
    pub fn activate(&mut self, checked: CheckedConfig) -> bool {
        if self.0.digest == checked.digest {
            return false;
        }
        self.0 = checked;
        true
    }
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
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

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
                let file = File::from(
                    openat(&directory, file, FILE_FLAGS, Mode::empty())
                        .map_err(|error| path_error(&path, error))?,
                );
                let metadata = file.metadata().map_err(|error| path_error(&path, error))?;
                if !metadata.is_file() || metadata.nlink() != 1 {
                    return Err(ConfigError::new(
                        "A script module must be a regular file without hard links",
                    ));
                }
                let mut source = String::new();
                file.take((MAX_SOURCE_BYTES + 1) as u64)
                    .read_to_string(&mut source)
                    .map_err(|error| path_error(&path, error))?;
                *size += source.len();
                if source.len() > MAX_SOURCE_BYTES || *size > MAX_TOTAL_SOURCE {
                    return Err(ConfigError::new("scripts/ exceeds its source budget"));
                }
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
    let mut catalog = ModuleCatalog {
        relative: true,
        ..ModuleCatalog::default()
    };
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
            let prepared = prepare(source, SourceFormat::TypeScript, EntryPoint::Module, name)
                .map_err(ConfigError::thrown)?;
            catalog.sources.insert(name.clone(), prepared);
        }
    }
    let mut checked = CheckedConfig::default();
    if let Some(entry) = sources.get(ENTRY) {
        dry_run(entry, Rc::new(catalog), &mut checked)?;
    }
    let wire = serde_json::to_vec(&checked).map_err(|error| ConfigError::new(error.to_string()))?;
    hash.update(&wire);
    checked.digest = *hash.finalize().as_bytes();
    Ok(checked)
}

fn dry_run(
    entry: &str,
    modules: Rc<ModuleCatalog>,
    checked: &mut CheckedConfig,
) -> Result<(), ConfigError> {
    let host = Host {
        namespace: "octoii",
        functions: FUNCTIONS,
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
            Progress::Threw(error) => return Err(ConfigError::thrown(error)),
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
            checked.register(&call.function, &call.arguments, source)?;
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShortcutInput {
    chord: String,
    action: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PickerInput {
    id: String,
    title: String,
    items: Vec<PickerItem>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleInput {
    id: String,
    session: String,
    title: String,
    host: Option<String>,
    trigger: Trigger,
    target: ScheduleTarget,
    #[serde(default)]
    policy: SchedulePolicy,
}

impl CheckedConfig {
    fn register(
        &mut self,
        function: &str,
        arguments: &str,
        source: SourceLocation,
    ) -> Result<(), ConfigError> {
        let invalid =
            |reason| ConfigError::new(format!("{}:{} {reason}", source.path, source.line));
        match function {
            "config.shortcut" => {
                let input: ShortcutInput =
                    serde_json::from_str(arguments).map_err(|_| invalid("Invalid shortcut"))?;
                let key = input.chord.strip_prefix("mod+alt+").map(str::as_bytes);
                if !matches!(key, Some([key]) if key.is_ascii_lowercase()) {
                    return Err(invalid("Use mod+alt+ followed by a lowercase letter"));
                }
                if !ACTIONS.contains(&input.action.as_str())
                    || self
                        .shortcuts
                        .iter()
                        .any(|entry| entry.chord == input.chord)
                    || self.shortcuts.len() == MAX_SHORTCUTS
                {
                    return Err(invalid(
                        "Unsupported action, duplicate shortcut, or too many shortcuts",
                    ));
                }
                self.shortcuts.push(ShortcutRegistration {
                    chord: input.chord,
                    action: input.action,
                    source,
                });
            }
            "config.picker" => {
                let input: PickerInput =
                    serde_json::from_str(arguments).map_err(|_| invalid("Invalid picker"))?;
                if !valid_id(&input.id)
                    || !valid_label(&input.title)
                    || input.items.is_empty()
                    || input.items.len() > MAX_PICKER_ITEMS
                    || self.pickers.len() == MAX_PICKERS
                    || self.pickers.iter().any(|picker| picker.id == input.id)
                    || input.items.iter().any(|item| {
                        !valid_label(&item.label) || !ACTIONS.contains(&item.action.as_str())
                    })
                {
                    return Err(invalid(
                        "Invalid picker ID, duplicate picker, unsupported item, or picker limit exceeded",
                    ));
                }
                self.pickers.push(PickerRegistration {
                    id: input.id,
                    title: input.title,
                    items: input.items,
                    source,
                });
            }
            "config.schedule" => {
                let input: ScheduleInput =
                    serde_json::from_str(arguments).map_err(|_| invalid("Invalid schedule"))?;
                if !valid_id(&input.id)
                    || !valid_label(&input.title)
                    || self.schedules.len() == MAX_SCHEDULES
                    || self.schedules.iter().any(|entry| entry.id == input.id)
                {
                    return Err(invalid(
                        "Invalid or duplicate schedule ID or schedule limit exceeded",
                    ));
                }
                let spec = ScheduleSpec {
                    session: input
                        .session
                        .parse()
                        .map_err(|_| invalid("Expected a hex Session ID"))?,
                    title: input.title,
                    host: input
                        .host
                        .as_deref()
                        .map(str::parse)
                        .transpose()
                        .map_err(|_| invalid("Expected a hex Host ID"))?,
                    trigger: input.trigger,
                    target: input.target,
                    policy: input.policy,
                };
                spec.validate(0, false).map_err(|error| {
                    ConfigError::new(format!("{}:{} {error}", source.path, source.line))
                })?;
                if let ScheduleTarget::Script { source: body } = &spec.target {
                    prepare(
                        body,
                        SourceFormat::TypeScript,
                        EntryPoint::AsyncBody,
                        &source.path,
                    )
                    .map_err(ConfigError::thrown)?;
                }
                self.schedules.push(ScheduleRegistration {
                    id: input.id,
                    spec,
                    source,
                });
            }
            _ => return Err(invalid("Unknown config registration")),
        }
        Ok(())
    }
}

fn valid_id(id: &str) -> bool {
    id.len() <= 48 && valid_module_component(id)
}

fn valid_label(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= 160 && !text.chars().any(unsafe_text)
}

/// TypeScript declarations for the configuration VM, also used by `config check`.
pub fn declarations() -> String {
    let actions = ACTIONS
        .iter()
        .map(|id| format!("\"{id}\""))
        .collect::<Vec<_>>()
        .join(" | ");
    include_str!("config.d.ts").replace("__ACTION_IDS__", &actions)
}

/// Replace the generated declarations inside an existing scripts directory.
pub fn write_declarations(root: &Path) -> Result<(), ConfigError> {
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
        assert_eq!(candidate.shortcuts[0].source.line, 3);
        assert_eq!(candidate.pickers[0].source.path, "scripts/parts/picker.ts");
        assert_eq!(candidate.pickers[0].source.line, 2);
        assert_eq!(candidate.schedules[0].id, "remind");

        let mut active = ScriptConfig::default();
        assert!(active.reload(root, candidate.digest).unwrap());
        let revised = "export const title: string = 'New title';";
        let preview = preview_overlay(root, Path::new("shared.ts"), Some(revised)).unwrap();
        assert_eq!(active.current(), &candidate);
        assert_ne!(candidate.digest, preview.digest);
        assert!(
            fs::read_to_string(root.join("shared.ts"))
                .unwrap()
                .contains("Navigation")
        );
        fs::write(root.join("shared.ts"), revised).unwrap();
        assert!(active.reload(root, candidate.digest).is_err());
        assert_eq!(active.current(), &candidate);
        assert!(active.reload(root, preview.digest).unwrap());
        assert_eq!(active.current().pickers[0].title, "New title");
        fs::write(root.join("init.ts"), "throw new Error('bad config');").unwrap();
        assert!(active.reload(root, candidate.digest).is_err());
        assert_eq!(active.current(), &preview);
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
