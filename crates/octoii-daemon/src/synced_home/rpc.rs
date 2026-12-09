use std::path::Path;

use octoii_core::{CallerPrincipal, GateError, HostId};
use octoii_protocol::synced_home::{
    SyncedHomeEntry, SyncedHomeFile, SyncedHomeReply, SyncedHomeRequest,
};
use octoii_storage::{PreconditionKind, StoreError, SyncedFileRecord, keys::user_file_key};

use super::{Rows, eligible, quota};
use crate::{
    exec::{ProcManager, Result},
    store::host_error,
};

impl ProcManager {
    pub(crate) async fn synced_home(
        &self,
        principal: &CallerPrincipal,
        request: SyncedHomeRequest,
    ) -> Result<SyncedHomeReply> {
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        let (path, content, expected) = match request {
            SyncedHomeRequest::List { prefix } => {
                let prefix = prefix
                    .as_deref()
                    .map(|path| path.strip_suffix('/').unwrap_or(path));
                if prefix.is_some_and(|path| !eligible(path)) {
                    return Err(invalid_path());
                }
                let (_, rows) = self.store.synced_home_snapshot().await?;
                let entries = rows
                    .into_iter()
                    .filter(|(path, row)| {
                        !row.deleted
                            && prefix.is_none_or(|prefix| {
                                path == prefix
                                    || path
                                        .strip_prefix(prefix)
                                        .is_some_and(|rest| rest.starts_with('/'))
                            })
                    })
                    .map(|(path, row)| entry(path, &row))
                    .collect();
                let reply = SyncedHomeReply::Entries(entries);
                if postcard::experimental::serialized_size(&reply).map_err(host_error)?
                    > octoii_protocol::framing::MAX_FRAME_LEN - 32
                {
                    return Err(GateError::InvalidRequest(
                        "Synced Home listing requires a narrower prefix".into(),
                    )
                    .into());
                }
                return Ok(reply);
            }
            SyncedHomeRequest::Read { path } => {
                if !eligible(&path) {
                    return Err(invalid_path());
                }
                let (_, mut rows) = self.store.synced_home_snapshot().await?;
                let row = rows
                    .remove(&path)
                    .filter(|row| !row.deleted)
                    .ok_or(StoreError::NotFound)?;
                return Ok(SyncedHomeReply::File(SyncedHomeFile {
                    entry: entry(path, &row),
                    content: String::from_utf8(row.content).map_err(host_error)?,
                }));
            }
            SyncedHomeRequest::Write {
                path,
                content,
                expected_rev,
            } => {
                if !SyncedFileRecord::is_text(content.as_bytes()) {
                    return Err(GateError::InvalidRequest(
                        "Synced Home requires UTF-8 text of at most 256 KiB".into(),
                    )
                    .into());
                }
                (path, Some(content), expected_rev)
            }
            SyncedHomeRequest::Delete { path, expected_rev } => (path, None, Some(expected_rev)),
        };
        if !eligible(&path) {
            return Err(invalid_path());
        }
        self.state.ensure_writer()?;
        let (base, rows) = self.store.synced_home_snapshot().await?;
        let row = change(
            &rows,
            &path,
            content,
            expected,
            self.kernel.host(),
            self.now(),
        )?;
        let reply = if row.deleted {
            SyncedHomeReply::Deleted
        } else {
            SyncedHomeReply::Written(entry(path.clone(), &row))
        };
        self.store
            .commit_synced_home(base, Rows::from([(path, row)]))
            .await?;
        Ok(reply)
    }
}

fn invalid_path() -> crate::error::DaemonError {
    GateError::InvalidRequest("invalid or excluded Synced Home path".into()).into()
}

fn entry(path: String, row: &SyncedFileRecord) -> SyncedHomeEntry {
    let is_conflict = Path::new(&path)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.contains(".conflict-"));
    SyncedHomeEntry {
        path,
        rev: row.rev,
        updated_at_ms: row.updated_at_ms,
        updated_by: HostId(row.updated_by.0),
        size_bytes: row.content.len() as u32,
        is_conflict,
    }
}

fn change(
    rows: &Rows,
    path: &str,
    content: Option<String>,
    expected: Option<u64>,
    host: HostId,
    now: u64,
) -> Result<SyncedFileRecord> {
    let current = rows.get(path);
    if current.filter(|row| !row.deleted).map(|row| row.rev) != expected {
        return Err(StoreError::PreconditionFailed {
            key: user_file_key(path).ok_or_else(invalid_path)?,
            kind: if expected.is_some() {
                PreconditionKind::HashMismatch
            } else {
                PreconditionKind::AlreadyExists
            },
        }
        .into());
    }
    let deleted = content.is_none();
    let content = content.unwrap_or_default().into_bytes();
    let mut charges = (0, 0);
    for (other, row) in rows {
        if other != path {
            quota(&mut charges, other, row.content.len()).map_err(host_error)?;
        }
    }
    quota(&mut charges, path, content.len()).map_err(host_error)?;
    let rev = current
        .map_or(0, |row| row.rev)
        .checked_add(1)
        .ok_or_else(|| GateError::InvalidRequest("Synced Home revision exhausted".into()))?;
    Ok(SyncedFileRecord {
        rev,
        blake3: *blake3::hash(&content).as_bytes(),
        content,
        updated_at_ms: now,
        updated_by: octoii_storage::HostId(host.0),
        deleted,
    })
}
