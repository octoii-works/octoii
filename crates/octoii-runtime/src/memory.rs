use crate::LocalProfile;
use octoii_core::{
    extension::LocalFuture,
    index::{SearchIndex, SearchScope},
    memory::{MemoryEntry, memory_key, memory_scope_id},
    schema::{decode, encode},
};
use octoii_ext_std::MemoryHost;
use siphon_db::GcsParams;
use siphon_store::Durability;
use std::rc::Rc;
pub(crate) struct ProfileMemory(pub Rc<LocalProfile>);

impl crate::Node {
    pub async fn save_skill(&self, title: String, body: String) -> crate::Result<()> {
        if title.trim().is_empty()
            || body.trim().is_empty()
            || title.len() > 200
            || body.len() > 64 * 1024
        {
            return Err(crate::Error::InvalidService(
                "provide a skill name and up to 64 KiB of instructions",
            ));
        }
        let id: [u8; 16] = rand::random();
        ProfileMemory(self.profile_handle())
            .put(&hex::encode(id), title.trim(), &body, "skill")
            .await
            .map_err(crate::Error::Extension)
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
                    );
                    match scope.commit(tx, at, Durability::FullSync).await {
                        Ok(_) => return Ok::<(), crate::Error>(()),
                        Err(siphon_db::DbError::Conflict) => continue,
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            .await;
            result.map_err(|e| e.to_string())
        })
    }
}
