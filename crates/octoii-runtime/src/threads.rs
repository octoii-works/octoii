use std::rc::Rc;

use octoii_core::schema::{Audience, ThreadMeta};
use octoii_ext_std::ThreadHost;
use serde_json::Value;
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
        let timeline = self
            .profile
            .history(&hex::encode(target.0))
            .await
            .map_err(octoii_ext_std::Error::external)?;
        let end = timeline.len();
        let recent = &timeline[end.saturating_sub(limit)..];
        Ok(serde_json::to_value(recent)?)
    }

    async fn create_child(
        &self,
        parent: ScopeId,
        title: &str,
        audience: Audience,
    ) -> octoii_ext_std::Result<ScopeId> {
        if parent != self.scope || audience == Audience::Root {
            return Err(octoii_ext_std::Error::Denied(
                "invalid child thread audience or parent".into(),
            ));
        }
        let mut child = self.metadata.clone();
        child.parent_thread_id = Some(child.thread_id.clone());
        child.title = title.into();
        child.audience = audience;
        self.profile
            .publish_thread(child)
            .await
            .map(|summary| summary.scope_id)
            .map_err(octoii_ext_std::Error::external)
    }
}
