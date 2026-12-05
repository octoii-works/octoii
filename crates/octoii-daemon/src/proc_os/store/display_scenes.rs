use octoii_client::ui_os::{ControlledBlock, PaneRef};
use octoii_core::proc_kernel::{BlockKind, BlockRef, ProcInstance, ProcRecord, SessionId};
use octoii_storage::{ReadView, SessionKey, Volume, WriteOp};
use serde::{Deserialize, Serialize};

use super::{ProcStore, Result, decode, put};

#[derive(Deserialize, Serialize)]
struct HostScene {
    owner: ProcInstance,
    title: String,
    packet: String,
}

impl ProcStore {
    pub(in crate::proc_os) async fn write_scene(
        &self,
        proc: &ProcRecord,
        title: String,
        packet: String,
    ) -> Result<String> {
        let id = hex::encode(rand::random::<[u8; 16]>());
        let key = SessionKey::View(id.as_bytes()).encode();
        let row = HostScene {
            owner: proc.instance(),
            title,
            packet,
        };
        self.commit(
            Volume::Session(proc.session_id.0),
            vec![WriteOp::ExpectAbsent { key: key.clone() }, put(key, &row)?],
        )
        .await?;
        Ok(id)
    }

    pub(in crate::proc_os) async fn controlled_scene(
        &self,
        session: SessionId,
        id: &str,
    ) -> Result<Option<ControlledBlock>> {
        if id.len() != 32
            || !id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Ok(None);
        }
        let view = self.volumes.open_view(Volume::Session(session.0)).await?;
        let key = SessionKey::View(id.as_bytes()).encode();
        let Some(data) = view.get(&key).await? else {
            return Ok(None);
        };
        let HostScene {
            owner,
            title,
            packet,
        } = decode(&data)?;
        let kind = BlockKind::Scene(id.into());
        Ok(Some(ControlledBlock {
            title,
            text: Some(packet),
            pane: PaneRef {
                block: BlockRef::for_kind(session, &kind),
                kind,
                owner,
                source_cursor: view.cursor().clone(),
                recorded: None,
            },
        }))
    }
}
