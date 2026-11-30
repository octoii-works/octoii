use std::rc::Rc;

use octoii_core::{
    agent::ThreadEvent,
    driver::DriverBinding,
    handoff::Handoff,
    permissions::Mode,
    schema::{Audience, ThreadMeta, decode},
};
use octoii_ext_std::ThreadHost;
use serde_json::Value;
use siphon_durable::ReadScopeCx;
use siphon_store::ScopeId;

use crate::LocalProfile;

pub(crate) struct ProfileThreads {
    profile: Rc<LocalProfile>,
    scope: ScopeId,
    metadata: ThreadMeta,
}

impl ProfileThreads {
    pub(crate) fn new(profile: Rc<LocalProfile>, scope: ScopeId, metadata: ThreadMeta) -> Self {
        Self {
            profile,
            scope,
            metadata,
        }
    }
}

#[async_trait::async_trait(?Send)]
impl ThreadHost for ProfileThreads {
    async fn read(&self, target: ScopeId, limit: usize) -> octoii_ext_std::Result<Value> {
        let recent = async {
            let thread = self.profile.thread(&hex::encode(target.0)).await?;
            let scope = self.profile.scope(thread.scope_id)?;
            let reader = scope.reader();
            let snapshot = reader.snapshot().await?;
            let events = ReadScopeCx::at(reader, &snapshot)
                .read_latest_events(limit)
                .await?;
            events
                .into_iter()
                .map(|(seq, raw)| Ok((seq, decode::<ThreadEvent>(&raw)?)))
                .collect::<crate::Result<Vec<_>>>()
        }
        .await
        .map_err(octoii_ext_std::Error::external)?;
        Ok(serde_json::to_value(recent)?)
    }

    async fn authorize_dispatch(
        &self,
        target: ScopeId,
        caller_mode: Mode,
    ) -> octoii_ext_std::Result<()> {
        let summary = self
            .profile
            .thread(&hex::encode(target.0))
            .await
            .map_err(octoii_ext_std::Error::external)?;
        if summary.scope_id != target {
            return Err(octoii_ext_std::Error::Denied(
                "thread identity does not match its scope".into(),
            ));
        }
        let metadata = self
            .profile
            .thread_metadata(target)
            .await
            .map_err(octoii_ext_std::Error::external)?;
        if !caller_mode.permits_target(metadata.mode) {
            return Err(octoii_ext_std::Error::Denied(
                "target thread has broader execution authority".into(),
            ));
        }
        Ok(())
    }

    async fn create_child(
        &self,
        parent: ScopeId,
        title: &str,
        audience: Audience,
        handoff: &Handoff,
    ) -> octoii_ext_std::Result<ScopeId> {
        if parent != self.scope || audience == Audience::Root {
            return Err(octoii_ext_std::Error::Denied(
                "invalid child thread audience or parent".into(),
            ));
        }
        if let Some(source) = &handoff.source_thread {
            if source.scope_id != parent {
                return Err(octoii_ext_std::Error::Denied(
                    "the handoff source must be the dispatching thread".into(),
                ));
            }
            let committed = async {
                let scope = self.profile.scope(parent)?;
                let reader = scope.reader();
                let snapshot = reader.snapshot().await?;
                let head = ReadScopeCx::at(reader, &snapshot).event_cursor().await?;
                Ok::<_, crate::Error>(source.seq.get() <= head)
            }
            .await
            .map_err(octoii_ext_std::Error::external)?;
            if !committed {
                return Err(octoii_ext_std::Error::Denied(
                    "the handoff source cursor has not been committed".into(),
                ));
            }
        }
        let mut child = self.metadata.clone();
        child.parent_thread_id = Some(child.thread_id.clone());
        child.title = title.into();
        child.audience = audience;
        child.driver_binding = DriverBinding::OctoiiNative;
        self.profile
            .publish_thread(child, Some(handoff))
            .await
            .map(|summary| summary.scope_id)
            .map_err(octoii_ext_std::Error::external)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use octoii_client::NewThread;
    use octoii_core::{
        driver::ProviderHandleChain,
        handoff::{HandoffAnchor, ThreadCursor},
        schema::{HANDOFF, PROVIDER_HANDLE_CHAIN},
    };

    use super::*;

    #[tokio::test]
    async fn child_thread_retains_handoff_references_with_its_new_chain() {
        let directory = tempfile::tempdir().unwrap();
        let profile = Rc::new(LocalProfile::init(directory.path()).await.unwrap());
        let parent = profile
            .create_thread(NewThread {
                title: "Parent".into(),
                model: "fixture".into(),
                mode: Mode::Default,
                workspace: None,
            })
            .await
            .unwrap();
        let metadata = profile.thread_metadata(parent.scope_id).await.unwrap();
        let host = ProfileThreads::new(Rc::clone(&profile), parent.scope_id, metadata);
        let mut handoff = Handoff {
            narrative: "## Next step\n\nInspect the result.".into(),
            source_thread: Some(ThreadCursor {
                scope_id: parent.scope_id,
                seq: NonZeroU64::MIN,
            }),
            anchors: vec![HandoffAnchor::ArtifactId {
                source: parent.scope_id,
                artifact_id: "result".into(),
            }],
            output_schema: None,
        };
        assert!(
            host.create_child(parent.scope_id, "Child", Audience::Explorer, &handoff)
                .await
                .is_err()
        );
        handoff.source_thread = None;
        let child = host
            .create_child(parent.scope_id, "Child", Audience::Explorer, &handoff)
            .await
            .unwrap();
        let metadata = profile.thread_metadata(child).await.unwrap();
        assert_eq!(
            metadata.parent_thread_id.as_deref(),
            Some(parent.id.as_str())
        );
        assert_eq!(metadata.driver_binding, DriverBinding::OctoiiNative);
        let scope = profile.scope(child).unwrap();
        let reader = scope.reader();
        let snapshot = reader.snapshot().await.unwrap();
        let read = ReadScopeCx::at(reader, &snapshot);
        let handoff_wire = read.get(HANDOFF).await.unwrap().unwrap();
        assert_eq!(decode::<Handoff>(handoff_wire.as_ref()).unwrap(), handoff);
        let chain = read.get(PROVIDER_HANDLE_CHAIN).await.unwrap().unwrap();
        assert_eq!(
            decode::<ProviderHandleChain>(chain.as_ref()).unwrap(),
            ProviderHandleChain::new(child)
        );
        assert!(host.authorize_dispatch(child, Mode::Plan).await.is_err());
    }
}
