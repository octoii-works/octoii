//! Scoped Memory index and Markdown bodies in the encrypted Memory volume.

use crate::error::DaemonError;
use std::collections::BTreeSet;

use octoii_core::memory::{
    BODY_LIMIT, MemoryDraft, MemoryNote, MemoryReply, MemoryScope, MemorySummary, NoteAuthor,
    QUERY_LIMIT, RepoFingerprint, validate_id,
};

use super::*;

use octoii_storage::keys::{MEMORY_BODY_PREFIX, MEMORY_INDEX_PREFIX, MEMORY_WORKSPACE_REPO_PREFIX};
const GLOBAL_LIMIT: usize = 64;
const SCOPED_LIMIT: usize = 128;
const PIN_LIMIT: usize = 10;
const PIN_BYTES_PER_SCOPE: usize = 2 * 1024;
const ARCHIVE_AGE_MS: u64 = 90 * 24 * 60 * 60 * 1000;
const MAINTENANCE_PAGE: usize = 64;
const HIT_QUEUE_LIMIT: usize = 1024;

pub(super) struct MemoryMaintenance {
    host: HostId,
    next_ms: u64,
    after: Option<Bytes>,
    hits: BTreeMap<Bytes, Hit>,
}

impl MemoryMaintenance {
    pub(super) fn new(host: HostId) -> Self {
        Self {
            host,
            next_ms: 0,
            after: None,
            hits: BTreeMap::new(),
        }
    }
}

struct Hit {
    revision: u64,
    at_ms: u64,
}

#[derive(Deserialize, Serialize)]
struct WorkspaceRepo {
    identity: octoii_core::WorkspaceIdentity,
    fingerprint: Option<RepoFingerprint>,
}

impl VersionedRecord for WorkspaceRepo {
    const SCHEMA_TAG: u16 = 0x100b;
}

#[derive(Deserialize, Serialize)]
struct IndexEntry {
    summary: MemorySummary,
    body_bytes: u16,
    body_digest: [u8; 32],
}

impl VersionedRecord for IndexEntry {
    const SCHEMA_TAG: u16 = 0x100c;
}

impl IndexEntry {
    fn new(note: &MemoryDraft, author: NoteAuthor, now_ms: u64, last_hit_at_ms: u64) -> Self {
        Self {
            summary: MemorySummary {
                id: note.id.clone(),
                scope: note.scope,
                pinned: note.pinned,
                title: note.title.clone(),
                tags: note.tags.clone(),
                updated_by: author,
                updated_at_ms: now_ms,
                last_hit_at_ms,
                archived_at_ms: None,
            },
            body_bytes: note.body.len() as u16,
            body_digest: *blake3::hash(note.body.as_bytes()).as_bytes(),
        }
    }

    fn note(self, body: String) -> MemoryReply {
        let row = self.summary;
        MemoryReply::Note {
            note: MemoryNote {
                id: row.id,
                scope: row.scope,
                pinned: row.pinned,
                title: row.title,
                body,
                tags: row.tags,
                updated_by: row.updated_by,
                updated_at_ms: row.updated_at_ms,
                last_hit_at_ms: row.last_hit_at_ms,
            },
            archived_at_ms: row.archived_at_ms,
        }
    }
}

impl StateStore {
    pub(crate) async fn memory_repo_binding(
        &mut self,
        workspace: &WorkspaceRegistration,
    ) -> Result<Option<Option<RepoFingerprint>>> {
        let volume = self.volumes.volume_id(Volume::Catalog);
        let view = self
            .volumes
            .substrate_mut()
            .open_cached_view(volume)
            .await?;
        let raw = view.get(&repo_key(self.memory.host, workspace)).await?;
        let binding: Option<WorkspaceRepo> = raw.as_deref().map(decode).transpose()?;
        Ok(binding
            .filter(|row| row.identity == workspace.identity)
            .map(|row| row.fingerprint))
    }

    pub(crate) async fn bind_memory_repo(
        &self,
        workspace: &WorkspaceRegistration,
        fingerprint: Option<RepoFingerprint>,
    ) -> Result<()> {
        let row = WorkspaceRepo {
            identity: workspace.identity,
            fingerprint,
        };
        self.commit(
            Volume::Catalog,
            vec![put(repo_key(self.memory.host, workspace), &row)?],
        )
        .await
    }

