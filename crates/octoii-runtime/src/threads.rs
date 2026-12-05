use std::{num::NonZeroU64, rc::Rc, time::Duration};

use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    advisory::{ADVISORIES, Advisory},
    agent::{AgentState, ThreadEvent},
    catalog::{HARNESS_INSTANCES, HarnessInstanceDescriptor, ThreadSummary, harness_instance_key},
    driver::{DriverBinding, ExternalBindingState, HandoffReason},
    handoff::{Handoff, HandoffAnchor, ThreadCursor},
    index::{SearchIndex, SearchScope},
    memory::MemoryPartition,
    permissions::Mode,
    schema::{
        Audience, STATE, THREAD_OUTPUT, ThreadLineage, ThreadMeta, artifact_key, decode, view_key,
    },
    view::{ArtifactManifest, DurableView},
};
use octoii_ext_std::{
    ChildDispatch, ChildKind, Error, GitExtension, HandoffProfile, MemoryHost, Result, ThreadHost,
    ThreadWait,
};
use serde_json::{Value, json};
use siphon_db::{GcsParams, KeyRange};
use siphon_durable::ReadScopeCx;
use siphon_store::{RefStore, ScopeId, WatchFilter};

use crate::{ExecutionHost, LocalProfile, memory::ProfileMemory};

pub(crate) struct ProfileThreads {
    profile: Rc<LocalProfile>,
    scope: ScopeId,
    metadata: ThreadMeta,
    execution: Option<Rc<dyn ExecutionHost>>,
}

pub(crate) fn may_read_thread(caller: &ThreadMeta, thread: &ThreadSummary) -> bool {
    caller.thread_id == thread.id
        || caller
            .workspace_id
            .as_ref()
            .is_some_and(|id| thread.workspace_id.as_ref() == Some(id))
        || thread.lineage.parent_thread() == Some(caller.thread_id.as_str())
        || caller.lineage.parent_thread() == Some(thread.id.as_str())
}

impl ProfileThreads {
    pub(crate) fn new(
        profile: Rc<LocalProfile>,
        scope: ScopeId,
        metadata: ThreadMeta,
        execution: Option<Rc<dyn ExecutionHost>>,
    ) -> Self {
        Self {
            profile,
            scope,
            metadata,
            execution,
        }
    }

    async fn authorized(&self, target: ScopeId) -> Result<ThreadSummary> {
        match self.profile.thread(&hex::encode(target.0)).await {
            Ok(summary)
                if summary.scope_id == target && may_read_thread(&self.metadata, &summary) =>
            {
                Ok(summary)
            }
            Ok(_) | Err(crate::Error::UnknownThread(_)) => Err(Error::Denied(
                "thread is outside the caller's authorized scope".into(),
            )),
            Err(error) => Err(Error::external(error)),
        }
    }

    async fn caller(&self, mode: Mode) -> Result<ThreadMeta> {
        let caller = self
            .profile
            .thread_metadata(self.scope)
            .await
            .map_err(Error::external)?;
        if caller.mode != mode || caller.audience == Audience::Explorer || caller.mode == Mode::Plan
        {
            return Err(Error::Denied(
                "caller lacks thread mutation authority".into(),
            ));
        }
        Ok(caller)
    }

    async fn cursor(&self, source: ScopeId) -> Result<u64> {
        self.authorized(source).await?;
        let scope = self.profile.scope(source).map_err(Error::external)?;
        let reader = scope.reader();
        let snapshot = reader.snapshot().await.map_err(Error::external)?;
        ReadScopeCx::at(reader, &snapshot)
            .event_cursor()
            .await
            .map_err(Error::external)
    }

