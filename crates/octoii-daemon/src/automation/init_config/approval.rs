//! Apply only a validated, explicitly reviewed extension graph.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Write},
    os::fd::AsFd,
    os::unix::fs::MetadataExt,
    path::{Component, Path},
};

use nix::{
    fcntl::{OFlag, open, openat, renameat},
    sys::stat::Mode,
    unistd::{UnlinkatFlags, geteuid, unlinkat},
};
use octoii_core::GateError;
use octoii_protocol::config::CheckedConfig;
use octoii_sandbox::fs::read_regular_bounded_checked;
use serde::{Deserialize, Serialize};

use super::{check_graph, preview_overlay};
use crate::{error::DaemonError, store::host_error};

type Result<T> = std::result::Result<T, DaemonError>;

const EDIT_LIMIT: usize = 16 * 1024;

#[derive(Serialize, Deserialize)]
pub(crate) struct ScriptChange {
    relative: String,
    previous: Option<String>,
    contents: Option<String>,
    checked: [u8; 32],
}

impl ScriptChange {
    pub(crate) fn propose(
        root: &Path,
        relative: String,
        contents: Option<String>,
    ) -> Result<(Self, CheckedConfig)> {
        if contents
            .as_ref()
            .is_some_and(|contents| contents.len() > EDIT_LIMIT || contents.contains('\0'))
        {
            return Err(GateError::InvalidRequest(
                "extension edit exceeds its size limit or contains NUL".into(),
            )
            .into());
        }
        let previous = script_file(root, &relative)?.read()?;
        if previous == contents {
            return Err(GateError::InvalidRequest(
                "extension edit does not change the file".into(),
            )
            .into());
        }
        let checked =
            preview_overlay(root, Path::new(&relative), contents.as_deref()).map_err(host_error)?;
        Ok((
            Self {
                relative,
                previous,
                contents,
                checked: checked.digest,
            },
            checked,
        ))
    }

    pub(crate) fn verify(&self, root: &Path) -> Result<CheckedConfig> {
        if script_file(root, &self.relative)?.read()? != self.previous {
            return Err(GateError::InvalidRequest("script changed after review".into()).into());
        }
        let checked = preview_overlay(root, Path::new(&self.relative), self.contents.as_deref())
            .map_err(host_error)?;
        if checked.digest != self.checked {
            return Err(
                GateError::InvalidRequest("script dependency changed after review".into()).into(),
            );
        }
        Ok(checked)
    }

    pub(crate) fn apply(&self, root: &Path) -> Result<()> {
        self.verify(root)?;
        let path = script_file(root, &self.relative)?;
        if path.read()? != self.previous {
            return Err(GateError::InvalidRequest("script changed after review".into()).into());
        }
        path.replace(self.contents.as_deref()).map_err(host_error)?;
        if check_graph(root).map_err(host_error)?.digest != self.checked {
            return Err(GateError::InvalidRequest(
                "script graph changed during the approved edit".into(),
            )
            .into());
        }
        Ok(())
    }

    pub(crate) fn review_text(&self) -> String {
        let previous = self
            .previous
            .as_ref()
            .map(|source| blake3::hash(source.as_bytes()));
        let previous =
            previous.map_or_else(|| "absent".into(), |digest| digest.to_hex().to_string());
        let mut text = format!(
            "Extension edit {}\nCurrent source {}\nChecked graph {}",
            self.relative,
            previous,
            hex::encode(self.checked)
        );
        for (header, prefix, body) in [
            ("--- current", '-', self.previous.as_deref()),
            ("+++ proposed", '+', self.contents.as_deref()),
        ] {
            if let Some(body) = body {
                text.push('\n');
                text.push_str(header);
                for line in body.lines() {
                    text.push('\n');
                    text.push(prefix);
                    text.push_str(line);
                }
            }
        }
        text
    }
}

fn script_file<'a>(root: &Path, relative: &'a str) -> Result<ScriptFile<'a>> {
    let relative_path = Path::new(relative);
    if relative.len() > 240
        || !relative.ends_with(".ts")
        || relative.ends_with(".d.ts")
        || !relative
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
    {
        return Err(
            GateError::InvalidRequest("expected a relative extension .ts path".into()).into(),
        );
    }
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mut directory = File::from(open(root, flags, Mode::empty()).map_err(host_error)?);
    check_script_directory(&directory)?;
    let mut components = relative_path.components().peekable();
    while let Some(Component::Normal(name)) = components.next() {
        if components.peek().is_none() {
            return Ok(ScriptFile { directory, name });
        }
        directory = File::from(openat(&directory, name, flags, Mode::empty()).map_err(host_error)?);
        check_script_directory(&directory)?;
    }
    Err(GateError::Unauthorized.into())
}

fn check_script_directory(directory: &File) -> Result<()> {
    let metadata = directory.metadata().map_err(host_error)?;
    if !metadata.is_dir() || metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
        return Err(GateError::Unauthorized.into());
    }
    Ok(())
}

struct ScriptFile<'a> {
    directory: File,
    name: &'a OsStr,
}

impl ScriptFile<'_> {
    fn read(&self) -> Result<Option<String>> {
        let bytes = read_regular_bounded_checked(
            self.directory.as_fd(),
            Path::new(self.name),
            EDIT_LIMIT,
            |metadata| {
                if metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            },
        );
        match bytes {
            Ok(bytes) => Ok(Some(String::from_utf8(bytes).map_err(host_error)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                Err(GateError::Unauthorized.into())
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidData => Err(
                GateError::InvalidRequest("script exceeds the approved editing bound".into())
                    .into(),
            ),
            Err(error) => Err(host_error(error)),
        }
    }

    fn replace(&self, contents: Option<&str>) -> io::Result<()> {
        let Some(contents) = contents else {
            unlinkat(&self.directory, self.name, UnlinkatFlags::NoRemoveDir)?;
            return self.directory.sync_all();
        };
        let temporary = format!(".edit-{}", hex::encode(rand::random::<[u8; 16]>()));
        let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC;
        let mut file = File::from(openat(
            &self.directory,
            temporary.as_str(),
            flags,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )?);
        let result = (|| {
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            renameat(
                &self.directory,
                temporary.as_str(),
                &self.directory,
                self.name,
            )?;
            self.directory.sync_all()
        })();
        if result.is_err() {
            let _ = unlinkat(
                &self.directory,
                temporary.as_str(),
                UnlinkatFlags::NoRemoveDir,
            );
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn editor_paths_reject_escape_symlink_and_declaration() {
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(root.path(), root.path().join("linked")).unwrap();
        assert!(script_file(root.path(), "/init.ts").is_err());
        assert!(script_file(root.path(), "a/../init.ts").is_err());
        assert!(script_file(root.path(), "linked/init.ts").is_err());
        assert!(script_file(root.path(), "octoii.d.ts").is_err());
        let original = root.path().join("parts");
        let moved = root.path().join("moved");
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(&original).unwrap();
        let anchored = script_file(root.path(), "parts/init.ts").unwrap();
        fs::rename(&original, &moved).unwrap();
        std::os::unix::fs::symlink(outside.path(), &original).unwrap();
        anchored.replace(Some("export {};")).unwrap();
        assert_eq!(
            fs::read_to_string(moved.join("init.ts")).unwrap(),
            "export {};"
        );
        assert!(!outside.path().join("init.ts").exists());
    }
}
