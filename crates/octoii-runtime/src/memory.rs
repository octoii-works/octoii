use crate::LocalProfile;
use octoii_core::{
    extension::LocalFuture,
    index::{SearchIndex, SearchScope},
    memory::{MEMORY_ENTRIES, MemoryEntry, memory_key, memory_scope_id},
    schema::{decode, encode},
};
use octoii_ext_std::MemoryHost;
use siphon_db::{GcsParams, KeyRange};
use siphon_store::Durability;
use std::rc::Rc;
pub(crate) struct ProfileMemory(pub Rc<LocalProfile>);
impl MemoryHost for ProfileMemory {
    fn search<'a>(&'a self, query: &'a str) -> LocalFuture<'a, Vec<MemoryEntry>> {
        Box::pin(async move {
            let result = async {
                let scope = self.0.scope(memory_scope_id(self.0.authority_id()))?;
                if query.is_empty() {
                    let snapshot = scope.reader().snapshot().await?;
                    return scope
                        .reader()
                        .range(&snapshot, KeyRange::prefix(MEMORY_ENTRIES))
                        .await?
                        .into_values()
                        .map(|v| Ok(decode(&v)?))
                        .collect::<crate::Result<Vec<_>>>();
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