    async fn validate_handoff(&self, handoff: &Handoff) -> Result<()> {
        handoff
            .validate()
            .map_err(|message| Error::Invalid(message.into()))?;
        if let Some(cursor) = &handoff.source_thread
            && cursor.seq.get() > self.cursor(cursor.scope_id).await?
        {
            return Err(Error::Denied(
                "handoff source cursor has not been committed".into(),
            ));
        }
        for anchor in &handoff.anchors {
            match anchor {
                HandoffAnchor::ViewRef {
                    source,
                    view_id,
                    anchor,
                } => {
                    self.authorized(*source).await?;
                    let scope = self.profile.scope(*source).map_err(Error::external)?;
                    let reader = scope.reader();
                    let snapshot = reader.snapshot().await.map_err(Error::external)?;
                    let value = reader
                        .get(&snapshot, &view_key(view_id))
                        .await
                        .map_err(Error::external)?
                        .ok_or(Error::Missing("handoff view"))?;
                    let view: DurableView = decode(value.as_ref())?;
                    if view.id != *view_id {
                        return Err(Error::Missing("handoff view"));
                    }
                    if let octoii_core::view::ViewAnchor::Lines { start, end } = anchor
                        && (*start == 0 || end < start)
                    {
                        return Err(Error::Invalid(
                            "view reference line range must be positive and ordered".into(),
                        ));
                    }
                }
                HandoffAnchor::ArtifactId {
                    source,
                    artifact_id,
                } => {
                    self.authorized(*source).await?;
                    let scope = self.profile.scope(*source).map_err(Error::external)?;
                    let reader = scope.reader();
                    let snapshot = reader.snapshot().await.map_err(Error::external)?;
                    let value = reader
                        .get(&snapshot, &artifact_key(artifact_id))
                        .await
                        .map_err(Error::external)?
                        .ok_or(Error::Missing("handoff artifact"))?;
                    let artifact: ArtifactManifest = decode(value.as_ref())?;
                    if artifact.id != *artifact_id {
                        return Err(Error::Missing("handoff artifact"));
                    }
                }
                HandoffAnchor::ScratchpadKey { source, key } => {
                    self.authorized(*source).await?;
                    let memory = ProfileMemory(self.profile.clone());
                    if memory
                        .read(&MemoryPartition::Thread(*source), key)
                        .await
                        .map_err(Error::External)?
                        .is_none()
                    {
                        return Err(Error::Missing("handoff scratchpad key"));
                    }
                }
                HandoffAnchor::GitRef {
                    workspace_id,
                    revision,
                } => {
                    if self.metadata.workspace_id.as_ref() != Some(workspace_id) {
                        return Err(Error::Denied(
                            "handoff Git reference is outside this workspace".into(),
                        ));
                    }
                    let root = self
                        .profile
                        .workspace_root(workspace_id)
                        .await
                        .map_err(Error::external)?;
                    GitExtension::new(root)
                        .command(&[
                            "rev-parse",
                            "--verify",
                            "--end-of-options",
                            &format!("{revision}^{{object}}"),
                        ])
                        .await
                        .map_err(Error::External)?;
                }
            }
        }
        Ok(())
    }
}

#[async_trait::async_trait(?Send)]
impl ThreadHost for ProfileThreads {
    async fn list(&self) -> Result<Value> {
        let threads = self.profile.threads().await.map_err(Error::external)?;
        let mut result = Vec::new();
        for thread in threads
            .into_iter()
            .filter(|thread| may_read_thread(&self.metadata, thread))
        {
            let scope = self
                .profile
                .scope(thread.scope_id)
                .map_err(Error::external)?;
            let reader = scope.reader();
            let snapshot = reader.snapshot().await.map_err(Error::external)?;
            let advisories = reader
                .range(&snapshot, KeyRange::prefix(ADVISORIES))
                .await
                .map_err(Error::external)?
                .into_values()
                .map(|value| decode::<Advisory>(&value))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            result.push(json!({"thread":thread,"advisories":advisories}));
        }
        Ok(json!(result))
    }

    async fn read(&self, target: ScopeId, limit: usize) -> Result<Value> {
        let thread = self.authorized(target).await?;
        let scope = self
            .profile
            .scope(thread.scope_id)
            .map_err(Error::external)?;
        let reader = scope.reader();
        let snapshot = reader.snapshot().await.map_err(Error::external)?;
        let events = ReadScopeCx::at(reader, &snapshot)
            .read_latest_events(limit)
            .await
            .map_err(Error::external)?
            .into_iter()
            .map(|(seq, raw)| Ok(json!({"seq":seq,"event":decode::<ThreadEvent>(&raw)?})))
            .collect::<Result<Vec<_>>>()?;
        Ok(json!(events))
    }

