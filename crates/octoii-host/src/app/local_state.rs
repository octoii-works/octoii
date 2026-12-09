//! Per-device state. Only explicit application actions write this file.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use octoii_core::{ProcId, SessionId};
use serde::{Deserialize, Serialize};

const MAX_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalUiState {
    pub pinned_sessions: BTreeSet<SessionId>,
    pub last_read_seq: BTreeMap<ProcId, u64>,
    pub collapsed_groups: BTreeSet<String>,
}

#[derive(Default)]
pub struct LocalState {
    pub(super) initial: LocalUiState,
    pub(super) path: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document<T> {
    version: u8,
    state: T,
}

impl LocalState {
    pub fn in_memory(initial: LocalUiState) -> Self {
        Self {
            initial,
            path: None,
        }
    }

    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let initial = match fs::File::open(&path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > MAX_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "local UI state exceeds its size limit",
                    ));
                }
                let document: Document<LocalUiState> = serde_json::from_slice(&bytes)?;
                if document.version != 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unsupported local UI state version",
                    ));
                }
                document.state
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => LocalUiState::default(),
            Err(error) => return Err(error),
        };
        Ok(Self {
            initial,
            path: Some(path),
        })
    }
}

pub(super) fn save(path: &Path, state: &LocalUiState) -> io::Result<()> {
    use std::io::Write;
    let encoded = serde_json::to_vec(&Document { version: 1, state })?;
    if encoded.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "local UI state exceeds its size limit",
        ));
    }
    let directory = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(&encoded)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_state_round_trips_and_rejects_unknown_versions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.json");
        assert_eq!(
            LocalState::open(&path).unwrap().initial,
            LocalUiState::default()
        );
        let state = LocalUiState {
            pinned_sessions: [SessionId([1; 16])].into(),
            last_read_seq: [(ProcId([2; 16]), 12)].into(),
            collapsed_groups: ["workspace/test".into()].into(),
        };
        save(&path, &state).unwrap();
        assert_eq!(LocalState::open(&path).unwrap().initial, state);
        fs::write(&path, br#"{"version":2,"state":{}}"#).unwrap();
        assert!(LocalState::open(&path).is_err());
    }
}
