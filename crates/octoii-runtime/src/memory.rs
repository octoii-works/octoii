use crate::LocalProfile;
use octoii_core::{
    agent::ToolIdempotency,
    extension::LocalFuture,
    index::{SearchIndex, SearchScope},
    memory::{MemoryEntry, MemoryPartition, SKILL_SCOPE_TAG, memory_key, memory_scope_id},
    schema::{decode, encode},
};
use octoii_ext_std::{MemoryChange, MemoryHost, MemoryOutcome};
use siphon_db::{GcsParams, KeyRange};
use siphon_store::Durability;
use std::rc::Rc;
pub(crate) struct ProfileMemory(pub Rc<LocalProfile>);

enum SkillChange {
    Create { title: String, body: String },
    Edit { title: String, body: String },
    Delete,
}

impl crate::Node {
    pub async fn save_skill(&self, title: String, body: String) -> crate::Result<()> {
        let (title, body) = skill_content(title, body)?;
        let id: [u8; 16] = rand::random();
        ProfileMemory(self.profile_handle())
            .change_skill(&hex::encode(id), SkillChange::Create { title, body })
            .await
    }

    pub async fn edit_skill(&self, id: String, title: String, body: String) -> crate::Result<()> {
        let (title, body) = skill_content(title, body)?;
        ProfileMemory(self.profile_handle())
            .change_skill(&id, SkillChange::Edit { title, body })
            .await
    }

    pub async fn delete_skill(&self, id: String) -> crate::Result<()> {
        ProfileMemory(self.profile_handle())
            .change_skill(&id, SkillChange::Delete)
            .await
    }
}

fn skill_content(title: String, body: String) -> crate::Result<(String, String)> {
    let title = title.trim();
    if title.is_empty() || title.len() > 200 || body.trim().is_empty() || body.len() > 64 * 1024 {
        return Err(crate::Error::InvalidService(
            "provide a skill name and up to 64 KiB of instructions",
        ));
    }
    Ok((title.into(), body))
}

impl ProfileMemory {
    async fn change_skill(&self, id: &str, change: SkillChange) -> crate::Result<()> {
        let scope = self.0.scope(memory_scope_id(self.0.authority_id()))?;
        let key = memory_key(id);
        loop {
            let mut tx = scope.begin().await?;
            let current = scope
                .get_in(&tx, &key)
                .await?
                .map(|bytes| decode::<MemoryEntry>(bytes.as_ref()))
                .transpose()?;
            match (&change, current.as_ref()) {
                (SkillChange::Create { .. }, None) => {}
                (SkillChange::Create { .. }, Some(_)) => {
                    return Err(crate::Error::InvalidService("skill ID is already in use"));
                }
                (SkillChange::Edit { .. } | SkillChange::Delete, Some(current))
                    if current.scope_tag == SKILL_SCOPE_TAG && current.id == id => {}
                _ => return Err(crate::Error::InvalidService("unknown skill")),
            }
            let at = self.0.commit_time(tx.snapshot())?;
            match &change {
                SkillChange::Create { title, body } | SkillChange::Edit { title, body } => {
                    tx.put(
                        key.clone(),
                        encode(&MemoryEntry {
                            id: id.into(),
                            scope_tag: SKILL_SCOPE_TAG.into(),
                            title: title.clone(),
                            body: body.clone(),
                            revision: next_revision(current.as_ref())?,
                            updated_hlc: at,
                        })?,
                    )?;
                }
                SkillChange::Delete => tx.delete(key.clone())?,
            }
            match scope.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl MemoryHost for ProfileMemory {
    fn read<'a>(
        &'a self,
        partition: &'a MemoryPartition,
        id: &'a str,
    ) -> LocalFuture<'a, Option<MemoryEntry>> {
        Box::pin(async move {
            let result = async {
                let scope = self.0.scope(memory_scope_id(self.0.authority_id()))?;
                let reader = scope.reader();
                let snapshot = reader.snapshot().await?;
                let key = partition.key(id);
                Ok::<_, crate::Error>(
                    reader
                        .get(&snapshot, &key)
                        .await?
                        .map(|value| decode(value.as_ref()))
                        .transpose()?,
                )
            }
            .await;
            result.map_err(|error| error.to_string())
        })
    }

    fn search<'a>(
        &'a self,
        partition: &'a MemoryPartition,
        query: &'a str,
    ) -> LocalFuture<'a, Vec<MemoryEntry>> {
        Box::pin(async move {
            let result = async {
                let scope = self.0.scope(memory_scope_id(self.0.authority_id()))?;
                let reader = scope.reader();
                if *partition == MemoryPartition::Global && !query.is_empty() {
                    let index = SearchIndex::load(
                        reader,
                        SearchScope::Memory,
                        GcsParams::basic(scope.id().0),
                    )
                    .await?;
                    return index
                        .search(query)
                        .into_iter()
                        .filter_map(|key| index.get(key))
                        .map(|value| Ok(decode(value)?))
                        .collect();
                }
                let snapshot = reader.snapshot().await?;
                let query = query.to_lowercase();
                let mut entries = Vec::new();
                for value in reader
                    .range(&snapshot, KeyRange::prefix(&partition.prefix()))
                    .await?
                    .into_values()
                {
                    let entry: MemoryEntry = decode(&value)?;
                    if query.is_empty()
                        || entry.title.to_lowercase().contains(&query)
                        || entry.body.to_lowercase().contains(&query)
                    {
                        entries.push(entry);
                    }
                }
                Ok::<_, crate::Error>(entries)
            }
            .await;
            result.map_err(|error| error.to_string())
        })
    }

    fn mutate(
        &self,
        change: MemoryChange,
        receipt: Option<ToolIdempotency>,
    ) -> LocalFuture<'_, MemoryOutcome> {
        Box::pin(async move {
            self.change_entry(change, receipt)
                .await
                .map_err(|error| error.to_string())
        })
    }
}