    async fn search(&self, target: Option<ScopeId>, query: &str, limit: usize) -> Result<Value> {
        let mut threads = if let Some(target) = target {
            vec![self.authorized(target).await?]
        } else {
            self.profile
                .threads()
                .await
                .map_err(Error::external)?
                .into_iter()
                .filter(|thread| may_read_thread(&self.metadata, thread))
                .collect()
        };
        threads.sort_by_key(|thread| std::cmp::Reverse(thread.updated_hlc));
        let mut matches = Vec::new();
        for thread in threads {
            let scope = self
                .profile
                .scope(thread.scope_id)
                .map_err(Error::external)?;
            let index = SearchIndex::load(
                scope.reader(),
                SearchScope::Thread,
                GcsParams::basic(scope.id().0),
            )
            .await
            .map_err(Error::external)?;
            for key in index
                .search(query)
                .into_iter()
                .rev()
                .take(limit - matches.len())
            {
                if let Some(event) = index.get(key) {
                    let seq = key
                        .strip_prefix(octoii_core::schema::EVENTS)
                        .and_then(|bytes| bytes.try_into().ok())
                        .map(u64::from_be_bytes);
                    matches.push(
                        json!({"id": thread.id, "seq":seq, "event":decode::<ThreadEvent>(event)?}),
                    );
                }
            }
            if matches.len() >= limit {
                break;
            }
        }
        Ok(json!(matches))
    }

    async fn authorize_wait(&self, target: ScopeId) -> Result<()> {
        if target == self.scope {
            return Err(Error::Denied("a thread cannot wait on itself".into()));
        }
        self.authorized(target).await?;
        Ok(())
    }

    async fn wait(
        &self,
        target: ScopeId,
        timeout: Duration,
        after_turn: Option<u64>,
    ) -> Result<ThreadWait> {
        self.authorize_wait(target).await?;
        let scope = self.profile.scope(target).map_err(Error::external)?;
        let reader = scope.reader();
        let mut updates = reader.refs().watch_refs(WatchFilter::Scope(target));
        let min_turn = after_turn.unwrap_or(0);
        let check_settled = || async {
            let snapshot = reader.snapshot().await.map_err(Error::external)?;
            let state = reader
                .get(&snapshot, STATE)
                .await
                .map_err(Error::external)?
                .map(|wire| decode::<AgentState>(wire.as_ref()))
                .transpose()?
                .unwrap_or_default();
            if let Some(completed_turn) = state.settled_turn()
                && completed_turn > min_turn
            {
                return Result::Ok(Some(ThreadWait::Settled { completed_turn }));
            }
            Result::Ok(None)
        };
        if let Some(settled) = check_settled().await? {
            return Ok(settled);
        }
        if timeout.is_zero() {
            return Ok(ThreadWait::EndTurn);
        }
        let status = async {
            loop {
                updates
                    .recv()
                    .await
                    .ok_or(Error::Missing("thread event subscription"))?;
                if let Some(settled) = check_settled().await? {
                    return Ok(settled);
                }
            }
        };
        tokio::time::timeout(timeout, status)
            .await
            .unwrap_or(Ok(ThreadWait::EndTurn))
    }

    async fn profiles(&self) -> Result<Value> {
        let profile = &self.profile;
        let catalog = profile.catalog();
        let reader = catalog.reader();
        let snapshot = reader.snapshot().await.map_err(Error::external)?;
        let mut result = vec![json!({"kind":"octoii_native"})];
        if self
            .execution
            .as_ref()
            .is_some_and(|host| host.supports_external_harnesses())
        {
            for value in reader
                .range(&snapshot, KeyRange::prefix(HARNESS_INSTANCES))
                .await
                .map_err(Error::external)?
                .into_values()
            {
                let descriptor: HarnessInstanceDescriptor = decode(value.as_ref())?;
                if descriptor.identity.host == profile.device_id() {
                    result.push(json!({"kind":"external","instance":descriptor}));
                }
            }
        }
        Ok(json!(result))
    }

    async fn output_for_merge(&self, source: ScopeId, target: ScopeId) -> Result<Value> {
        let source = self.authorized(source).await?;
        let target = self.authorized(target).await?;
        if source.lineage.parent_thread() != Some(target.id.as_str()) {
            return Err(Error::Denied(
                "source must have been forked from the target thread".into(),
            ));
        }
        let scope = self
            .profile
            .scope(source.scope_id)
            .map_err(Error::external)?;
        let reader = scope.reader();
        let snapshot = reader.snapshot().await.map_err(Error::external)?;
        let value = reader
            .get(&snapshot, THREAD_OUTPUT)
            .await
            .map_err(Error::external)?
            .ok_or(Error::Missing("structured fork output"))?;
        Ok(decode(value.as_ref())?)
    }

