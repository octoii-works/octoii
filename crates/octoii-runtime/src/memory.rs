use crate::LocalProfile;
use octoii_core::{
    extension::LocalFuture,
    index::{SearchIndex, SearchScope},
    memory::{MemoryEntry, SKILL_SCOPE_TAG, memory_key, memory_scope_id},
    schema::{decode, encode},
};
use octoii_ext_std::MemoryHost;
use siphon_db::GcsParams;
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
            match (&change, current) {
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
    fn search<'a>(&'a self, query: &'a str) -> LocalFuture<'a, Vec<MemoryEntry>> {
        Box::pin(async move {
            let result = async {
                let scope = self.0.scope(memory_scope_id(self.0.authority_id()))?;
                if query.is_empty() {
                    return Ok(octoii_client::records::memory_entries(scope.reader()).await?);
                }
                let index = SearchIndex::load(
                    scope.reader(),
                    SearchScope::Memory,
                    GcsParams::basic(scope.id().0),
                )
                .await?;
                index
                    .search(query)
                    .into_iter()
                    .filter_map(|key| index.get(key))
                    .map(|v| Ok(decode(v)?))
                    .collect::<crate::Result<Vec<_>>>()
            }
            .await;
            result.map_err(|e| e.to_string())
        })
    }
    fn put<'a>(
        &'a self,
        id: &'a str,
        title: &'a str,
        body: &'a str,
        scope_tag: &'a str,
    ) -> LocalFuture<'a, ()> {
        Box::pin(async move {
            let result = async {
                let scope = self.0.scope(memory_scope_id(self.0.authority_id()))?;
                loop {
                    let mut tx = scope.begin().await?;
                    let at = self.0.commit_time(tx.snapshot())?;
                    tx.put(
                        memory_key(id),
                        encode(&MemoryEntry {
                            id: id.into(),
                            scope_tag: scope_tag.into(),
                            title: title.into(),
                            body: body.into(),
                            updated_hlc: at,
                        })?,
                    )?;
                    match scope.commit(tx, at, Durability::FullSync).await {
                        Ok(_) => return Ok::<(), crate::Error>(()),
                        Err(siphon_db::DbError::Conflict(_)) => continue,
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            .await;
            result.map_err(|e| e.to_string())
        })
    }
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
            .put("note", "Project notes", "Preserve this", "workspace")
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

        let entries = memory.search("").await.unwrap();
        assert!(entries.iter().any(|entry| {
            entry.id == "release"
                && entry.title == "Release notes"
                && entry.scope_tag == SKILL_SCOPE_TAG
        }));
        memory
            .change_skill("release", SkillChange::Delete)
            .await
            .unwrap();
        let entries = memory.search("").await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].body, "Preserve this");
    }
}
