use octoii_core::{BlockKind, BlockRef, ProcInstance, ProcRecord, SessionId};
use octoii_protocol::window::{MountedBlock, PaneRef};
use octoii_storage::codec::VersionedRecord;
use octoii_storage::{ReadView, Volume, WriteOp, keys::StoreKey};
use serde::{Deserialize, Serialize};

use super::{Result, StateStore, decode, put};

#[derive(Deserialize, Serialize)]
struct HostScene {
    owner: ProcInstance,
    title: String,
    packet: String,
}

impl VersionedRecord for HostScene {
    const SCHEMA_TAG: u16 = 0x1007;
}

impl StateStore {
    pub(crate) async fn write_scene(
        &self,
        proc: &ProcRecord,
        title: String,
        packet: String,
    ) -> Result<String> {
        let id = hex::encode(rand::random::<[u8; 16]>());
        let key = StoreKey::View(id.as_bytes()).encode();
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

    pub(crate) async fn controlled_scene(
        &self,
        session: SessionId,
        id: &str,
    ) -> Result<Option<MountedBlock>> {
        if id.len() != 32
            || !id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Ok(None);
        }
        let view = self.volumes.open_view(Volume::Session(session.0)).await?;
        let key = StoreKey::View(id.as_bytes()).encode();
        let Some(data) = view.get(&key).await? else {
            return Ok(None);
        };
        let HostScene {
            owner,
            title,
            packet,
        } = decode(&data)?;
        let kind = BlockKind::Scene(id.into());
        Ok(Some(MountedBlock {
            title,
            text: Some(packet),
            browser: None,
            browser_evidence: None,
            pane: PaneRef {
                block: BlockRef::for_kind(session, &kind),
                kind,
                owner,
                source_cursor: octoii_client::wire_storage::volume_cursor(view.cursor()),
                recorded: None,
            },
        }))
    }
}