    async fn authorize_dispatch(&self, target: ScopeId, caller_mode: Mode) -> Result<Option<u64>> {
        self.caller(caller_mode).await?;
        self.authorized(target).await?;
        let metadata = self
            .profile
            .thread_metadata(target)
            .await
            .map_err(Error::external)?;
        if !caller_mode.permits_target(metadata.mode) {
            return Err(Error::Denied(
                "target thread has broader execution authority".into(),
            ));
        }
        let scope = self.profile.scope(target).map_err(Error::external)?;
        let reader = scope.reader();
        let snapshot = reader.snapshot().await.map_err(Error::external)?;
        let state = reader
            .get(&snapshot, STATE)
            .await
            .map_err(Error::external)?
            .map(|wire| decode::<AgentState>(wire.as_ref()))
            .transpose()?
            .unwrap_or_default();
        Ok(state.completed_turn)
    }

    async fn create_child(
        &self,
        parent: ScopeId,
        effect: DispatchId,
        mode: Mode,
        request: ChildDispatch<'_>,
    ) -> Result<ScopeId> {
        let ChildDispatch {
            title,
            audience,
            kind,
            handoff,
        } = request;
        if parent != self.scope || audience == Audience::Root {
            return Err(Error::Denied(
                "invalid child thread audience or parent".into(),
            ));
        }
        let mut child = self.caller(mode).await?;
        self.validate_handoff(handoff).await?;
        let mut hash = blake3::Hasher::new_derive_key("octoii/v1/child-thread");
        hash.update(&parent.0);
        hash.update(&effect.0);
        let mut id = [0; 16];
        id.copy_from_slice(&hash.finalize().as_bytes()[..16]);
        let parent_id = child.thread_id.clone();
        child.lineage = match kind {
            ChildKind::Subagent {
                parent_turn,
                batch_id,
                role,
            } => ThreadLineage::Subagent {
                parent: parent_id,
                parent_turn,
                batch_id: batch_id.map(str::to_owned),
                role: role.map(str::to_owned),
            },
            ChildKind::Fork { source_seq } => ThreadLineage::Fork {
                source: parent_id,
                source_seq,
            },
            ChildKind::GroupMember { group_id, role } => ThreadLineage::GroupMember {
                group_id: group_id.to_owned(),
                coordinator: parent_id,
                role: role.to_owned(),
            },
        };
        child.title = title.into();
        child.audience = audience;
        child.driver_binding = DriverBinding::OctoiiNative;
        self.profile
            .publish_thread_as(ScopeId(id), child, Some(handoff))
            .await
            .map(|summary| summary.scope_id)
            .map_err(Error::external)
    }

    async fn fork(
        &self,
        effect: DispatchId,
        mode: Mode,
        from_seq: Option<NonZeroU64>,
    ) -> Result<(ScopeId, Handoff)> {
        let head = self.cursor(self.scope).await?;
        let seq = from_seq.or_else(|| NonZeroU64::new(head));
        let handoff = Handoff {
            narrative: "Explore this task in a separate thread using the committed source cursor."
                .into(),
            source_thread: seq.map(|seq| ThreadCursor {
                scope_id: self.scope,
                seq,
            }),
            anchors: Vec::new(),
            output_schema: None,
        };
        let title = format!(
            "Fork of {}",
            self.metadata.title.chars().take(120).collect::<String>()
        );
        let scope = self
            .create_child(
                self.scope,
                effect,
                mode,
                ChildDispatch {
                    title: &title,
                    audience: Audience::Explorer,
                    kind: ChildKind::Fork {
                        source_seq: seq.map_or(0, NonZeroU64::get),
                    },
                    handoff: &handoff,
                },
            )
            .await?;
        Ok((scope, handoff))
    }

    async fn authorize_move(&self, mode: Mode, thread: ScopeId, destination: &str) -> Result<()> {
        let caller = self.caller(mode).await?;
        if thread != self.scope {
            return Err(Error::Denied(
                "a thread can move only its own execution binding".into(),
            ));
        }
        if caller.workspace_id.as_deref() == Some(destination) {
            return Err(Error::Invalid("thread already uses that workspace".into()));
        }
        self.profile
            .workspace_root(destination)
            .await
            .map_err(Error::external)?;
        Ok(())
    }