    pub(crate) async fn list_memory(
        &mut self,
        scopes: &[MemoryScope],
        include_archived: bool,
    ) -> Result<Vec<MemorySummary>> {
        let id = self.volumes.volume_id(Volume::Memory);
        let view = self.volumes.substrate_mut().open_cached_view(id).await?;
        let mut notes = Vec::new();
        for &scope in scopes {
            notes.extend(
                scan_scope(&view, self.memory.host, scope)
                    .await?
                    .into_iter()
                    .map(|row| row.summary)
                    .filter(|row| include_archived || row.archived_at_ms.is_none()),
            );
        }
        notes.sort_by(|a, b| {
            a.archived_at_ms
                .is_some()
                .cmp(&b.archived_at_ms.is_some())
                .then_with(|| b.pinned.cmp(&a.pinned))
                .then_with(|| b.last_hit_at_ms.cmp(&a.last_hit_at_ms))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(notes)
    }

    pub(crate) async fn search_memory(
        &mut self,
        scopes: &[MemoryScope],
        query: &str,
        include_archived: bool,
    ) -> Result<Vec<MemorySummary>> {
        if query.len() > QUERY_LIMIT {
            return Err(memory_error("memory query exceeds 256 bytes"));
        }
        let folded = query.to_lowercase();
        let terms: BTreeSet<_> = folded
            .split(|ch: char| !ch.is_alphanumeric() && ch != '-' && ch != '_')
            .filter(|term| !term.is_empty())
            .collect();
        if terms.is_empty() || terms.len() > 16 {
            return Err(memory_error("memory query requires 1–16 keywords"));
        }
        let id = self.volumes.volume_id(Volume::Memory);
        let view = self.volumes.substrate_mut().open_cached_view(id).await?;
        let mut matches = Vec::new();
        for &scope in scopes {
            for entry in scan_scope(&view, self.memory.host, scope).await? {
                let row = &entry.summary;
                if row.archived_at_ms.is_some() && !include_archived {
                    continue;
                }
                let title = row.title.to_lowercase();
                let tags = row.tags.join(" ").to_lowercase();
                let metadata: Vec<_> = terms
                    .iter()
                    .map(|term| {
                        u32::from(row.id.contains(term)) * 8
                            + u32::from(title.contains(term)) * 4
                            + u32::from(tags.contains(term)) * 2
                    })
                    .collect();
                let body = if metadata.contains(&0) {
                    read_body(&view, self.memory.host, &entry)
                        .await?
                        .to_lowercase()
                } else {
                    String::new()
                };
                let mut score = 0;
                for (term, weight) in terms.iter().zip(metadata) {
                    if weight == 0 && !body.contains(term) {
                        score = 0;
                        break;
                    }
                    score += weight.max(1);
                }
                if score > 0 {
                    matches.push((score, entry.summary));
                }
            }
        }
        matches.sort_by(|(sa, a), (sb, b)| {
            sb.cmp(sa)
                .then_with(|| a.archived_at_ms.is_some().cmp(&b.archived_at_ms.is_some()))
                .then_with(|| a.id.cmp(&b.id))
        });
        matches.truncate(64);
        Ok(matches.into_iter().map(|(_, summary)| summary).collect())
    }

    pub(crate) async fn get_memory(
        &mut self,
        scopes: &[MemoryScope],
        note_id: &str,
        hit_at: Option<u64>,
    ) -> Result<MemoryReply> {
        validate_id(note_id)?;
        let volume = self.volumes.volume_id(Volume::Memory);
        let view = self
            .volumes
            .substrate_mut()
            .open_cached_view(volume)
            .await?;
        let mut archived = None;
        for &scope in scopes {
            let key = key(MEMORY_INDEX_PREFIX, self.memory.host, scope, note_id);
            let Some(bytes) = view.get(&key).await? else {
                continue;
            };
            let entry = decode_index(self.memory.host, &key, &bytes)?;
            if entry.summary.archived_at_ms.is_none() {
                return self.memory_hit(&view, key, entry, hit_at).await;
            }
            if archived.is_none() {
                archived = Some((key, entry));
            }
        }
        match archived {
            Some((key, entry)) => self.memory_hit(&view, key, entry, hit_at).await,
            None => Err(memory_error("memory note was not found")),
        }
    }

    async fn memory_hit(
        &mut self,
        view: &impl ReadView,
        key: Bytes,
        mut entry: IndexEntry,
        hit_at: Option<u64>,
    ) -> Result<MemoryReply> {
        let body = read_body(view, self.memory.host, &entry).await?;
        if let Some(at_ms) = hit_at
            && at_ms > entry.summary.last_hit_at_ms
            && (self.memory.hits.len() < HIT_QUEUE_LIMIT || self.memory.hits.contains_key(&key))
        {
            self.memory.hits.insert(
                key,
                Hit {
                    revision: entry.summary.updated_at_ms,
                    at_ms,
                },
            );
            entry.summary.last_hit_at_ms = at_ms;
        }
        Ok(entry.note(body))
    }

    pub(crate) async fn set_memory(
        &self,
        draft: MemoryDraft,
        author: NoteAuthor,
        now_ms: u64,
    ) -> Result<MemoryReply> {
        draft.validate()?;
        let volume = Volume::Memory;
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let index_key = key(
            MEMORY_INDEX_PREFIX,
            self.memory.host,
            draft.scope,
            &draft.id,
        );
        let prior = view.get(&index_key).await?;
        let previous = prior
            .as_ref()
            .map(|bytes| decode_index(self.memory.host, &index_key, bytes))
            .transpose()?;
        let updated_at_ms = previous.as_ref().map_or(now_ms, |row| {
            now_ms.max(row.summary.updated_at_ms.saturating_add(1))
        });
        let last_hit = previous
            .as_ref()
            .map_or(0, |row| row.summary.last_hit_at_ms);
        let mut row = IndexEntry::new(&draft, author, updated_at_ms, last_hit);
        row.summary.archived_at_ms = previous.and_then(|row| row.summary.archived_at_ms);
        let entries = scan_scope(&view, self.memory.host, draft.scope).await?;
        check_quota(&row, &entries, prior.is_none())?;
        self.volumes
            .commit(
                volume,
                &lease,
                Some(view.cursor()),
                vec![
                    expect(index_key.clone(), prior.as_deref()),
                    put(index_key, &row)?,
                    WriteOp::Put {
                        key: key(MEMORY_BODY_PREFIX, self.memory.host, draft.scope, &draft.id),
                        value: Bytes::copy_from_slice(draft.body.as_bytes()),
                        blobs: Vec::new(),
                    },
                ],
            )
            .await?;
        Ok(row.note(draft.body))
    }

    pub(crate) async fn archive_memory(
        &self,
        scope: MemoryScope,
        id: &str,
        archived: bool,
        author: NoteAuthor,
        now_ms: u64,
    ) -> Result<MemoryReply> {
        validate_id(id)?;
        let volume = Volume::Memory;
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let key = key(MEMORY_INDEX_PREFIX, self.memory.host, scope, id);
        let bytes = view
            .get(&key)
            .await?
            .ok_or_else(|| memory_error("memory note was not found"))?;
        let mut row = decode_index(self.memory.host, &key, &bytes)?;
        let body = read_body(&view, self.memory.host, &row).await?;
        if row.summary.archived_at_ms.is_some() == archived {
            return Ok(row.note(body));
        }
        row.summary.updated_at_ms = now_ms.max(row.summary.updated_at_ms.saturating_add(1));
        row.summary.updated_by = author;
        row.summary.archived_at_ms = archived.then_some(now_ms);
        if !archived {
            row.summary.last_hit_at_ms = row.summary.last_hit_at_ms.max(now_ms);
            check_quota(
                &row,
                &scan_scope(&view, self.memory.host, scope).await?,
                false,
            )?;
        }
        self.volumes
            .commit(
                volume,
                &lease,
                Some(view.cursor()),
                vec![expect(key.clone(), Some(&bytes)), put(key, &row)?],
            )
            .await?;
        Ok(row.note(body))
    }

    pub(crate) async fn remove_memory(&self, scope: MemoryScope, id: &str) -> Result<()> {
        validate_id(id)?;
        let volume = Volume::Memory;
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let index_key = key(MEMORY_INDEX_PREFIX, self.memory.host, scope, id);
        let Some(bytes) = view.get(&index_key).await? else {
            return Ok(());
        };
        self.volumes
            .commit(
                volume,
                &lease,
                Some(view.cursor()),
                vec![
                    expect(index_key.clone(), Some(&bytes)),
                    WriteOp::Delete { key: index_key },
                    WriteOp::Delete {
                        key: key(MEMORY_BODY_PREFIX, self.memory.host, scope, id),
                    },
                ],
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn memory_context(
        &mut self,
        scopes: &[MemoryScope],
    ) -> Result<Option<String>> {
        // 768 bytes is a conservative ceiling for the unpinned provider index
        // across different tokenizers. Pinned bodies use a separate per-scope quota.
        const INDEX_BYTES: usize = 768;
        const INDEX_HEADER: &str = "Memory index (use octoii memory get for the full note):\n";
        let volume = self.volumes.volume_id(Volume::Memory);
        let view = self
            .volumes
            .substrate_mut()
            .open_cached_view(volume)
            .await?;
        let mut used = BTreeSet::new();
        let mut pinned = String::new();
        let mut index = String::new();
        for &scope in scopes {
            for row in scan_scope(&view, self.memory.host, scope).await? {
                let note = &row.summary;
                if note.archived_at_ms.is_some() || !used.insert(note.id.clone()) {
                    continue;
                }
                if note.pinned {
                    use std::fmt::Write;
                    let _ = writeln!(pinned, "- [{}]", note.id);
                    pinned.push_str(&read_body(&view, self.memory.host, &row).await?);
                    pinned.push_str("\n\n");
                    continue;
                }
                let tags = note.tags.join(", ");
                let line = if tags.is_empty() {
                    format!("- [{}] {}\n", note.id, note.title)
                } else {
                    format!("- [{}] {} ({tags})\n", note.id, note.title)
                };
                if INDEX_HEADER.len() + index.len() + line.len() <= INDEX_BYTES {
                    index.push_str(&line);
                }
            }
        }
        if pinned.is_empty() && index.is_empty() {
            return Ok(None);
        }
        let mut context = String::from("Memory for this workspace (reference notes):\n\n");
        context.push_str(&pinned);
        if !index.is_empty() {
            context.push_str(INDEX_HEADER);
            context.push_str(&index);
        }
        Ok(Some(context))
    }

    pub(crate) async fn maintain_memory(&mut self, now_ms: u64) {
        if now_ms < self.memory.next_ms {
            return;
        }
        self.memory.next_ms = now_ms.saturating_add(if self.memory.hits.is_empty() {
            60_000
        } else {
            5_000
        });
        if let Err(error) = self.maintain_memory_page(now_ms).await {
            tracing::debug!(%error, "Memory maintenance deferred");
        }
    }

    pub(crate) async fn archive_unused_memory(
        &mut self,
        scopes: &[MemoryScope],
        now_ms: u64,
    ) -> Result<u32> {
        const LIMIT: u32 = 256;
        let volume = Volume::Memory;
        let view = self.volumes.open_view(volume).await?;
        let mut writes = Vec::new();
        let mut archived = 0;
        'scopes: for &scope in scopes {
            for mut row in scan_scope(&view, self.memory.host, scope).await? {
                let note = &mut row.summary;
                if note.pinned
                    || note.archived_at_ms.is_some()
                    || note.last_hit_at_ms != 0
                    || now_ms.saturating_sub(note.updated_at_ms) < ARCHIVE_AGE_MS
                {
                    continue;
                }
                let index = key(MEMORY_INDEX_PREFIX, self.memory.host, scope, &note.id);
                if self
                    .memory
                    .hits
                    .get(&index)
                    .is_some_and(|hit| hit.revision == note.updated_at_ms)
                {
                    continue;
                }
                note.archived_at_ms = Some(now_ms);
                writes.push(put(index, &row)?);
                archived += 1;
                if archived == LIMIT {
                    break 'scopes;
                }
            }
        }
        if archived > 0 {
            let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
            self.volumes
                .commit(volume, &lease, Some(view.cursor()), writes)
                .await?;
        }
        Ok(archived)
    }

    async fn maintain_memory_page(&mut self, now_ms: u64) -> Result<()> {
        let volume = Volume::Memory;
        let view = self.volumes.open_view(volume).await?;
        let page = view
            .scan_prefix(
                MEMORY_INDEX_PREFIX,
                ScanOrder::Asc,
                self.memory.after.as_deref(),
                MAINTENANCE_PAGE,
            )
            .await?;
        check_gap(page.cold_gap)?;
        let after = page.next_cursor;
        let mut entries: BTreeMap<_, _> = page.entries.into_iter().collect();
        let hits: Vec<_> = self
            .memory
            .hits
            .keys()
            .take(MAINTENANCE_PAGE)
            .cloned()
            .collect();
        for key in &hits {
            if !entries.contains_key(key)
                && let Some(bytes) = view.get(key).await?
            {
                entries.insert(key.clone(), bytes);
            }
        }
        let mut writes = Vec::new();
        for (key, previous) in entries {
            if key
                .strip_prefix(MEMORY_INDEX_PREFIX)
                .and_then(|key| key.strip_prefix(b"w"))
                .is_some_and(|workspace| !workspace.starts_with(&self.memory.host.0))
            {
                continue;
            }
            let mut row = decode_index(self.memory.host, &key, &previous)?;
            let note = &mut row.summary;
            let current_hit = self.memory.hits.get(&key).filter(|hit| {
                hit.revision == note.updated_at_ms && hit.at_ms > note.last_hit_at_ms
            });
            if let Some(hit) = current_hit {
                note.last_hit_at_ms = hit.at_ms;
            }
            let inactive = now_ms.saturating_sub(note.last_hit_at_ms.max(note.updated_at_ms));
            let archive =
                !note.pinned && note.archived_at_ms.is_none() && inactive >= ARCHIVE_AGE_MS;
            if archive {
                note.archived_at_ms = Some(now_ms);
            }
            if current_hit.is_some() || archive {
                writes.push(expect(key.clone(), Some(&previous)));
                writes.push(put(key, &row)?);
            }
        }
        if !writes.is_empty() {
            let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
            self.volumes
                .commit(volume, &lease, Some(view.cursor()), writes)
                .await?;
        }
        for key in hits {
            self.memory.hits.remove(&key);
        }
        self.memory.after = after;
        Ok(())
    }
}

fn key(prefix: &[u8], host: HostId, scope: MemoryScope, id: &str) -> Bytes {
    let mut key = prefix.to_vec();
    match scope {
        MemoryScope::Global => key.push(b'g'),
        MemoryScope::Repo(repo) => {
            key.push(b'r');
            key.extend_from_slice(&repo.0);
        }
        MemoryScope::Workspace(workspace) => {
            key.push(b'w');
            key.extend_from_slice(&host.0);
            key.extend_from_slice(&workspace.0);
        }
    }
    key.push(b'/');
    key.extend_from_slice(id.as_bytes());
    key.into()
}

fn repo_key(host: HostId, workspace: &WorkspaceRegistration) -> Bytes {
    let mut key = MEMORY_WORKSPACE_REPO_PREFIX.to_vec();
    key.extend_from_slice(&host.0);
    key.extend_from_slice(&workspace.id.0);
    key.into()
}

fn expect(key: Bytes, bytes: Option<&[u8]>) -> WriteOp {
    match bytes {
        Some(bytes) => WriteOp::ExpectHash {
            key,
            blake3: *blake3::hash(bytes).as_bytes(),
        },
        None => WriteOp::ExpectAbsent { key },
    }
}

fn decode_index(host: HostId, expected_key: &[u8], bytes: &[u8]) -> Result<IndexEntry> {
    if bytes.len() > 1024 {
        return Err(invalid_store("Memory index entry exceeds its size limit"));
    }
    let row: IndexEntry = decode(bytes)?;
    let summary = &row.summary;
    if validate_id(&summary.id).is_err()
        || key(MEMORY_INDEX_PREFIX, host, summary.scope, &summary.id).as_ref() != expected_key
        || !(1..=BODY_LIMIT).contains(&usize::from(row.body_bytes))
    {
        return Err(invalid_store("invalid Memory index entry"));
    }
    Ok(row)
}

async fn read_body(view: &impl ReadView, host: HostId, row: &IndexEntry) -> Result<String> {
    let key = key(MEMORY_BODY_PREFIX, host, row.summary.scope, &row.summary.id);
    let bytes = view
        .get(&key)
        .await?
        .ok_or_else(|| invalid_store("Memory index has no matching body"))?;
    if bytes.len() != usize::from(row.body_bytes)
        || blake3::hash(&bytes).as_bytes() != &row.body_digest
    {
        return Err(invalid_store("Memory body does not match its index"));
    }
    String::from_utf8(bytes.to_vec()).map_err(host_error)
}

async fn scan_scope(
    view: &impl ReadView,
    host: HostId,
    scope: MemoryScope,
) -> Result<Vec<IndexEntry>> {
    let limit = capacity(scope);
    let prefix = key(MEMORY_INDEX_PREFIX, host, scope, "");
    let page = view
        .scan_prefix(&prefix, ScanOrder::Asc, None, limit + 1)
        .await?;
    check_gap(page.cold_gap)?;
    if page.entries.len() > limit {
        return Err(invalid_store("Memory scope exceeds its index limit"));
    }
    page.entries
        .into_iter()
        .map(|(key, bytes)| decode_index(host, &key, &bytes))
        .collect()
}

fn check_gap(gap: Option<octoii_storage::BlobRef>) -> Result<()> {
    match gap {
        Some(blob) => Err(StoreError::ColdSegmentUnavailable { blob }.into()),
        None => Ok(()),
    }
}

fn capacity(scope: MemoryScope) -> usize {
    match scope {
        MemoryScope::Global => GLOBAL_LIMIT,
        _ => SCOPED_LIMIT,
    }
}

fn check_quota(row: &IndexEntry, existing: &[IndexEntry], new: bool) -> Result<()> {
    let cap = capacity(row.summary.scope);
    if new && existing.len() >= cap {
        return Err(memory_error(
            "memory scope is full. Remove a note before adding another",
        ));
    }
    if row.summary.archived_at_ms.is_some() {
        return Ok(());
    }
    let mut pinned = usize::from(row.summary.pinned);
    let mut bytes = if row.summary.pinned {
        usize::from(row.body_bytes)
    } else {
        0
    };
    for entry in existing {
        let note = &entry.summary;
        if note.id != row.summary.id && note.archived_at_ms.is_none() && note.pinned {
            pinned += 1;
            bytes += usize::from(entry.body_bytes);
        }
    }
    if pinned > PIN_LIMIT || bytes > PIN_BYTES_PER_SCOPE {
        return Err(memory_error(
            "each memory scope allows up to 10 pinned notes with 2 KiB of combined body text",
        ));
    }
    Ok(())
}

fn memory_error(message: &str) -> DaemonError {
    octoii_core::GateError::InvalidRequest(message.into()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_addresses_are_host_local_in_the_shared_volume() {
        let first = HostId([1; 32]);
        let second = HostId([2; 32]);
        let workspace = MemoryScope::Workspace(octoii_core::WorkspaceId([3; 16]));
        let repo = MemoryScope::Repo(RepoFingerprint([4; 32]));
        assert_ne!(
            key(MEMORY_INDEX_PREFIX, first, workspace, "note"),
            key(MEMORY_INDEX_PREFIX, second, workspace, "note")
        );
        for shared in [MemoryScope::Global, repo] {
            assert_eq!(
                key(MEMORY_INDEX_PREFIX, first, shared, "note"),
                key(MEMORY_INDEX_PREFIX, second, shared, "note")
            );
        }
    }
}
