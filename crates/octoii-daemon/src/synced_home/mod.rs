//! Project small text files between the private profile directory and Catalog.

mod disk;
mod layers;
mod rpc;

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use octoii_runtime::HostClock;
use octoii_storage::{HostId, SyncedFileRecord, keys::user_file_path};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{
    exec::Result,
    store::{StoreActor, host_error},
};

use disk::{Disk, LocalFiles};

pub(crate) use layers::{
    Layer, load_startup_context, markdown_files, markdown_layers, skill_prompt,
};

pub(crate) const HOME: &str = "home";
const MAX_HOME_BYTES: usize = 32 * 1024 * 1024;
pub(crate) type Rows = BTreeMap<String, SyncedFileRecord>;
type Hash = [u8; 32];

const STARTER_FILES: &[(&str, &str)] = &[
    (
        "skills/memory.md",
        include_str!("../../assets/synced_home/skills/memory.md"),
    ),
    (
        "agents/auto-dream.md",
        include_str!("../../assets/synced_home/agents/auto-dream.md"),
    ),
    (
        "templates/auto-dream.jsonc",
        include_str!("../../assets/synced_home/templates/auto-dream.jsonc"),
    ),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Stamp {
    rev: u64,
    last_synced_blake3: Option<Hash>,
}

impl From<&SyncedFileRecord> for Stamp {
    fn from(row: &SyncedFileRecord) -> Self {
        Self {
            rev: row.rev,
            last_synced_blake3: hash(row),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    version: u8,
    files: BTreeMap<String, Stamp>,
}

impl Default for Checkpoint {
    fn default() -> Self {
        Self {
            version: 1,
            files: BTreeMap::new(),
        }
    }
}

impl Checkpoint {
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let checkpoint: Self = serde_json::from_slice(bytes).map_err(io::Error::other)?;
        if checkpoint.version != 1
            || checkpoint
                .files
                .iter()
                .any(|(path, stamp)| !eligible(path) || stamp.rev == 0)
        {
            return Err(io::Error::other("invalid Synced Home checkpoint"));
        }
        Ok(checkpoint)
    }
}

pub(crate) fn eligible(path: &str) -> bool {
    user_file_path(path)
        && path.split('/').all(|part| {
            let name = part.to_ascii_lowercase();
            !matches!(name.as_str(), ".ds_store" | ".env")
                && !name.starts_with(".env.")
                && ![".swp", ".tmp", "~", ".key", ".pem"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
        })
}

pub(crate) fn quota(
    (text, metadata): &mut (usize, usize),
    path: &str,
    size: usize,
) -> io::Result<()> {
    *text += size;
    *metadata += path.len() + 256;
    if *text > MAX_HOME_BYTES || *metadata > MAX_HOME_BYTES {
        return Err(io::Error::other("Synced Home exceeds its 32 MiB quota"));
    }
    Ok(())
}

pub(crate) async fn serve(
    profile: PathBuf,
    host: HostId,
    clock: HostClock,
    store: StoreActor,
    mut stopping: watch::Receiver<()>,
) {
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_error = None;
    loop {
        tokio::select! {
            biased;
            _ = stopping.changed() => return,
            _ = tick.tick() => {}
        }
        let error = reconcile(&profile, host, clock.now_ms(), &store)
            .await
            .err()
            .map(|error| error.to_string());
        if error != last_error
            && let Some(error) = &error
        {
            tracing::warn!(%error, "Synced Home cycle deferred");
        }
        last_error = error;
    }
}

async fn reconcile(profile: &Path, host: HostId, now_ms: u64, store: &StoreActor) -> Result<()> {
    let profile = profile.to_owned();
    let (disk, checkpoint, local) = tokio::task::spawn_blocking(move || {
        let disk = Disk::open(&profile)?;
        let checkpoint = disk.checkpoint()?;
        let local = disk.scan(host, now_ms)?;
        Ok::<_, io::Error>((disk, checkpoint, local))
    })
    .await
    .map_err(host_error)?
    .map_err(host_error)?;
    let (base, remote) = store.synced_home_snapshot().await?;
    let (disk, checkpoint, local, next, writes) = tokio::task::spawn_blocking(move || {
        let missing = remote
            .keys()
            .map(String::as_str)
            .chain(STARTER_FILES.iter().map(|(path, _)| *path))
            .filter(|path| {
                !local.rows.contains_key(*path)
                    && !local.blocked.contains(*path)
                    && disk.missing(path)
            })
            .map(str::to_owned)
            .collect();
        let (next, writes) = reconcile_rows(&checkpoint, &local, &missing, remote, host, now_ms)?;
        Ok::<_, io::Error>((disk, checkpoint, local, next, writes))
    })
    .await
    .map_err(host_error)?
    .map_err(host_error)?;
    if !writes.is_empty() {
        store.commit_synced_home(base, writes).await?;
    }
    tokio::task::spawn_blocking(move || {
        let mut updated = checkpoint.clone();
        for (path, row) in &next {
            let expected = local.rows.get(path).and_then(hash);
            if expected.is_none() && !disk.missing(path) {
                continue;
            }
            if expected == hash(row) || disk.project(path, expected, row)? {
                updated.files.insert(path.clone(), Stamp::from(row));
            }
        }
        if updated != checkpoint {
            disk.save(&updated)?;
        }
        Ok::<_, io::Error>(())
    })
    .await
    .map_err(host_error)?
    .map_err(host_error)
}

fn reconcile_rows(
    checkpoint: &Checkpoint,
    local: &LocalFiles,
    missing: &BTreeSet<String>,
    mut next: Rows,
    host: HostId,
    now_ms: u64,
) -> io::Result<(Rows, Rows)> {
    let names: BTreeSet<_> = local.rows.keys().chain(next.keys()).cloned().collect();
    let mut changed = BTreeSet::new();
    for path in names {
        let observed = checkpoint.files.get(&path).copied();
        let ours = local.rows.get(&path);
        let theirs = next.get(&path);
        if ours.and_then(hash) == theirs.and_then(hash) {
            continue;
        }
        let remote_unchanged = theirs.is_some_and(|row| {
            observed.is_some_and(|stamp| {
                if row.deleted {
                    stamp == Stamp::from(row)
                } else {
                    stamp.last_synced_blake3 == hash(row)
                }
            })
        });
        let update = match (ours, theirs) {
            (Some(row), None) => row.clone(),
            (None, Some(_)) if remote_unchanged && missing.contains(&path) => SyncedFileRecord {
                content: Vec::new(),
                blake3: *blake3::hash(b"").as_bytes(),
                rev: 1,
                updated_at_ms: now_ms,
                updated_by: host,
                deleted: true,
            },
            (Some(row), Some(_)) if remote_unchanged => row.clone(),
            (Some(ours), Some(theirs))
                if observed.and_then(|stamp| stamp.last_synced_blake3) != hash(ours) =>
            {
                let ours_wins = !theirs.deleted
                    && (ours.updated_at_ms, ours.updated_by)
                        > (theirs.updated_at_ms, theirs.updated_by);
                let loser = if ours_wins { theirs } else { ours };
                let copy = conflict_path(&path, loser, local, &next)?;
                if !next.contains_key(&copy) {
                    next.insert(
                        copy.clone(),
                        SyncedFileRecord {
                            rev: 1,
                            ..loser.clone()
                        },
                    );
                    changed.insert(copy);
                }
                if !ours_wins {
                    continue;
                }
                ours.clone()
            }
            _ => continue,
        };
        let rev = next
            .get(&path)
            .map_or(0, |row| row.rev)
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Synced Home revision exhausted"))?;
        next.insert(path.clone(), SyncedFileRecord { rev, ..update });
        changed.insert(path);
    }
    let mut charges = (0, 0);
    for (path, row) in &next {
        quota(&mut charges, path, row.content.len())?;
    }
    for &(path, text) in STARTER_FILES {
        if !missing.contains(path) || next.contains_key(path) || checkpoint.files.contains_key(path)
        {
            continue;
        }
        let mut with_starter = charges;
        if quota(&mut with_starter, path, text.len()).is_err() {
            continue;
        }
        charges = with_starter;
        next.insert(
            path.into(),
            SyncedFileRecord {
                content: text.as_bytes().to_vec(),
                blake3: *blake3::hash(text.as_bytes()).as_bytes(),
                rev: 1,
                updated_at_ms: now_ms,
                updated_by: host,
                deleted: false,
            },
        );
        changed.insert(path.into());
    }
    let writes = changed
        .into_iter()
        .map(|path| (path.clone(), next[&path].clone()))
        .collect();
    Ok((next, writes))
}

fn hash(row: &SyncedFileRecord) -> Option<Hash> {
    (!row.deleted).then_some(row.blake3)
}

fn conflict_path(
    path: &str,
    loser: &SyncedFileRecord,
    local: &LocalFiles,
    remote: &Rows,
) -> io::Result<String> {
    let (parent, name) = path.rsplit_once('/').map_or(("", path), |(parent, name)| {
        (&path[..parent.len() + 1], name)
    });
    let name = Path::new(name);
    let full_stem = name
        .file_stem()
        .and_then(|part| part.to_str())
        .unwrap_or("file");
    let stem = full_stem
        .split_once(".conflict-")
        .map_or(full_stem, |(stem, _)| stem);
    let extension = name
        .extension()
        .and_then(|part| part.to_str())
        .unwrap_or("");
    let ext = if extension.is_empty() {
        String::new()
    } else {
        format!(".{extension}")
    };
    let host = hex::encode(&loser.updated_by.0[..4]);
    for suffix in [
        host.clone(),
        format!("{host}-{}", hex::encode(&loser.blake3[..8])),
    ] {
        let tail = format!(".conflict-{suffix}{ext}");
        let max_stem = 255_usize
            .min(1024 - parent.len())
            .saturating_sub(tail.len());
        let stem = &stem[..stem.floor_char_boundary(max_stem.min(stem.len()))];
        let candidate = format!("{parent}{stem}{tail}");
        let matches = |row: Option<&SyncedFileRecord>| {
            row.is_none_or(|row| !row.deleted && row.blake3 == loser.blake3)
        };
        if eligible(&candidate)
            && matches(remote.get(&candidate))
            && matches(local.rows.get(&candidate))
            && !local.blocked.contains(&candidate)
        {
            return Ok(candidate);
        }
    }
    Err(io::Error::other(
        "could not reserve a Synced Home conflict filename",
    ))
}

#[cfg(test)]
mod tests;
