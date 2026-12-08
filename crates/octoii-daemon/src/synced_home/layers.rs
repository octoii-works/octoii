use std::{collections::BTreeMap, fs::File, io, os::fd::AsFd, path::Path};

use octoii_core::{WorkspaceIdentity, WorkspaceRegistration};
use octoii_sandbox::fs::read_regular_bounded_checked;
use octoii_storage::{MAX_SYNCED_FILE_BYTES, SyncedFileRecord};
use rustix::fs::Dir;
use zeroize::Zeroizing;

use crate::platform::workspace::{identity, open_workspace};

use super::{
    HOME,
    disk::{check_owned_file, directory_at},
};

pub(crate) struct Layer {
    directory: File,
    pub(crate) trusted: bool,
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}

pub(crate) fn markdown_layers(
    profile: &Path,
    workspace: Option<&WorkspaceRegistration>,
    collection: &str,
) -> io::Result<Vec<Layer>> {
    let (shared, local) = Layer::profile(profile, None)?;
    let repo = workspace.map(Layer::workspace).transpose()?.flatten();
    [shared, Some(local), repo]
        .into_iter()
        .flatten()
        .filter_map(|layer| layer.child(collection).transpose())
        .collect()
}

pub(crate) fn markdown_files(layers: &[Layer]) -> io::Result<BTreeMap<String, &Layer>> {
    let mut selected = BTreeMap::new();
    for layer in layers {
        for name in layer.names()? {
            selected.insert(name, layer);
        }
    }
    Ok(selected)
}

impl Layer {
    pub(crate) fn profile(
        root: &Path,
        expected: Option<WorkspaceIdentity>,
    ) -> io::Result<(Option<Self>, Self)> {
        let local = Self::open(root, expected, true)?;
        Ok((local.child(HOME)?, local))
    }

    pub(crate) fn workspace(workspace: &WorkspaceRegistration) -> io::Result<Option<Self>> {
        Self::open(&workspace.root, Some(workspace.identity), false)?.child(".octoii")
    }

    fn open(path: &Path, expected: Option<WorkspaceIdentity>, trusted: bool) -> io::Result<Self> {
        let directory = open_workspace(path)?;
        if let Some(expected) = expected
            && identity(&directory)? != expected
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(Self { directory, trusted })
    }

    fn child(&self, name: &str) -> io::Result<Option<Self>> {
        optional(directory_at(&self.directory, name)).map(|directory| {
            directory.map(|directory| Self {
                directory,
                trusted: self.trusted,
            })
        })
    }

    fn names(&self) -> io::Result<Vec<String>> {
        let files = Dir::read_from(&self.directory)?;
        let mut names = Vec::new();
        for file in files {
            let file = file?;
            if let Ok(name) = file.file_name().to_str()
                && let Some(name) = name.strip_suffix(".md")
            {
                names.push(name.to_owned());
                if names.len() > 4096 {
                    return Err(io::Error::other("too many Markdown declarations"));
                }
            }
        }
        Ok(names)
    }

    pub(crate) fn read(&self, name: &str, limit: usize) -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        optional(read_regular_bounded_checked(
            self.directory.as_fd(),
            Path::new(name),
            limit,
            check_owned_file,
        ))
        .map(|body| body.map(Zeroizing::new))
    }

    pub(crate) fn markdown(
        &self,
        name: &str,
        limit: usize,
    ) -> io::Result<Option<Zeroizing<String>>> {
        self.read(&format!("{name}.md"), limit)?
            .map(|bytes| {
                std::str::from_utf8(&bytes)
                    .map(|text| Zeroizing::new(text.to_owned()))
                    .map_err(|_| io::ErrorKind::InvalidData.into())
            })
            .transpose()
    }
}

pub(crate) fn skill_prompt(
    profile: &Path,
    workspace: &WorkspaceRegistration,
) -> io::Result<String> {
    const MAX_FILES: usize = 64;
    const MAX_TOTAL: usize = 24 * 1024;
    const MAX_SKILL: usize = 8 * 1024;
    let layers = markdown_layers(profile, Some(workspace), "skills")?;
    let mut prompt = String::new();
    for (name, layer) in markdown_files(&layers)?.into_iter().take(MAX_FILES) {
        match layer.markdown(&name, MAX_SKILL) {
            Ok(Some(text)) if prompt.len() + text.len() + 2 <= MAX_TOTAL => {
                if !prompt.is_empty() {
                    prompt.push_str("\n\n");
                }
                prompt.push_str(&text);
            }
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidData
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(prompt)
}

pub(crate) fn load_startup_context(profile: &Path) -> io::Result<String> {
    let load = || -> io::Result<Option<Zeroizing<Vec<u8>>>> {
        let (home, _) = Layer::profile(profile, None)?;
        let Some(directory) = home
            .map(|layer| layer.child("memory"))
            .transpose()?
            .flatten()
        else {
            return Ok(None);
        };
        directory.read("MEMORY.md", MAX_SYNCED_FILE_BYTES)
    };
    let bytes = match load() {
        Ok(Some(bytes)) if SyncedFileRecord::is_text(&bytes) => bytes,
        Ok(_) => return Ok(String::new()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidData
            ) =>
        {
            return Ok(String::new());
        }
        Err(error) => return Err(error),
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| io::ErrorKind::InvalidData)?;
    let lines = text
        .split_inclusive('\n')
        .take(150)
        .map(str::len)
        .sum::<usize>();
    Ok(text[..text.floor_char_boundary(lines.min(8 * 1024))].to_owned())
}