    async fn prepare_handoff(
        &self,
        mode: Mode,
        target: HandoffProfile,
        handoff: &Handoff,
    ) -> Result<DriverBinding> {
        let caller = self.caller(mode).await?;
        self.validate_handoff(handoff).await?;
        let binding = match target {
            HandoffProfile::OctoiiNative => DriverBinding::OctoiiNative,
            HandoffProfile::External { instance } => {
                let execution = self
                    .execution
                    .as_ref()
                    .filter(|host| {
                        host.supports_external_harnesses()
                            && instance.host == self.profile.device_id()
                    })
                    .ok_or_else(|| {
                        Error::Denied(
                            "target profile is not available on this execution host".into(),
                        )
                    })?;
                if matches!(&caller.driver_binding, DriverBinding::External { instance: current, .. } if *current == instance)
                {
                    return Err(Error::Invalid("thread already uses that profile".into()));
                }
                let descriptor = self
                    .profile
                    .catalog_value::<HarnessInstanceDescriptor>(harness_instance_key(&instance))
                    .await
                    .map_err(Error::external)?
                    .filter(|descriptor| descriptor.identity == instance)
                    .ok_or(Error::Missing("harness profile"))?;
                let project = caller
                    .workspace_id
                    .as_deref()
                    .ok_or(Error::Missing("workspace"))?;
                self.profile
                    .workspace_root(project)
                    .await
                    .map_err(Error::external)?;
                execution
                    .harness(&self.profile, &caller, &descriptor)
                    .await
                    .map_err(Error::External)?;
                DriverBinding::External {
                    instance: descriptor.identity,
                    state: ExternalBindingState::NeedsHandoff {
                        reason: HandoffReason::ProfileChanged,
                    },
                }
            }
        };
        if binding == caller.driver_binding {
            return Err(Error::Invalid("thread already uses that profile".into()));
        }
        Ok(binding)
    }
}

#[cfg(test)]
mod tests {
    use octoii_client::NewThread;
    use octoii_core::{
        driver::ProviderHandleChain,
        schema::{HANDOFF, PROVIDER_HANDLE_CHAIN, encode},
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
        let host = ProfileThreads::new(Rc::clone(&profile), parent.scope_id, metadata, None);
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
        fn request(handoff: &Handoff) -> ChildDispatch<'_> {
            ChildDispatch {
                title: "Child",
                audience: Audience::Explorer,
                kind: ChildKind::Subagent {
                    parent_turn: 1,
                    batch_id: None,
                    role: None,
                },
                handoff,
            }
        }
        let effect = DispatchId([13; 16]);
        assert!(
            host.create_child(parent.scope_id, effect, Mode::Default, request(&handoff))
                .await
                .is_err()
        );
        handoff.source_thread = None;
        assert!(
            host.create_child(parent.scope_id, effect, Mode::Default, request(&handoff))
                .await
                .is_err()
        );
        let parent_scope = profile.scope(parent.scope_id).unwrap();
        let mut tx = parent_scope.begin().await.unwrap();
        tx.put(
            artifact_key("result"),
            encode(&ArtifactManifest {
                id: "result".into(),
                title: "Result".into(),
                revision: 1,
                files: Default::default(),
            })
            .unwrap(),
        )
        .unwrap();
        let at = profile.commit_time(tx.snapshot()).unwrap();
        parent_scope
            .commit(tx, at, siphon_store::Durability::FullSync)
            .await
            .unwrap();
        let child = host
            .create_child(parent.scope_id, effect, Mode::Default, request(&handoff))
            .await
            .unwrap();
        assert_eq!(
            host.create_child(parent.scope_id, effect, Mode::Default, request(&handoff))
                .await
                .unwrap(),
            child
        );
        let metadata = profile.thread_metadata(child).await.unwrap();
        assert_eq!(metadata.lineage.parent_thread(), Some(parent.id.as_str()));
        assert!(metadata.lineage.is_subagent());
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

        let publish_completion = async {
            tokio::task::yield_now().await;
            let mut state = AgentState::default();
            state.completed_turn = Some(3);
            let mut tx = scope.begin().await.unwrap();
            tx.put(STATE, encode(&state).unwrap()).unwrap();
            let at = profile.commit_time(tx.snapshot()).unwrap();
            scope
                .commit(tx, at, siphon_store::Durability::FullSync)
                .await
                .unwrap();
        };
        let (waited, ()) = tokio::join!(
            host.wait(child, Duration::from_secs(5), None),
            publish_completion
        );
        assert!(matches!(
            waited.unwrap(),
            ThreadWait::Settled { completed_turn: 3 }
        ));
    }
}