impl ProfileMemory {
    async fn change_entry(
        &self,
        change: MemoryChange,
        receipt: Option<ToolIdempotency>,
    ) -> crate::Result<MemoryOutcome> {
        let scope = self.0.scope(memory_scope_id(self.0.authority_id()))?;
        let key = change.partition().key(change.id());
        loop {
            let mut tx = scope.begin().await?;
            if let Some(receipt) = &receipt
                && let Some(saved) = scope.get_in(&tx, &receipt.key()).await?
            {
                let (digest, outcome): ([u8; 32], MemoryOutcome) = decode(saved.as_ref())?;
                if digest != receipt.digest() {
                    return Err(crate::Error::InvalidService(
                        "idempotency key is already bound to different input",
                    ));
                }
                return Ok(outcome);
            }
            let current = scope
                .get_in(&tx, &key)
                .await?
                .map(|value| decode::<MemoryEntry>(value.as_ref()))
                .transpose()?;
            let at = self.0.commit_time(tx.snapshot())?;
            let outcome = match (&change, current) {
                (
                    MemoryChange::Edit {
                        expected_rev: Some(expected),
                        ..
                    },
                    Some(current),
                ) if *expected != current.revision => MemoryOutcome::Conflict {
                    id: current.id,
                    current_rev: current.revision,
                },
                (
                    MemoryChange::Write {
                        id, title, body, ..
                    },
                    current,
                ) => {
                    let revision = next_revision(current.as_ref())?;
                    let entry = MemoryEntry {
                        id: id.clone(),
                        title: title.clone(),
                        body: body.clone(),
                        scope_tag: current.map_or_else(|| "user".into(), |entry| entry.scope_tag),
                        revision,
                        updated_hlc: at,
                    };
                    validate_entry(&entry)?;
                    tx.put(key.clone(), encode(&entry)?)?;
                    MemoryOutcome::Written {
                        id: entry.id,
                        revision,
                    }
                }
                (MemoryChange::Edit { operation, .. }, Some(mut entry)) => {
                    operation
                        .clone()
                        .apply(&mut entry.body)
                        .map_err(crate::Error::InvalidService)?;
                    entry.revision = next_revision(Some(&entry))?;
                    entry.updated_hlc = at;
                    validate_entry(&entry)?;
                    tx.put(key.clone(), encode(&entry)?)?;
                    MemoryOutcome::Written {
                        id: entry.id,
                        revision: entry.revision,
                    }
                }
                (MemoryChange::Edit { .. }, None) => {
                    return Err(crate::Error::InvalidService("unknown memory entry"));
                }
                (MemoryChange::Delete { id, .. }, Some(_)) => {
                    tx.delete(key.clone())?;
                    MemoryOutcome::Deleted { id: id.clone() }
                }
                (MemoryChange::Delete { .. }, None) => {
                    return Err(crate::Error::InvalidService("unknown memory entry"));
                }
            };
            if let Some(receipt) = &receipt {
                tx.put(receipt.key(), encode(&(receipt.digest(), &outcome))?)?;
            } else if matches!(outcome, MemoryOutcome::Conflict { .. }) {
                return Ok(outcome);
            }
            match scope.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(outcome),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn next_revision(entry: Option<&MemoryEntry>) -> crate::Result<u64> {
    entry
        .map_or(0, |entry| entry.revision)
        .checked_add(1)
        .ok_or(crate::Error::InvalidService("memory revision exhausted"))
}

fn validate_entry(entry: &MemoryEntry) -> crate::Result<()> {
    if entry.title.trim().is_empty() || entry.title.len() > 512 || entry.body.len() > 64 * 1024 {
        return Err(crate::Error::InvalidService(
            "memory entries require a title up to 512 bytes and a body up to 64 KiB",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn skill_mutations_keep_their_id_and_leave_other_memory_untouched() {
        let directory = tempfile::tempdir().unwrap();
        let profile = Rc::new(LocalProfile::init(directory.path()).await.unwrap());
        let memory = ProfileMemory(profile);
        memory
            .mutate(
                MemoryChange::Write {
                    partition: MemoryPartition::Global,
                    id: "note".into(),
                    title: "Project notes".into(),
                    body: "Preserve this".into(),
                },
                None,
            )
            .await
            .unwrap();
        assert!(
            memory
                .change_skill("note", SkillChange::Delete)
                .await
                .is_err()
        );
        assert!(
            memory
                .change_skill(
                    "note",
                    SkillChange::Edit {
                        title: "Replacement".into(),
                        body: "New instructions".into(),
                    },
                )
                .await
                .is_err()
        );

        memory
            .change_skill(
                "release",
                SkillChange::Create {
                    title: "Release".into(),
                    body: "Draft a changelog".into(),
                },
            )
            .await
            .unwrap();
        memory
            .change_skill(
                "release",
                SkillChange::Edit {
                    title: "Release notes".into(),
                    body: "Read the release checklist".into(),
                },
            )
            .await
            .unwrap();

        let entries = memory.search(&MemoryPartition::Global, "").await.unwrap();
        assert!(entries.iter().any(|entry| {
            entry.id == "release"
                && entry.title == "Release notes"
                && entry.scope_tag == SKILL_SCOPE_TAG
        }));
        memory
            .change_skill("release", SkillChange::Delete)
            .await
            .unwrap();
        let entries = memory.search(&MemoryPartition::Global, "").await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].body, "Preserve this");
    }
    #[tokio::test]
    async fn edits_compare_the_live_revision_and_keep_scratchpads_separate() {
        use octoii_core::memory::TextEdit;

        let dir = tempfile::tempdir().unwrap();
        let profile = Rc::new(LocalProfile::init(dir.path()).await.unwrap());
        let memory = ProfileMemory(profile);
        let partition = MemoryPartition::Thread(siphon_store::ScopeId([9; 16]));
        let id = "notes";
        for (partition, body) in [
            (partition.clone(), "α"),
            (MemoryPartition::Global, "global"),
        ] {
            let written = memory
                .mutate(
                    MemoryChange::Write {
                        partition,
                        id: id.into(),
                        title: "Notes".into(),
                        body: body.into(),
                    },
                    None,
                )
                .await
                .unwrap();
            assert!(matches!(
                written,
                MemoryOutcome::Written { revision: 1, .. }
            ));
        }
        let edit = |text: &str| MemoryChange::Edit {
            partition: partition.clone(),
            id: id.into(),
            expected_rev: Some(1),
            operation: TextEdit::Append { text: text.into() },
        };
        let (left, right) = tokio::join!(
            memory.mutate(edit("L"), None),
            memory.mutate(edit("R"), None)
        );
        let (left, right) = (left.unwrap(), right.unwrap());
        assert!(matches!(
            (left, right),
            (
                MemoryOutcome::Written { revision: 2, .. },
                MemoryOutcome::Conflict { current_rev: 2, .. }
            ) | (
                MemoryOutcome::Conflict { current_rev: 2, .. },
                MemoryOutcome::Written { revision: 2, .. }
            )
        ));
        let thread = memory.read(&partition, id).await.unwrap().unwrap();
        assert!(["αL", "αR"].contains(&thread.body.as_str()));
        assert_eq!(thread.revision, 2);
        let global = memory
            .read(&MemoryPartition::Global, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(global.body, "global");
        assert!(
            memory
                .search(&partition, "global")
                .await
                .unwrap()
                .is_empty()
        );
    }
}
