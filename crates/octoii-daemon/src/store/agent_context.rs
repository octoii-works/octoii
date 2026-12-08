use bytes::Bytes;
use octoii_core::{ProcInstance, SessionId};
use octoii_storage::{AgentContext, ReadView, Volume, WriteOp, keys::StoreKey};

use super::{LEASE_MS, Result, StoreActor, decode, invalid_store, put};

const MAX_CONTEXT_BYTES: usize = 176 * 1024;

fn key(instance: ProcInstance) -> Bytes {
    let generation = instance.instance_gen.to_be_bytes();
    StoreKey::Driver {
        proc: instance.proc_id.0,
        key: &[b"agent-context/".as_slice(), &generation].concat(),
    }
    .encode()
}

async fn read(view: &impl ReadView, key: &[u8]) -> Result<Option<AgentContext>> {
    let Some(bytes) = view.get(key).await? else {
        return Ok(None);
    };
    if bytes.len() > MAX_CONTEXT_BYTES {
        return Err(invalid_store("oversized frozen Agent context"));
    }
    Ok(Some(decode(&bytes)?))
}

impl StoreActor {
    pub(crate) async fn freeze_agent_context(
        &self,
        session: SessionId,
        instance: ProcInstance,
        context: AgentContext,
    ) -> Result<AgentContext> {
        if context.instructions.len() + context.startup_context.len() + 32 > MAX_CONTEXT_BYTES {
            return Err(invalid_store("oversized frozen Agent context"));
        }
        self.call(move |store| {
            Box::pin(async move {
                let volume = Volume::Session(session.0);
                let lease = store.volumes.acquire_lease(volume, LEASE_MS).await?;
                let view = store.volumes.open_view(volume).await?;
                let key = key(instance);
                if let Some(frozen) = read(&view, &key).await? {
                    return Ok(frozen);
                }
                let writes = vec![
                    WriteOp::ExpectAbsent { key: key.clone() },
                    put(key, &context)?,
                ];
                store
                    .volumes
                    .commit(volume, &lease, Some(view.cursor()), writes)
                    .await?;
                Ok(context)
            })
        })
        .await
    }

    pub(crate) async fn agent_context(
        &self,
        session: SessionId,
        instance: ProcInstance,
    ) -> Result<AgentContext> {
        self.call(move |store| {
            Box::pin(async move {
                let view = store.volumes.open_view(Volume::Session(session.0)).await?;
                read(&view, &key(instance))
                    .await?
                    .ok_or_else(|| invalid_store("missing frozen Agent context"))
            })
        })
        .await
    }
}
