#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        collections::{BTreeMap, VecDeque},
        future::pending,
        num::{NonZeroU64, NonZeroUsize},
        pin::pin,
        rc::Rc,
        sync::Arc,
        task::Poll,
    };

    use bytes::Bytes;
    use ed25519_dalek::SigningKey;
    use serde::de::DeserializeOwned;
    use serde_json::json;
    use siphon::sync::{
        ApplyOutcome, SyncAction, SyncFrame, SyncOptions, SyncPreference, SyncSession,
        TransferPlan, WireChunk,
    };
    use siphon_db::{BlobStore, InlineWorkPool, KeyRange, Scope, ScopeConfig, ScopeSnapshot};
    use siphon_durable::{
        Clock, DurableEngine, DurableError, DurableLimits, EffectId, EffectRunner, EffectTicket,
        ReadScopeCx, RoutedSignal, SignalId, SignalRouter, Step, TurnCx, commit_turn,
        drain_detached_inbox,
    };
    use siphon_store::{
        AuthorizedRefStore, ChunkPin, ChunkStore, CipherSuite, Codec, DeviceId, DeviceRoster,
        Durability, EncryptedChunkAccess, FaultInjectingStore, HlcTimestamp, MasterRootKey,
        MemStore, Padding, Permission, PersonalMembership, PersonalVerifier, RefStore,
        RosterDevice, ScopeId, ScopeKeyMode, StorageFault, TieredStore, WatermarkTracker,
    };

    use crate::{
        agent::{
            AgentError, AgentMachine, AgentPhase, AgentState, AgentToolPolicy, ApprovalDecision,
            ApprovalIntent, ApprovalOutcome, ApprovalRequest, ApprovalResolution, ArtifactMutation,
            AutomationRun, AutomationRunOutcome, AutomationRunStatus, AutomationState, InboxItem,
            LLM_EFFECT_KIND, LlmTurnInput, MessagePart, QueuedMessage, QueuedMessageAction,
            QueuedMessageId, REVIEW_EFFECT_KIND, ScriptAction, ScriptCall, ScriptCheckpoint,
            ScriptHistory, ScriptYield, SettledBatch, SignedApprovalResolution, ThreadEvent,
            ToolEffectInput, ToolEffectOutput, ToolEffectStatus, ToolWait, UserMessage,
            ViewMutation, WatchControl, WatchDirective, WatchRecord, WatchTrigger, drain_inbox,
            read_timeline, retained_turn_id, revert_thread_checkpoint, script_key, submit_inbox,
            turn_checkpoint,
        },
        compaction::Window,
        llm::{
            FileRef, InputContent, LlmProvider, LlmRequest, LlmResponse, MockLlmProvider, ToolCall,
        },
        permissions::{Effect, Mode},
        routing::DeviceSelector,
        schema::{
            Audience, INBOX, META, STATE, ThreadMeta, artifact_key, decode, encode,
            thread_policies, view_key, working_memory_key,
        },
        stream::LiveEventBus,
        view::{
            ArtifactEntry, ArtifactManifest, DurableView, SurfaceContent, ViewKind, ViewPayload,
        },
    };

    const SCOPE: ScopeId = ScopeId([42; 16]);
    const SUITE: CipherSuite = CipherSuite::Aes256GcmSiv;
    const ARTIFACT_DATA: &[u8] = b"An encrypted report produced in the VPS epoch.";
    const LEASE_MS: NonZeroU64 = NonZeroU64::new(50).unwrap();
    const MAC_SIGNER: u8 = 2;
    const IPHONE_SIGNER: u8 = 3;
    const VPS_SIGNER: u8 = 4;

    type Storage = Arc<FaultInjectingStore<MemStore>>;
    type Verifier = Arc<PersonalVerifier>;
    type Membership = Arc<PersonalMembership>;
    type Replica<R = Storage> = Scope<Storage, R, Verifier, Membership>;
    type Authority = Arc<AuthorizedRefStore<Storage, Verifier>>;
    type Session = SyncSession<Verifier, Membership>;

    #[derive(Default)]
    struct Outbox(RefCell<Vec<RoutedSignal>>);

    impl SignalRouter for Outbox {
        async fn send(&self, signal: RoutedSignal) -> siphon_durable::Result<()> {
            self.0.borrow_mut().push(signal);
            Ok(())
        }
    }

    #[derive(Clone)]
    struct SimClock(Rc<Cell<u64>>);

    impl Clock for SimClock {
        fn now_ms(&self) -> u64 {
            self.0.get()
        }

        async fn sleep_until(&self, at_ms: u64) {
            if self.now_ms() < at_ms {
                pending::<()>().await;
            }
        }
    }

    struct SimCluster {
        mac: Replica,
        iphone: Replica,
        vps: Replica,
        mac_executor: Replica<Authority>,
        vps_executor: Replica<Authority>,
        relay: Storage,
        verifier: Verifier,
        membership: Membership,
        clock: SimClock,
    }

    impl SimCluster {
        fn new() -> Self {
            Self::for_scope(SCOPE)
        }

        fn for_scope(scope_id: ScopeId) -> Self {
            let authority = SigningKey::from_bytes(&[1; 32]);
            let signers = [MAC_SIGNER, IPHONE_SIGNER, VPS_SIGNER].map(signing_key);
            let mut roster = DeviceRoster::new(scope_id, 0, 0, ScopeKeyMode::Derived);
            for (index, signer) in signers.iter().enumerate() {
                let mut permissions =
                    std::collections::BTreeSet::from([Permission::Read, Permission::Write]);
                if index != 1 {
                    permissions.insert(Permission::AcquireLease);
                }
                roster.devices.insert(
                    DeviceId(signer.verifying_key().to_bytes()),
                    RosterDevice {
                        agreement_key: [0; 32],
                        permissions,
                    },
                );
            }
            roster.sign(&authority).unwrap();
            let mut verifier = PersonalVerifier::new(authority.verifying_key());
            let roster_id = verifier.install_roster(roster.clone()).unwrap();
            let mut membership = PersonalMembership::new(
                PersonalVerifier::new(authority.verifying_key()),
                MasterRootKey([9; 32]),
            );
            membership.install_roster(roster).unwrap();
            let verifier = Arc::new(verifier);
            let membership = Arc::new(membership);
            let mut config = ScopeConfig::new(scope_id);
            config.auth_ref = Some(roster_id);

            let relay = Self::store();
            let refs = Arc::new(AuthorizedRefStore {
                store: relay.clone(),
                auth: verifier.clone(),
            });
            let [mac_signer, iphone_signer, vps_signer] = signers;
            let replica = |signer: &SigningKey| {
                let store = Self::store();
                open_scope(store.clone(), store, signer, &verifier, &membership, config)
            };
            let executor = |signer: &SigningKey| {
                open_scope(
                    relay.clone(),
                    refs.clone(),
                    signer,
                    &verifier,
                    &membership,
                    config,
                )
            };
            Self {
                mac: replica(&mac_signer),
                iphone: replica(&iphone_signer),
                vps: replica(&vps_signer),
                mac_executor: executor(&mac_signer),
                vps_executor: executor(&vps_signer),
                relay,
                verifier,
                membership,
                clock: SimClock(Rc::new(Cell::new(1_000))),
            }
        }

        fn store() -> Storage {
            Arc::new(FaultInjectingStore::with_schedule(
                MemStore::new(),
                [(1, StorageFault::Delay(2))],
            ))
        }

        fn at(&self, now: u64) -> HlcTimestamp {
            self.clock.0.set(now);
            HlcTimestamp {
                physical_ms: now,
                logical: 0,
                node_id: 0,
            }
        }

        async fn initialize(&self, mode: Mode) {
            self.initialize_with_workspace(mode, None).await;
        }

        async fn initialize_with_workspace(&self, mode: Mode, workspace_id: Option<String>) {
            let mac_scope = &self.mac_executor;
            let at = self.at(1_000);
            let mut tx = mac_scope.begin().await.unwrap();
            tx.put(
                META,
                encode(&ThreadMeta {
                    thread_id: "thread".into(),
                    title: "Recovery".into(),
                    model: "mock".into(),
                    driver_binding: crate::driver::DriverBinding::OctoiiNative,
                    mode,
                    workspace_id,
                    lineage: crate::schema::ThreadLineage::Root,
                    audience: Audience::Root,
                    system_prompt_hash: [0; 32],
                    created_hlc: at,
                })
                .unwrap(),
            )
            .unwrap();
            mac_scope
                .commit(tx, at, Durability::FullSync)
                .await
                .unwrap();
        }

        async fn pull<S: RefStore, R: RefStore>(
            &self,
            source: &Replica<S>,
            receiver: &Replica<R>,
        ) -> usize {
            let mut source = self.peer(source).await;
            let mut receiver = self.peer(receiver).await;
            if !source
                .snapshot
                .head()
                .is_some_and(|head| head.is_detached())
            {
                receiver.session.start_catalog();
            }
            for _ in 0..256 {
                let mut progressed = false;
                progressed |= forward(&mut source, &mut receiver).await;
                progressed |= forward(&mut receiver, &mut source).await;
                if !progressed {
                    return receiver.queued_inbox;
                }
            }
            panic!("Siphon simulation did not quiesce");
        }

        async fn peer<'a, R: RefStore>(&self, scope: &'a Replica<R>) -> Peer<'a, R> {
            let canonical = scope.reader().snapshot().await.unwrap();
            let snapshot = scope
                .reader()
                .snapshot_non_fenced(scope.writer())
                .await
                .unwrap();
            let mut session = SyncSession::new(
                self.verifier.clone(),
                self.membership.clone(),
                WatermarkTracker::new(),
                canonical.head().cloned(),
                SyncOptions {
                    preference: SyncPreference::Merkle,
                    suite: SUITE,
                    codec: Codec::None,
                    padding: Padding::None,
                    relay_salt: [6; 32],
                },
            )
            .unwrap();
            if snapshot.head().is_some_and(|head| head.is_detached()) {
                session
                    .offer_detached(snapshot.head().unwrap().clone())
                    .unwrap();
            }
            Peer {
                scope,
                snapshot,
                session,
                pins: ChunkPin::default(),
                clock: self.clock.clone(),
                queued_inbox: 0,
            }
        }
    }

    fn open_scope<R>(
        chunks: Storage,
        refs: R,
        signer: &SigningKey,
        verifier: &Verifier,
        membership: &Membership,
        config: ScopeConfig,
    ) -> Replica<R> {
        let access = EncryptedChunkAccess::new(
            chunks,
            membership.clone(),
            SUITE,
            Codec::None,
            Padding::None,
        );
        Scope::new(
            siphon_db::ScopeReader::new(
                access,
                refs,
                verifier.clone(),
                config,
                std::sync::Arc::new(siphon_db::NodeCache::default()),
            ),
            signer.clone(),
            InlineWorkPool,
        )
    }

    struct Peer<'a, R> {
        scope: &'a Replica<R>,
        snapshot: ScopeSnapshot,
        session: Session,
        pins: ChunkPin,
        clock: SimClock,
        queued_inbox: usize,
    }

    async fn forward<S: RefStore, R: RefStore>(
        source: &mut Peer<'_, S>,
        target: &mut Peer<'_, R>,
    ) -> bool {
        let Some(frame) = source.session.poll_frame() else {
            return false;
        };
        let wire = frame.encode().unwrap();
        let decoded = SyncFrame::decode(wire).unwrap();
        let actions = target.session.handle_frame(decoded).unwrap();
        target.perform(actions).await;
        true
    }

    impl<R: RefStore> Peer<'_, R> {
        async fn perform(&mut self, actions: Vec<SyncAction>) {
            let mut pending = VecDeque::from(actions);
            let chunks = self.scope.reader().chunks();
            while let Some(action) = pending.pop_front() {
                match action {
                    SyncAction::Prepare {
                        transfer, commit, ..
                    } => {
                        assert_eq!(self.snapshot.commit_cap(), Some(commit));
                        let ids: Vec<_> = self
                            .scope
                            .reader()
                            .reachable_ids(&self.snapshot, usize::MAX)
                            .await
                            .unwrap()
                            .into_iter()
                            .collect();
                        self.pins.extend(chunks.pin_batch(&ids).await.unwrap());
                        self.session
                            .start_transfer(transfer, TransferPlan::Merkle { commit: None })
                            .unwrap();
                    }
                    SyncAction::Read { transfer, ids } => {
                        self.pins.extend(chunks.pin_batch(&ids).await.unwrap());
                        let wires = chunks.get_batch(&ids).await.unwrap();
                        pending.extend(
                            self.session
                                .provide_local(transfer, ids.into_iter().zip(wires).collect())
                                .unwrap(),
                        );
                    }
                    SyncAction::Serve { transfer, ids } => {
                        let wires = chunks.get_batch(&ids).await.unwrap();
                        let data = ids
                            .into_iter()
                            .zip(wires)
                            .map(|(id, wire)| WireChunk {
                                id,
                                wire: wire.expect("wire chunk from reachable snapshot"),
                            })
                            .collect();
                        self.session.provide_chunks(transfer, data).unwrap();
                    }
                    SyncAction::Store {
                        transfer,
                        chunks: data,
                    } => {
                        let ids = data.iter().map(|chunk| chunk.id).collect::<Vec<_>>();
                        self.pins.extend(chunks.pin_batch(&ids).await.unwrap());
                        let batch = data
                            .into_iter()
                            .map(|chunk| (chunk.id, chunk.wire))
                            .collect::<Vec<_>>();
                        chunks
                            .put_batch(&batch, Durability::FullSync)
                            .await
                            .unwrap();
                        pending.extend(self.session.confirm_stored(transfer, &ids).unwrap());
                    }
                    SyncAction::Apply {
                        transfer,
                        expected,
                        head,
                    } => {
                        assert_eq!(
                            self.scope.reader().snapshot().await.unwrap().ref_hash(),
                            expected
                        );
                        if head.is_detached() {
                            let current = self.scope.reader().snapshot().await.unwrap();
                            let lease = current.head().unwrap().lease.unwrap();
                            let receipt = drain_detached_inbox(
                                self.scope,
                                *head,
                                lease.epoch,
                                self.clock.now_ms(),
                            )
                            .await
                            .unwrap();
                            self.queued_inbox += receipt.queued;
                            let canonical = self
                                .scope
                                .reader()
                                .snapshot()
                                .await
                                .unwrap()
                                .head()
                                .unwrap()
                                .clone();
                            pending
                                .extend(self.session.confirm_merge(transfer, canonical).unwrap());
                        } else {
                            let adopted = self
                                .scope
                                .adopt_head(*head, Durability::FullSync)
                                .await
                                .unwrap()
                                .unwrap();
                            assert_eq!(adopted.hash, transfer.head);
                            pending.extend(
                                self.session
                                    .confirm_apply(transfer, ApplyOutcome::Published)
                                    .unwrap(),
                            );
                        }
                    }
                    SyncAction::ServeSnapshot { .. } | SyncAction::Rebuild { .. } => {
                        panic!("snapshot action in a Merkle transfer");
                    }
                }
            }
        }
    }

    struct ScriptedRunner {
        scope: ScopeId,
        provider: MockLlmProvider,
        output: ToolEffectOutput,
        trace: Rc<RefCell<Vec<String>>>,
        live: LiveEventBus,
    }

    impl ScriptedRunner {
        fn new(
            reply: LlmResponse,
            output: ToolEffectOutput,
            trace: &Rc<RefCell<Vec<String>>>,
        ) -> Self {
            Self {
                scope: SCOPE,
                provider: MockLlmProvider::new([Ok(reply)]),
                output,
                trace: trace.clone(),
                live: LiveEventBus::new(NonZeroUsize::MIN),
            }
        }
    }

    impl EffectRunner for &ScriptedRunner {
        async fn run(
            &self,
            scope: ScopeId,
            _id: EffectId,
            kind: Bytes,
            payload: Bytes,
        ) -> Result<Bytes, Bytes> {
            assert_eq!(scope, self.scope);
            self.trace
                .borrow_mut()
                .push(String::from_utf8(kind.to_vec()).unwrap());
            match kind.as_ref() {
                LLM_EFFECT_KIND => {
                    let turn: LlmTurnInput = decode(&payload).unwrap();
                    let reply = self
                        .provider
                        .complete_turn(
                            LlmRequest {
                                model: turn.model,
                                reasoning: None,
                                system: String::new(),
                                messages: Vec::new(),
                                tools: Vec::new(),
                                max_output_tokens: 128,
                            },
                            &self.live,
                        )
                        .await
                        .unwrap();
                    Ok(encode(&reply).unwrap())
                }
                b"tool.write" => pending().await,
                b"tool.publish" | b"tool.watch" | b"tool.thread.send" => {
                    let effect: ToolEffectInput = decode(&payload).unwrap();
                    assert_eq!(effect.selector, DeviceSelector::Local);
                    Ok(encode(&self.output).unwrap())
                }
                _ => panic!("unexpected effect kind"),
            }
        }
    }

    fn policy(effect: crate::permissions::Effect) -> AgentToolPolicy {
        AgentToolPolicy {
            selector: DeviceSelector::Local,
            effect: Rc::new(move |_| Ok(effect.clone())),
            access: crate::permissions::ToolAccess::All,
            exposure: crate::declarations::ToolExposure::Platform,
            invocation: crate::declarations::ToolInvocation::Both,
        }
    }

    fn machine(clock: SimClock) -> AgentMachine {
        AgentMachine::new(
            SCOPE,
            clock,
            BTreeMap::from([
                ("write".into(), policy(crate::permissions::Effect::Calls)),
                (
                    "publish".into(),
                    policy(crate::permissions::Effect::External),
                ),
            ]),
        )
        .with_approval_authorizer(is_human_device)
    }

    fn signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn is_human_device(device: DeviceId) -> bool {
        [MAC_SIGNER, IPHONE_SIGNER]
            .map(|seed| DeviceId(signing_key(seed).verifying_key().to_bytes()))
            .contains(&device)
    }

    fn signed_approval(
        request: &ApprovalRequest,
        decision: ApprovalDecision,
        signer: u8,
        epoch: u64,
        now: u64,
    ) -> InboxItem {
        let intent = ApprovalIntent::respond(request, decision, None).unwrap();
        InboxItem::ResolveApproval(
            SignedApprovalResolution::issue(
                intent,
                request,
                SCOPE,
                epoch,
                now,
                &signing_key(signer),
            )
            .unwrap(),
        )
    }

    fn user_message(device: DeviceId, text: &str) -> UserMessage {
        UserMessage {
            parts: vec![MessagePart::Content(crate::llm::InputContent::text(text))],
            active_view: None,
            sender_device: device,
        }
    }

    async fn read_record<T: DeserializeOwned>(replica: &Replica<impl RefStore>, key: &[u8]) -> T {
        let view = replica.reader().snapshot().await.unwrap();
        let value = replica.reader().get(&view, key).await.unwrap().unwrap();
        decode(value.as_ref()).unwrap()
    }

    async fn seed_settlement_state(cluster: &SimCluster, state: &serde_json::Value) {
        let scope = &cluster.mac_executor;
        let mut tx = scope.begin().await.unwrap();
        tx.put(STATE, encode(state).unwrap()).unwrap();
        scope
            .commit(tx, cluster.at(1001), Durability::FullSync)
            .await
            .unwrap();
    }

    fn legacy_settlement_watch(target: ScopeId, after_turn: Option<u64>) -> serde_json::Value {
        let mut state = serde_json::to_value(AgentState::default()).unwrap();
        let mut watch = serde_json::to_value(WatchRecord::automation(
            "legacy".into(),
            WatchTrigger::ThreadSettled { target, after_turn },
            "Peer reports".into(),
            "Collect the peer's output".into(),
        ))
        .unwrap();
        watch
            .as_object_mut()
            .unwrap()
            .remove("subscription_generation");
        state["active_watches"]["legacy"] = watch;
        state.as_object_mut().unwrap().remove("next_subscription");
        state
    }

    async fn event_cursor(scope: &Replica<Authority>) -> u64 {
        let base = scope.begin().await.unwrap();
        ReadScopeCx::new(scope, &base).event_cursor().await.unwrap()
    }

    async fn read_event(scope: &Replica<Authority>, seq: u64) -> ThreadEvent {
        let base = scope.begin().await.unwrap();
        let (actual, bytes) = ReadScopeCx::new(scope, &base)
            .read_events_since(seq - 1)
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(actual, seq);
        decode(&bytes).unwrap()
    }

    #[tokio::test]
    async fn queued_thread_dispatch_rechecks_live_target_mode_under_the_lease() {
        use crate::agent::{THREAD_SIGNAL_TOPIC, ThreadSignal};

        let cluster = SimCluster::new();
        cluster.initialize(Mode::Default).await;
        let scope = &cluster.mac_executor;
        let runner = ScriptedRunner::new(
            LlmResponse::default(),
            ToolEffectOutput::default(),
            &Rc::default(),
        );
        let mut engine = DurableEngine::new(
            scope,
            machine(cluster.clock.clone()),
            cluster.clock.clone(),
            &runner,
            LEASE_MS,
        );
        let epoch = engine.acquire().await.unwrap();
        let dispatch = |id, caller_mode| RoutedSignal {
            id: SignalId([id; 16]),
            target: SCOPE,
            topic: Bytes::from_static(THREAD_SIGNAL_TOPIC),
            payload: encode(&ThreadSignal {
                sender: ScopeId([29; 16]),
                caller_mode,
                text: "queued before a mode change".into(),
                handoff: None,
                artifacts: Vec::new(),
                action: Default::default(),
                kind: Default::default(),
                merge_source: None,
                settlement_request: None,
            })
            .unwrap(),
        };
        engine
            .accept_signal(dispatch(1, Mode::Default))
            .await
            .unwrap();

        let mut target: ThreadMeta = read_record(scope, META).await;
        target.mode = Mode::FullAccess;
        let base = scope.begin().await.unwrap();
        let mut cx = TurnCx::new(scope, &base);
        cx.put(META, encode(&target).unwrap()).unwrap();
        let turn = cx.into_commit();
        commit_turn(scope, base, epoch, cluster.clock.now_ms(), turn)
            .await
            .unwrap();

        assert_eq!(engine.step().await.unwrap(), Step::Signal);
        assert_eq!(event_cursor(scope).await, 0);
        assert_eq!(engine.step().await.unwrap(), Step::Idle);

        engine
            .accept_signal(dispatch(2, Mode::FullAccess))
            .await
            .unwrap();
        assert_eq!(engine.step().await.unwrap(), Step::Signal);
        let event = read_event(scope, 1).await;
        assert!(matches!(
            event,
            ThreadEvent::PeerExchange {
                direction: crate::agent::PeerExchangeDirection::Received,
                excerpt,
                ..
            } if excerpt == "queued before a mode change"
        ));
    }

    #[tokio::test]
    async fn settlement_rechecks_late_subscriptions_and_survives_target_lease_handoff() {
        use crate::agent::{
            ChildSettlement, SettlementInterest, THREAD_SIGNAL_TOPIC, ThreadSignal,
        };
        let caller_id = ScopeId([26; 16]);
        let caller = SimCluster::for_scope(caller_id);
        let target = SimCluster::new();
        caller.initialize(Mode::Default).await;
        target.initialize(Mode::Default).await;
        let trace = Rc::default();
        let response =
            || ScriptedRunner::new(LlmResponse::default(), ToolEffectOutput::default(), &trace);
        let caller_runner = ScriptedRunner {
            scope: caller_id,
            ..response()
        };
        let target_runner = response();
        let caller_scope = &caller.mac_executor;
        let target_scope = &target.mac_executor;
        let mut subscriber = DurableEngine::new(
            caller_scope,
            AgentMachine::new(caller_id, caller.clock.clone(), BTreeMap::new()),
            caller.clock.clone(),
            &caller_runner,
            LEASE_MS,
        );
        let mut worker = DurableEngine::new(
            target_scope,
            machine(target.clock.clone()),
            target.clock.clone(),
            &target_runner,
            LEASE_MS,
        );
        subscriber.acquire().await.unwrap();
        worker.acquire().await.unwrap();

        let watch = |id: &str, after_turn| {
            InboxItem::Watch(WatchControl::Update(WatchDirective::Register(
                WatchRecord::new(
                    id.into(),
                    WatchTrigger::ThreadSettled {
                        target: SCOPE,
                        after_turn,
                    },
                    "Resume on settlement".into(),
                ),
            )))
        };
        // The zero-timeout watch is committed while its subscription remains in flight.
        submit_inbox(caller_scope, caller.at(1001), &watch("late", None))
            .await
            .unwrap();
        drain_inbox(caller_scope, &mut subscriber, &caller.clock)
            .await
            .unwrap();
        assert_eq!(subscriber.step().await.unwrap(), Step::Signal);
        let signals = Outbox::default();
        assert_eq!(subscriber.flush_signals(&signals).await.unwrap(), 1);
        let delayed = signals.0.borrow_mut().pop().unwrap();

        let message = |id, settlement_request| RoutedSignal {
            id: SignalId([id; 16]),
            target: SCOPE,
            topic: Bytes::from_static(THREAD_SIGNAL_TOPIC),
            payload: encode(&ThreadSignal {
                sender: caller_id,
                caller_mode: Mode::Default,
                text: "work".into(),
                handoff: None,
                artifacts: Vec::new(),
                action: Default::default(),
                kind: Default::default(),
                merge_source: None,
                settlement_request,
            })
            .unwrap(),
        };
        worker.accept_signal(message(20, None)).await.unwrap();
        assert_eq!(worker.step().await.unwrap(), Step::Signal);
        assert_eq!(worker.step().await.unwrap(), Step::Effect);
        let first = read_record::<AgentState>(target_scope, STATE)
            .await
            .settled_turn()
            .unwrap();
        assert_eq!(worker.flush_signals(&signals).await.unwrap(), 0);
        worker.accept_signal(delayed).await.unwrap();
        assert_eq!(worker.step().await.unwrap(), Step::Signal);
        assert_eq!(worker.flush_signals(&signals).await.unwrap(), 1);
        let reply = signals.0.borrow_mut().pop().unwrap();
        let done: ChildSettlement = decode(&reply.payload).unwrap();
        assert_eq!(done.completed_turn, first);
        // Siphon's durable receipt and the local one-shot watch each suppress replay.
        subscriber.accept_signal(reply.clone()).await.unwrap();
        assert_eq!(subscriber.step().await.unwrap(), Step::Signal);
        subscriber.accept_signal(reply).await.unwrap();
        assert_eq!(subscriber.step().await.unwrap(), Step::Effect);
        assert_eq!(subscriber.step().await.unwrap(), Step::Idle);
        assert!(
            !read_record::<AgentState>(caller_scope, STATE)
                .await
                .active_watches
                .contains_key("late")
        );

        submit_inbox(caller_scope, caller.at(1002), &watch("next", Some(first)))
            .await
            .unwrap();
        drain_inbox(caller_scope, &mut subscriber, &caller.clock)
            .await
            .unwrap();
        assert_eq!(subscriber.step().await.unwrap(), Step::Signal);
        subscriber.flush_signals(&signals).await.unwrap();
        let next = signals.0.borrow_mut().pop().unwrap();
        worker.accept_signal(next).await.unwrap();
        assert_eq!(worker.step().await.unwrap(), Step::Signal);
        assert_eq!(worker.flush_signals(&signals).await.unwrap(), 0);
        drop(worker);

        target.at(1100);
        let next_runner = response();
        let mut resumed = DurableEngine::new(
            &target.vps_executor,
            machine(target.clock.clone()),
            target.clock.clone(),
            &next_runner,
            LEASE_MS,
        );
        resumed.acquire().await.unwrap();
        resumed.accept_signal(message(21, Some(51))).await.unwrap();
        assert_eq!(resumed.step().await.unwrap(), Step::Signal);
        assert_eq!(resumed.step().await.unwrap(), Step::Effect);
        assert_eq!(resumed.flush_signals(&signals).await.unwrap(), 2);
        let replies = signals
            .0
            .take()
            .into_iter()
            .map(|r| decode::<ChildSettlement>(&r.payload).unwrap())
            .collect::<Vec<_>>();
        assert!(replies.iter().all(|r| r.completed_turn > first));
        assert!(
            replies
                .iter()
                .any(|r| matches!(&r.interest, SettlementInterest::Watch {id, ..} if id == "next"))
        );
        assert!(
            replies
                .iter()
                .any(|r| r.interest == SettlementInterest::Dispatch(51))
        );
    }

    #[tokio::test]
    async fn settlement_cutover_rearms_an_anchored_watch_once_across_restart() {
        use crate::agent::{
            ChildSettlement, SettlementInterest, SettlementUpdate, THREAD_SETTLED_TOPIC,
        };

        let cluster = SimCluster::new();
        cluster.initialize(Mode::Default).await;
        let scope = &cluster.mac_executor;
        let target = ScopeId([26; 16]);
        let mut legacy = legacy_settlement_watch(target, Some(41));
        legacy["completed_turn"] = json!(7);
        legacy["child_dispatches"] = json!([]);
        legacy["parent_settlement_sent"] = json!(true);
        seed_settlement_state(&cluster, &legacy).await;
        let state: AgentState = read_record(scope, STATE).await;
        assert!(state.needs_settlement_rearm());
        assert_eq!(state.settled_turn(), None);

        let runner = ScriptedRunner::new(
            LlmResponse::default(),
            ToolEffectOutput::default(),
            &Rc::default(),
        );
        let new_engine = || {
            DurableEngine::new(
                scope,
                machine(cluster.clock.clone()),
                cluster.clock.clone(),
                &runner,
                LEASE_MS,
            )
        };
        let mut first = new_engine();
        first.acquire().await.unwrap();
        submit_inbox(
            scope,
            cluster.at(1002),
            &InboxItem::SubmitMessage(user_message(scope.writer(), "Queued before restart")),
        )
        .await
        .unwrap();
        drop(first);
        cluster.at(1100);
        let mut restarted = new_engine();
        restarted.acquire().await.unwrap();
        let signals = Outbox::default();
        assert_eq!(restarted.flush_signals(&signals).await.unwrap(), 1);
        let signal = signals.0.borrow_mut().pop().unwrap();
        assert_eq!(signal.target, target);
        let SettlementUpdate::Subscribe(subscription) = decode(&signal.payload).unwrap() else {
            panic!("expected a settlement subscription");
        };
        assert_eq!(subscription.subscriber, SCOPE);
        assert_eq!(subscription.after_turn, Some(41));
        assert_eq!(
            subscription.interest,
            SettlementInterest::Watch {
                id: "legacy".into(),
                generation: 1
            }
        );
        assert!(
            !read_record::<AgentState>(scope, STATE)
                .await
                .needs_settlement_rearm()
        );

        for (id, child, completed_turn) in [(1, SCOPE, 42), (2, target, 41), (3, target, 42)] {
            restarted
                .accept_signal(RoutedSignal {
                    id: SignalId([id; 16]),
                    target: SCOPE,
                    topic: Bytes::from_static(THREAD_SETTLED_TOPIC),
                    payload: encode(&ChildSettlement {
                        child,
                        interest: subscription.interest.clone(),
                        completed_turn,
                    })
                    .unwrap(),
                })
                .await
                .unwrap();
            assert_eq!(restarted.step().await.unwrap(), Step::Signal);
            assert_eq!(event_cursor(scope).await, u64::from(id == 3));
        }
        assert!(
            matches!(read_event(scope, 1).await, ThreadEvent::WatchTriggered { id, .. } if id == "legacy")
        );
        assert_eq!(
            drain_inbox(scope, &mut restarted, &cluster.clock)
                .await
                .unwrap(),
            1
        );
        assert_eq!(restarted.step().await.unwrap(), Step::Signal);
        let state: AgentState = read_record(scope, STATE).await;
        assert!(state.pending_messages().next().is_some());
    }

    #[tokio::test]
    async fn settlement_cutover_fences_ambiguous_state_without_mutating_it() {
        let target = ScopeId([26; 16]);
        let mut dispatches = serde_json::to_value(AgentState::default()).unwrap();
        dispatches["child_dispatches"] = json!([hex::encode(target.0)]);
        for (legacy, diagnostic) in [
            (
                dispatches,
                "pending legacy child dispatches lack request IDs",
            ),
            (
                legacy_settlement_watch(target, None),
                "settlement watch legacy lacks a saved target turn cursor",
            ),
            (
                legacy_settlement_watch(SCOPE, Some(41)),
                "a thread cannot watch its own settlement",
            ),
        ] {
            let cluster = SimCluster::new();
            cluster.initialize(Mode::Default).await;
            seed_settlement_state(&cluster, &legacy).await;
            let scope = &cluster.mac_executor;
            let before = scope.reader().snapshot().await.unwrap().ref_hash();
            let runner = ScriptedRunner::new(
                LlmResponse::default(),
                ToolEffectOutput::default(),
                &Rc::default(),
            );
            let mut engine = DurableEngine::new(
                scope,
                machine(cluster.clock.clone()),
                cluster.clock.clone(),
                &runner,
                LEASE_MS,
            );
            let error = engine.acquire().await.unwrap_err().to_string();
            assert!(error.contains(diagnostic), "{error}");
            assert_eq!(scope.reader().snapshot().await.unwrap().ref_hash(), before);
        }
    }

    #[tokio::test]
    async fn settlement_cutover_rejects_an_unchanged_legacy_reply_on_retry() {
        use crate::agent::THREAD_SETTLED_TOPIC;

        let cluster = SimCluster::new();
        cluster.initialize(Mode::Default).await;
        seed_settlement_state(
            &cluster,
            &legacy_settlement_watch(ScopeId([26; 16]), Some(41)),
        )
        .await;
        let scope = &cluster.mac_executor;
        let runner = ScriptedRunner::new(
            LlmResponse::default(),
            ToolEffectOutput::default(),
            &Rc::default(),
        );
        let mut engine = DurableEngine::new(
            scope,
            machine(cluster.clock.clone()),
            cluster.clock.clone(),
            &runner,
            LEASE_MS,
        );
        engine.acquire().await.unwrap();
        engine
            .accept_signal(RoutedSignal {
                id: SignalId([26; 16]),
                target: SCOPE,
                topic: Bytes::from_static(THREAD_SETTLED_TOPIC),
                payload: encode(&json!({"child": hex::encode([26; 16]), "completed_turn": 42}))
                    .unwrap(),
            })
            .await
            .unwrap();
        let before = scope.reader().snapshot().await.unwrap().ref_hash();
        for _ in 0..2 {
            let error = engine.step().await.unwrap_err().to_string();
            assert!(error.contains("Drain legacy replies"), "{error}");
            assert_eq!(scope.reader().snapshot().await.unwrap().ref_hash(), before);
        }
    }

    #[tokio::test]
    async fn multiple_dispatches_to_one_peer_each_keep_their_settlement() {
        use crate::agent::{
            ChildSettlement, SettlementInterest, THREAD_SETTLED_TOPIC, ThreadDispatch, ThreadSignal,
        };

        let cluster = SimCluster::new();
        cluster.initialize(Mode::FullAccess).await;
        let scope = &cluster.mac_executor;
        let target = ScopeId([26; 16]);
        let runner = ScriptedRunner {
            provider: MockLlmProvider::new([
                Ok(LlmResponse {
                    tool_calls: ["first", "second"]
                        .map(|id| ToolCall {
                            id: id.into(),
                            name: "thread.send".into(),
                            arguments: json!({}),
                        })
                        .to_vec(),
                    ..LlmResponse::default()
                }),
                Ok(LlmResponse::default()),
            ]),
            ..ScriptedRunner::new(
                LlmResponse::default(),
                ToolEffectOutput {
                    dispatch: Some(ThreadDispatch {
                        target,
                        text: "Report when done".into(),
                        handoff: None,
                        artifacts: Vec::new(),
                        action: Default::default(),
                        kind: Default::default(),
                        merge_source: None,
                        notify_on_settle: true,
                    }),
                    ..ToolEffectOutput::default()
                },
                &Rc::default(),
            )
        };
        let new_engine = || {
            DurableEngine::new(
                scope,
                AgentMachine::new(
                    SCOPE,
                    cluster.clock.clone(),
                    BTreeMap::from([("thread.send".into(), policy(Effect::External))]),
                ),
                cluster.clock.clone(),
                &runner,
                LEASE_MS,
            )
        };
        let mut caller = new_engine();
        caller.acquire().await.unwrap();
        submit_inbox(
            scope,
            cluster.at(1001),
            &InboxItem::SubmitMessage(user_message(scope.writer(), "Send both requests")),
        )
        .await
        .unwrap();
        drain_inbox(scope, &mut caller, &cluster.clock)
            .await
            .unwrap();
        assert_eq!(caller.step().await.unwrap(), Step::Signal);
        for _ in 0..4 {
            assert_eq!(caller.step().await.unwrap(), Step::Effect);
        }
        drop(caller);
        cluster.at(1100);
        let mut caller = new_engine();
        caller.acquire().await.unwrap();
        let signals = Outbox::default();
        assert_eq!(caller.flush_signals(&signals).await.unwrap(), 2);
        let mut requests: Vec<_> = signals
            .0
            .take()
            .into_iter()
            .map(|signal| {
                assert_eq!(signal.target, target);
                let request: ThreadSignal = decode(&signal.payload).unwrap();
                request.settlement_request.unwrap()
            })
            .collect();
        requests.sort_unstable();
        assert!(requests[0] < requests[1]);

        let before = event_cursor(scope).await;
        for (turn, request) in (1_u8..).zip(requests) {
            let completed_turn = u64::from(turn);
            caller
                .accept_signal(RoutedSignal {
                    id: SignalId([turn; 16]),
                    target: SCOPE,
                    topic: Bytes::from_static(THREAD_SETTLED_TOPIC),
                    payload: encode(&ChildSettlement {
                        child: target,
                        interest: SettlementInterest::Dispatch(request),
                        completed_turn,
                    })
                    .unwrap(),
                })
                .await
                .unwrap();
            assert_eq!(caller.step().await.unwrap(), Step::Signal);
            assert!(matches!(
                read_event(scope, before + completed_turn).await,
                ThreadEvent::ChildSettled { child_id, completed_turn: cursor }
                    if child_id == hex::encode(target.0) && cursor == completed_turn
            ));
        }
    }

    #[tokio::test]
    async fn three_devices_converge_after_crash_without_replaying_the_tool() {
        let cluster = SimCluster::new();
        let mac_scope = &cluster.mac_executor;
        let vps_scope = &cluster.vps_executor;
        cluster.initialize(Mode::Default).await;
        cluster.pull(mac_scope, &cluster.iphone).await;

        let trace = Rc::new(RefCell::new(Vec::new()));
        let mac_runner = ScriptedRunner::new(
            LlmResponse {
                tool_calls: ["write", "publish"]
                    .map(|tool| ToolCall {
                        id: format!("{tool}-1"),
                        name: tool.into(),
                        arguments: if tool == "write" {
                            json!({"idempotency_key":"crash-once"})
                        } else {
                            json!({})
                        },
                    })
                    .into(),
                ..LlmResponse::default()
            },
            ToolEffectOutput::default(),
            &trace,
        );
        let mut mac = DurableEngine::new(
            mac_scope,
            machine(cluster.clock.clone()),
            cluster.clock.clone(),
            &mac_runner,
            LEASE_MS,
        );
        let mut contender = DurableEngine::new(
            vps_scope,
            machine(cluster.clock.clone()),
            cluster.clock.clone(),
            &mac_runner,
            LEASE_MS,
        );
        cluster.at(1_001);
        assert_eq!(mac.acquire().await.unwrap(), 1);
        assert!(matches!(
            contender.acquire().await,
            Err(DurableError::LeaseUnavailable(Some(info)))
                if info.current_epoch == 1
                    && info.lease.is_some_and(|lease| lease.owner == mac_scope.writer())
        ));

        submit_inbox(
            mac_scope,
            cluster.at(1_002),
            &InboxItem::SubmitMessage(user_message(mac_scope.writer(), "Prepare a report")),
        )
        .await
        .unwrap();
        assert_eq!(
            drain_inbox(mac_scope, &mut mac, &cluster.clock)
                .await
                .unwrap(),
            1
        );
        assert_eq!(mac.step().await.unwrap(), Step::Signal);
        assert_eq!(mac.step().await.unwrap(), Step::Effect);
        let state: AgentState = read_record(mac_scope, STATE).await;
        let approval = state.pending_approval.expect("publish requires approval");

        let ticket = mac.start_next_effect().await.unwrap().unwrap();
        assert_eq!(ticket.kind().as_ref(), b"tool.write");
        {
            let runner = &mac_runner;
            let mut running = pin!(runner.run(
                SCOPE,
                ticket.id(),
                ticket.kind().clone(),
                ticket.payload().clone(),
            ));
            assert!(matches!(
                futures_util::poll!(running.as_mut()),
                Poll::Pending
            ));
        }

        // Cache the Mac's already-active lease before disconnecting the phone.
        cluster.pull(mac_scope, &cluster.iphone).await;
        let cached = cluster.iphone.reader().snapshot().await.unwrap();
        assert_eq!(
            cached.head().unwrap().lease.unwrap().owner,
            mac_scope.writer()
        );
        let canonical = cached.ref_hash();
        for key in [STATE, b"e/forbidden"] {
            let mut tx = cluster.iphone.begin_non_fenced().await.unwrap();
            tx.put(key, b"forbidden" as &[u8]).unwrap();
            assert!(
                cluster
                    .iphone
                    .commit_non_fenced(
                        tx,
                        cluster.at(1_003),
                        &thread_policies(),
                        Durability::FullSync
                    )
                    .await
                    .is_err()
            );
        }
        submit_inbox(
            &cluster.iphone,
            cluster.at(1_003),
            &InboxItem::Steer(user_message(
                cluster.iphone.writer(),
                "Include the recovered result",
            )),
        )
        .await
        .unwrap();
        submit_inbox(
            &cluster.iphone,
            cluster.at(1_004),
            &signed_approval(
                &approval,
                ApprovalDecision::Approve,
                IPHONE_SIGNER,
                cached.head().unwrap().epoch,
                cluster.clock.now_ms(),
            ),
        )
        .await
        .unwrap();

        assert_eq!(
            cluster.iphone.reader().snapshot().await.unwrap().ref_hash(),
            canonical
        );
        let branch = cluster
            .iphone
            .reader()
            .snapshot_non_fenced(cluster.iphone.writer())
            .await
            .unwrap();
        assert!(branch.head().unwrap().is_detached());
        assert_eq!(branch.head().unwrap().epoch, 1);
        cluster.pull(mac_scope, &cluster.vps).await;

        cluster.at(1_060);
        let old = vps_scope.reader().snapshot().await.unwrap();
        let blob = BlobStore::new(vps_scope.reader().chunks(), old.crypto())
            .write(ARTIFACT_DATA, Durability::FullSync)
            .await
            .unwrap();
        let publish = ToolEffectOutput {
            result: json!({"published": true}),
            views: vec![ViewMutation::Put(DurableView {
                id: "report".into(),
                title: "Recovery report".into(),
                revision: 0,
                open: true,
                content: ViewPayload::Surface(SurfaceContent::Detail {
                    summary: None,
                    markdown: "Recovered without replay".into(),
                    metadata: Vec::new(),
                }),
            })],
            artifacts: vec![ArtifactMutation::Put(ArtifactManifest {
                id: "report-data".into(),
                title: "Downloaded report".into(),
                revision: 1,
                files: BTreeMap::from([(
                    "report.txt".into(),
                    ArtifactEntry {
                        media_type: "text/plain".into(),
                        size: ARTIFACT_DATA.len() as u64,
                        blob: blob.cap().clone(),
                    },
                )]),
            })],
            ..ToolEffectOutput::default()
        };
        let vps_runner = ScriptedRunner::new(
            LlmResponse {
                text: "Report complete".into(),
                ..LlmResponse::default()
            },
            publish,
            &trace,
        );
        let mut vps = DurableEngine::new(
            vps_scope,
            machine(cluster.clock.clone()),
            cluster.clock.clone(),
            &vps_runner,
            LEASE_MS,
        );
        assert_eq!(vps.acquire().await.unwrap(), 2);

        let before = vps_scope.reader().snapshot().await.unwrap().ref_hash();
        assert!(matches!(
            mac.finish_effect(ticket, Ok(Bytes::new())).await,
            Err(DurableError::EpochFenced(Some(info))) if info.current_epoch == 2
        ));
        assert_eq!(
            vps_scope.reader().snapshot().await.unwrap().ref_hash(),
            before
        );

        // Transfer the proposal ciphertext and admit its signals under the new lease.
        assert_eq!(cluster.pull(&cluster.iphone, vps_scope).await, 2);
        let merged = vps_scope.reader().snapshot().await.unwrap();
        assert_eq!(merged.head().unwrap().lease.unwrap().epoch, 2);
        assert_eq!(
            merged.head().unwrap().lease.unwrap().owner,
            vps_scope.writer()
        );
        cluster.at(1_062);

        assert_eq!(
            drain_inbox(vps_scope, &mut vps, &cluster.clock)
                .await
                .unwrap(),
            0
        );
        assert_eq!(vps.step().await.unwrap(), Step::Signal);
        assert_eq!(vps.step().await.unwrap(), Step::Signal);
        assert_eq!(
            read_record::<AgentState>(vps_scope, STATE)
                .await
                .pending_approval
                .unwrap()
                .id,
            approval.id
        );
        cluster.pull(vps_scope, &cluster.iphone).await;
        let current = cluster.iphone.reader().snapshot().await.unwrap();
        submit_inbox(
            &cluster.iphone,
            cluster.at(1_063),
            &signed_approval(
                &approval,
                ApprovalDecision::Approve,
                IPHONE_SIGNER,
                current.head().unwrap().epoch,
                cluster.clock.now_ms(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(cluster.pull(&cluster.iphone, vps_scope).await, 1);
        for expected in [Step::Signal, Step::Effect, Step::Effect, Step::Idle] {
            assert_eq!(vps.step().await.unwrap(), expected);
        }
        assert_eq!(
            *trace.borrow(),
            ["llm.turn", "tool.write", "tool.publish", "llm.turn"]
        );
        let authoritative = vps_scope.reader().snapshot().await.unwrap();
        let timeline = read_timeline((vps_scope).reader(), &authoritative)
            .await
            .unwrap();
        assert_eq!(
            timeline.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            (1..=timeline.len() as u64).collect::<Vec<_>>()
        );
        assert_eq!(
            timeline
                .iter()
                .filter(|(_, event)| matches!(
                    event,
                    ThreadEvent::InterruptNotice {
                        started_epoch: 1,
                        ..
                    }
                ))
                .count(),
            1
        );
        assert!(timeline.iter().any(|(_, event)| matches!(
            event, ThreadEvent::ToolResult { call_id, is_error: true, interrupted: true, output, .. }
                if call_id == "write-1" && output["status"] == "unknown" && output["effect_id"].is_string()
        )));
        assert!(timeline.iter().any(|(_, event)| matches!(
            event,
            ThreadEvent::ApprovalResolved(ApprovalResolution {
                outcome: ApprovalOutcome::ToolCalls { decisions, .. },
                ..
            }) if decisions.values().all(|decision| *decision == ApprovalDecision::Approve)
        )));
        assert_eq!(timeline.iter().filter(|(_, event)| matches!(
            event, ThreadEvent::UserMessage { sender_device, .. } if *sender_device == cluster.iphone.writer()
        )).count(), 1);
        assert!(matches!(timeline.last().unwrap().1,
            ThreadEvent::AssistantTurn(ref reply) if reply.text == "Report complete"));
        assert!(
            vps_scope
                .reader()
                .range(&authoritative, KeyRange::prefix(INBOX))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            read_record::<AgentState>(vps_scope, STATE).await.phase,
            AgentPhase::Idle
        );
        drop(blob);

        for replica in [&cluster.mac, &cluster.iphone, &cluster.vps] {
            cluster.pull(vps_scope, replica).await;
            let snapshot = replica.reader().snapshot().await.unwrap();
            assert_eq!(snapshot.root(), authoritative.root());
            assert_eq!(snapshot.ref_hash(), authoritative.ref_hash());
        }
        let view: DurableView = read_record(&cluster.iphone, &view_key("report")).await;
        assert_eq!(view.kind(), ViewKind::Surface);
        assert!(timeline.iter().any(|(seq, event)| matches!(event,
            ThreadEvent::ViewUpdated { view_id, revision, .. }
                if view_id == "report" && seq == revision && *revision == view.revision
        )));
        let manifest: ArtifactManifest =
            read_record(&cluster.iphone, &artifact_key("report-data")).await;
        let cap = manifest.files["report.txt"].blob.clone();
        assert_eq!(
            cluster
                .iphone
                .reader()
                .chunks()
                .has_batch(&[cap.id()])
                .await
                .unwrap(),
            [false]
        );
        let cache = TieredStore::new(
            cluster.iphone.reader().chunks().clone(),
            cluster.relay.clone(),
        );
        let phone = cluster.iphone.reader().snapshot().await.unwrap();
        let downloaded = BlobStore::new(&cache, phone.crypto())
            .read_range(&cap, 0, ARTIFACT_DATA.len())
            .await
            .unwrap();
        assert_eq!(downloaded.as_ref(), ARTIFACT_DATA);
        assert_eq!(
            cluster
                .iphone
                .reader()
                .chunks()
                .has_batch(&[cap.id()])
                .await
                .unwrap(),
            [true]
        );
    }

    #[tokio::test]
    async fn timer_wakes_a_dormant_thread_under_the_next_lease() {
        let cluster = SimCluster::new();
        cluster.initialize(Mode::Default).await;
        let trace = Rc::new(RefCell::new(Vec::new()));
        let mac_runner = ScriptedRunner::new(
            LlmResponse {
                tool_calls: vec![ToolCall {
                    id: "timer-1".into(),
                    name: "watch".into(),
                    arguments: json!({}),
                }],
                ..LlmResponse::default()
            },
            ToolEffectOutput {
                watches: vec![WatchDirective::Register(WatchRecord::new(
                    "timer".into(),
                    WatchTrigger::Timer { at: 1_090 },
                    "Check again".into(),
                ))],
                wait: Some(ToolWait::Dormant),
                ..ToolEffectOutput::default()
            },
            &trace,
        );
        let machine = AgentMachine::new(
            SCOPE,
            cluster.clock.clone(),
            BTreeMap::from([("watch".into(), policy(crate::permissions::Effect::Calls))]),
        );
        let mac_scope = &cluster.mac_executor;
        let mut mac = DurableEngine::new(
            mac_scope,
            machine,
            cluster.clock.clone(),
            &mac_runner,
            LEASE_MS,
        );
        cluster.at(1_001);
        assert_eq!(mac.acquire().await.unwrap(), 1);
        submit_inbox(
            mac_scope,
            cluster.at(1_002),
            &InboxItem::SubmitMessage(user_message(mac_scope.writer(), "Check again later")),
        )
        .await
        .unwrap();
        assert_eq!(
            drain_inbox(mac_scope, &mut mac, &cluster.clock)
                .await
                .unwrap(),
            1
        );
        for expected in [Step::Signal, Step::Effect, Step::Effect, Step::Idle] {
            assert_eq!(mac.step().await.unwrap(), expected);
        }
        assert_eq!(
            read_record::<AgentState>(mac_scope, STATE).await.phase,
            AgentPhase::Dormant
        );

        let vps_scope = &cluster.vps_executor;
        let vps_runner = ScriptedRunner::new(
            LlmResponse {
                text: "Timer elapsed".into(),
                ..LlmResponse::default()
            },
            ToolEffectOutput::default(),
            &trace,
        );
        let mut vps = DurableEngine::new(
            vps_scope,
            AgentMachine::new(SCOPE, cluster.clock.clone(), BTreeMap::new()),
            cluster.clock.clone(),
            &vps_runner,
            LEASE_MS,
        );
        cluster.at(1_060);
        assert_eq!(vps.acquire().await.unwrap(), 2);
        assert_eq!(vps.step().await.unwrap(), Step::Idle);
        cluster.at(1_090);
        for expected in [Step::Alarm, Step::Effect, Step::Idle] {
            assert_eq!(vps.step().await.unwrap(), expected);
        }
        let state: AgentState = read_record(vps_scope, STATE).await;
        assert_eq!(state.phase, AgentPhase::Idle);
        assert!(state.active_watches.is_empty());
        let snapshot = vps_scope.reader().snapshot().await.unwrap();
        let timeline = read_timeline((vps_scope).reader(), &snapshot)
            .await
            .unwrap();
        assert_eq!(
            timeline
                .iter()
                .filter(|(_, event)| matches!(
                    event, ThreadEvent::WatchTriggered { id, .. } if id == "timer"
                ))
                .count(),
            1
        );
        assert_eq!(*trace.borrow(), ["llm.turn", "tool.watch", "llm.turn"]);
    }

    #[tokio::test]
    async fn paused_interval_survives_takeover_and_rearms_after_resuming() {
        let cluster = SimCluster::new();
        cluster.initialize(Mode::Default).await;
        let mac_scope = &cluster.mac_executor;
        let mut mac = DurableEngine::new(
            mac_scope,
            AgentMachine::new(SCOPE, cluster.clock.clone(), BTreeMap::new()),
            cluster.clock.clone(),
            ManualRunner,
            LEASE_MS,
        );
        cluster.at(1_001);
        assert_eq!(mac.acquire().await.unwrap(), 1);
        for (at, control) in [
            (
                1_002,
                WatchControl::Update(WatchDirective::Register(WatchRecord::automation(
                    "interval".into(),
                    WatchTrigger::Interval {
                        at: 1_090,
                        every_ms: NonZeroU64::new(25).unwrap(),
                    },
                    "Status".into(),
                    "Check status".into(),
                ))),
            ),
            (1_003, WatchControl::Pause("interval".into())),
        ] {
            submit_inbox(mac_scope, cluster.at(at), &InboxItem::Watch(control))
                .await
                .unwrap();
            drain_inbox(mac_scope, &mut mac, &cluster.clock)
                .await
                .unwrap();
            assert_eq!(mac.step().await.unwrap(), Step::Signal);
        }
        drop(mac);

        let vps_scope = &cluster.vps_executor;
        let trace = Rc::new(RefCell::new(Vec::new()));
        let runner = ScriptedRunner::new(
            LlmResponse {
                text: "Checked the status".into(),
                ..LlmResponse::default()
            },
            ToolEffectOutput::default(),
            &trace,
        );
        let mut vps = DurableEngine::new(
            vps_scope,
            AgentMachine::new(SCOPE, cluster.clock.clone(), BTreeMap::new()),
            cluster.clock.clone(),
            &runner,
            LEASE_MS,
        );
        cluster.at(1_100);
        assert_eq!(vps.acquire().await.unwrap(), 2);
        assert_eq!(vps.step().await.unwrap(), Step::Idle);
        let state: AgentState = read_record(vps_scope, STATE).await;
        assert_eq!(
            state.active_watches["interval"].state,
            AutomationState::Paused
        );

        submit_inbox(
            vps_scope,
            cluster.at(1_105),
            &InboxItem::Watch(WatchControl::Resume("interval".into())),
        )
        .await
        .unwrap();
        drain_inbox(vps_scope, &mut vps, &cluster.clock)
            .await
            .unwrap();
        assert_eq!(vps.step().await.unwrap(), Step::Signal);
        assert_eq!(vps.step().await.unwrap(), Step::Idle);
        cluster.at(1_115);
        assert_eq!(vps.step().await.unwrap(), Step::Alarm);
        assert!(matches!(
            latest_automation_run(vps_scope, "interval").await.status,
            AutomationRunStatus::Running { .. }
        ));
        for expected in [Step::Effect, Step::Idle] {
            assert_eq!(vps.step().await.unwrap(), expected);
        }

        let state: AgentState = read_record(vps_scope, STATE).await;
        let watch = &state.active_watches["interval"];
        assert_eq!(watch.state, AutomationState::Scheduled);
        assert_eq!(watch.trigger.deadline(), Some(1_140));
        assert_eq!(
            watch.automation.as_ref().unwrap().last_run,
            Some(AutomationRun {
                triggered_at: 1_115,
                status: AutomationRunStatus::Finished(AutomationRunOutcome::Succeeded),
            })
        );
        assert_eq!(*trace.borrow(), ["llm.turn"]);
    }

    #[tokio::test]
    async fn provider_dispatch_is_unknown_after_lease_takeover_and_is_never_replayed() {
        use crate::{
            driver::{
                DriverBinding, ExternalBindingState, HarnessDriverKind, HarnessInstanceRef,
                ProviderHandleChain,
            },
            harness::{EFFECT_KIND, HarnessDelivery, HarnessDispatch, HarnessReceipt, receipt_key},
            schema::PROVIDER_HANDLE_CHAIN,
            verify::StateVerifier,
        };

        let cluster = SimCluster::new();
        cluster.initialize(Mode::Default).await;
        let source = &cluster.mac_executor;
        let mut metadata: ThreadMeta = read_record(source, META).await;
        metadata.driver_binding = DriverBinding::External {
            instance: HarnessInstanceRef {
                driver: HarnessDriverKind::Codex,
                host: source.writer(),
                instance_id: "isolated".into(),
            },
            state: ExternalBindingState::Ready,
        };
        let mut tx = source.begin().await.unwrap();
        tx.put(META, encode(&metadata).unwrap()).unwrap();
        let initial_chain = ProviderHandleChain::new(SCOPE);
        tx.put(PROVIDER_HANDLE_CHAIN, encode(&initial_chain).unwrap())
            .unwrap();
        source
            .commit(tx, cluster.at(1_001), Durability::FullSync)
            .await
            .unwrap();
        let mut first = DurableEngine::new(
            source,
            script_machine(cluster.clock.clone()),
            cluster.clock.clone(),
            ManualRunner,
            LEASE_MS,
        );
        assert_eq!(first.acquire().await.unwrap(), 1);
        send_input(
            &cluster,
            &mut first,
            InboxItem::SubmitMessage(user_message(source.writer(), "dispatch once")),
        )
        .await;
        let ticket = first.start_next_effect().await.unwrap().unwrap();
        assert_eq!(ticket.kind().as_ref(), EFFECT_KIND);
        let dispatch: HarnessDispatch = decode(ticket.payload()).unwrap();
        let receipt: HarnessReceipt = read_record(source, &receipt_key(ticket.id())).await;
        assert_eq!(dispatch.epoch, 1);
        assert_eq!(receipt.delivery, HarnessDelivery::Intended);

        cluster.at(1_060);
        let destination = &cluster.vps_executor;
        let mut second = DurableEngine::new(
            destination,
            script_machine(cluster.clock.clone()),
            cluster.clock.clone(),
            ManualRunner,
            LEASE_MS,
        );
        assert_eq!(second.acquire().await.unwrap(), 2);
        assert!(second.start_next_effect().await.unwrap().is_none());
        let recovered: HarnessReceipt = read_record(destination, &receipt_key(ticket.id())).await;
        assert_eq!(recovered.delivery, HarnessDelivery::Unknown);
        assert!(matches!(
            first.finish_effect(ticket, Ok(Bytes::new())).await,
            Err(DurableError::EpochFenced(_))
        ));
        let chain: ProviderHandleChain = read_record(destination, PROVIDER_HANDLE_CHAIN).await;
        StateVerifier::provider_chain(&initial_chain, &chain).unwrap();
    }

    struct ManualRunner;

    impl EffectRunner for ManualRunner {
        async fn run(
            &self,
            _: ScopeId,
            _: EffectId,
            kind: Bytes,
            _: Bytes,
        ) -> Result<Bytes, Bytes> {
            panic!("unexpected automatic effect: {kind:?}");
        }
    }

    type ManualEngine<'a> =
        DurableEngine<'a, Replica<Authority>, AgentMachine, SimClock, ManualRunner>;

    async fn latest_automation_run(scope: &Replica<Authority>, id: &str) -> AutomationRun {
        let state: AgentState = read_record(scope, STATE).await;
        state.active_watches[id]
            .automation
            .as_ref()
            .unwrap()
            .last_run
            .unwrap()
    }

    #[tokio::test]
    async fn turns_keep_the_latest_native_checkpoints_at_capacity() {
        let cluster = SimCluster::new();
        cluster.initialize(Mode::Default).await;
        let scope = &cluster.mac_executor;
        let mut engine = DurableEngine::new(
            scope,
            AgentMachine::new(SCOPE, cluster.clock.clone(), BTreeMap::new()),
            cluster.clock.clone(),
            ManualRunner,
            LEASE_MS,
        );
        cluster.at(1_001);
        engine.acquire().await.unwrap();
        let mut turns = Vec::new();
        for _ in 0..DurableLimits::DEFAULT.max_checkpoints + 2 {
            send_input(
                &cluster,
                &mut engine,
                InboxItem::SubmitMessage(user_message(scope.writer(), "make a checkpoint")),
            )
            .await;
            let effect = engine.start_next_effect().await.unwrap().unwrap();
            turns.push(decode::<LlmTurnInput>(effect.payload()).unwrap().turn_id);
            engine
                .finish_effect(effect, Ok(encode(&LlmResponse::default()).unwrap()))
                .await
                .unwrap();
        }
        let snapshot = scope.reader().snapshot().await.unwrap();
        let mut retained: Vec<_> = ReadScopeCx::at(scope, &snapshot)
            .checkpoints()
            .map(|name| retained_turn_id(name).unwrap())
            .collect();
        retained.sort_unstable();
        assert_eq!(retained, turns[2..]);
        assert!(matches!(
            revert_thread_checkpoint(scope, turns[0], 1, &cluster.clock).await,
            Err(AgentError::UnknownCheckpoint(id)) if id == turns[0]
        ));
    }

    #[tokio::test]
    async fn checkpoint_restore_preserves_current_inputs_alarms_and_event_cursors() {
        let cluster = SimCluster::new();
        cluster.initialize(Mode::Default).await;
        let scope = &cluster.mac_executor;
        let mut engine = DurableEngine::new(
            scope,
            AgentMachine::new(SCOPE, cluster.clock.clone(), BTreeMap::new()),
            cluster.clock.clone(),
            ManualRunner,
            LEASE_MS,
        );
        cluster.at(1_001);
        let epoch = engine.acquire().await.unwrap();
        let memory = working_memory_key("selection");
        let view = DurableView {
            id: "status".into(),
            title: "Saved status".into(),
            revision: 0,
            open: true,
            content: ViewPayload::Surface(SurfaceContent::Detail {
                summary: None,
                markdown: "This is the retained view".into(),
                metadata: Vec::new(),
            }),
        };
        let base = scope.begin().await.unwrap();
        let mut cx = TurnCx::new(scope, &base);
        cx.put(memory.clone(), encode(&"old").unwrap()).unwrap();
        cx.put(view_key(&view.id), encode(&view).unwrap()).unwrap();
        let turn = cx.into_commit();
        commit_turn(scope, base, epoch, cluster.clock.now_ms(), turn)
            .await
            .unwrap();
        let item = |text| InboxItem::SubmitMessage(user_message(scope.writer(), text));
        let consumed = submit_inbox(scope, cluster.at(1_002), &item("completed input"))
            .await
            .unwrap();
        assert_eq!(
            drain_inbox(scope, &mut engine, &cluster.clock)
                .await
                .unwrap(),
            1
        );
        assert_eq!(engine.step().await.unwrap(), Step::Signal);
        let effect = engine.start_next_effect().await.unwrap().unwrap();
        let turn_id = decode::<LlmTurnInput>(effect.payload()).unwrap().turn_id;
        assert!(matches!(
            revert_thread_checkpoint(scope, turn_id, epoch, &cluster.clock).await,
            Err(AgentError::RevertRequiresIdle)
        ));
        engine
            .finish_effect(effect, Ok(encode(&LlmResponse::default()).unwrap()))
            .await
            .unwrap();
        send_input(
            &cluster,
            &mut engine,
            InboxItem::Watch(WatchControl::Update(WatchDirective::Register(
                WatchRecord::automation(
                    "future".into(),
                    WatchTrigger::Interval {
                        at: 1_035,
                        every_ms: NonZeroU64::new(25).unwrap(),
                    },
                    "Future".into(),
                    "Wake the agent".into(),
                ),
            ))),
        )
        .await;
        let mut meta: ThreadMeta = read_record(scope, META).await;
        meta.title = "Current title".into();
        let base = scope.begin().await.unwrap();
        let mut cx = TurnCx::new(scope, &base);
        cx.put(memory.clone(), encode(&"new").unwrap()).unwrap();
        cx.put(META, encode(&meta).unwrap()).unwrap();
        let mut changed_view = view.clone();
        changed_view.revision = cx.event_cursor().await.unwrap();
        changed_view.title = "Current status".into();
        cx.put(view_key(&view.id), encode(&changed_view).unwrap())
            .unwrap();
        let mut extra_view = view.clone();
        extra_view.id = "extra".into();
        cx.put(view_key(&extra_view.id), encode(&extra_view).unwrap())
            .unwrap();
        let turn = cx.into_commit();
        commit_turn(scope, base, epoch, cluster.clock.now_ms(), turn)
            .await
            .unwrap();
        let pending = submit_inbox(scope, cluster.at(1_003), &item("pending input"))
            .await
            .unwrap();
        let reader = scope.reader();
        let before = reader.snapshot().await.unwrap();
        let cursor = event_cursor(scope).await;
        let completed = read_record::<AgentState>(scope, STATE).await.completed_turn;
        assert!(matches!(
            revert_thread_checkpoint(scope, turn_id, epoch + 1, &cluster.clock).await,
            Err(AgentError::Durable(DurableError::EpochFenced(Some(info)))) if info.current_epoch == epoch
        ));
        let receipt = revert_thread_checkpoint(scope, turn_id, epoch, &cluster.clock)
            .await
            .unwrap();
        assert_eq!(receipt.epoch, epoch);
        assert_eq!(receipt.seq, before.head().unwrap().seq + 1);
        assert_eq!(receipt.event_cursor_range, Some(cursor + 1..=cursor + 2));
        let current = reader.snapshot().await.unwrap();
        assert!(reader.get(&current, &pending).await.unwrap().is_some());
        assert!(reader.get(&current, &consumed).await.unwrap().is_none());
        assert_eq!(read_record::<ThreadMeta>(scope, META).await, meta);
        assert_eq!(read_record::<String>(scope, &memory).await, "old");
        let restored: DurableView = read_record(scope, &view_key(&view.id)).await;
        assert_eq!(restored.title, view.title);
        assert!(restored.revision > changed_view.revision);
        assert!(
            reader
                .get(&current, &view_key(&extra_view.id))
                .await
                .unwrap()
                .is_none()
        );
        let state = read_record::<AgentState>(scope, STATE).await;
        assert_eq!(state.completed_turn, completed);
        assert!(state.active_watches.contains_key("future"));
        let events = read_timeline(reader, &current).await.unwrap();
        assert_eq!(events.len(), cursor as usize + 2);
        assert!(matches!(events[cursor as usize].1,
            ThreadEvent::CheckpointReverted { turn_id: id, through } if id == turn_id && through == turn_id - 1
        ));
        let window = Window::new(&events, 0);
        assert_eq!(
            window.entries().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            [cursor + 2]
        );

        assert_eq!(
            drain_inbox(scope, &mut engine, &cluster.clock)
                .await
                .unwrap(),
            1
        );
        assert_eq!(engine.step().await.unwrap(), Step::Signal);
        let pending_effect = engine.start_next_effect().await.unwrap().unwrap();
        let next = decode::<LlmTurnInput>(pending_effect.payload())
            .unwrap()
            .turn_id;
        assert!(next > cursor + 2);
        engine
            .finish_effect(pending_effect, Ok(encode(&LlmResponse::default()).unwrap()))
            .await
            .unwrap();
        assert!(engine.start_next_effect().await.unwrap().is_none());
        cluster.at(1_035);
        assert_eq!(engine.step().await.unwrap(), Step::Alarm);
        assert!(engine.start_next_effect().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn latest_automation_outcome_tracks_its_own_turn_across_repeats_and_takeover() {
        let cluster = SimCluster::new();
        cluster.initialize(Mode::Default).await;
        let scope = &cluster.mac_executor;
        let mut engine = DurableEngine::new(
            scope,
            AgentMachine::new(SCOPE, cluster.clock.clone(), BTreeMap::new()),
            cluster.clock.clone(),
            ManualRunner,
            LEASE_MS,
        );
        cluster.at(1_001);
        engine.acquire().await.unwrap();
        let register = WatchDirective::Register(WatchRecord::automation(
            "status".into(),
            WatchTrigger::webhook(json!({"event": "ready"})).unwrap(),
            "Status".into(),
            "Check the status".into(),
        ));
        send_input(
            &cluster,
            &mut engine,
            InboxItem::Watch(WatchControl::Update(register)),
        )
        .await;
        let trigger = || InboxItem::Watch(WatchControl::Trigger("status".into()));
        send_input(&cluster, &mut engine, trigger()).await;

        let first = engine.start_next_effect().await.unwrap().unwrap();
        let first_input: LlmTurnInput = decode(first.payload()).unwrap();
        assert_eq!(
            latest_automation_run(scope, "status").await.status,
            AutomationRunStatus::Running {
                turn_id: first_input.turn_id
            }
        );

        send_input(&cluster, &mut engine, trigger()).await;
        assert_eq!(
            latest_automation_run(scope, "status").await.status,
            AutomationRunStatus::Queued
        );
        engine
            .finish_effect(first, Ok(encode(&LlmResponse::default()).unwrap()))
            .await
            .unwrap();
        let boundary = scope.reader().snapshot().await.unwrap();
        let completed: AgentState = read_record(scope, STATE).await;
        assert_eq!(engine.step().await.unwrap(), Step::Signal);
        let second = engine.start_next_effect().await.unwrap().unwrap();
        let second_input: LlmTurnInput = decode(second.payload()).unwrap();
        assert_ne!(first_input.turn_id, second_input.turn_id);
        assert!(matches!(
            read_event(scope, second_input.turn_id).await,
            ThreadEvent::WatchTriggered { id, .. } if id == "status"
        ));
        let current = scope.reader().snapshot().await.unwrap();
        let pin = turn_checkpoint(second_input.turn_id).unwrap();
        let (source, retained) = scope
            .reader()
            .retained_snapshot(&current, pin.name())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Some(source), boundary.ref_hash());
        let base = scope.reader().get(&retained, STATE).await.unwrap().unwrap();
        let base: AgentState = decode(base.as_ref()).unwrap();
        assert_eq!(base.phase, AgentPhase::Idle);
        assert_eq!(base.active_turn_id, None);
        assert_eq!(base.completed_turn, completed.completed_turn);
        assert_eq!(
            latest_automation_run(scope, "status").await.status,
            AutomationRunStatus::Running {
                turn_id: second_input.turn_id
            }
        );

        engine
            .finish_effect(second, Err(Bytes::from_static(b"model failed")))
            .await
            .unwrap();
        assert_eq!(
            latest_automation_run(scope, "status").await.status,
            AutomationRunStatus::Finished(AutomationRunOutcome::Failed)
        );
        send_input(&cluster, &mut engine, trigger()).await;
        send_input(&cluster, &mut engine, trigger()).await;
        send_input(&cluster, &mut engine, InboxItem::Cancel).await;
        assert_eq!(
            latest_automation_run(scope, "status").await.status,
            AutomationRunStatus::Finished(AutomationRunOutcome::Stopped)
        );

        send_input(&cluster, &mut engine, trigger()).await;
        engine.start_next_effect().await.unwrap().unwrap();
        drop(engine);
        let vps_scope = &cluster.vps_executor;
        let mut vps = DurableEngine::new(
            vps_scope,
            AgentMachine::new(SCOPE, cluster.clock.clone(), BTreeMap::new()),
            cluster.clock.clone(),
            ManualRunner,
            LEASE_MS,
        );
        cluster.at(1_060);
        assert_eq!(vps.acquire().await.unwrap(), 2);
        assert_eq!(
            latest_automation_run(vps_scope, "status").await.status,
            AutomationRunStatus::Finished(AutomationRunOutcome::Interrupted)
        );
    }

    #[tokio::test]
    async fn offline_follow_up_controls_are_applied_before_the_next_model_opportunity() {
        use QueuedMessageAction::{Add, Cancel, Edit, Promote};

        let cluster = SimCluster::new();
        cluster.initialize(Mode::Default).await;
        let scope = &cluster.mac_executor;
        let mut engine = DurableEngine::new(
            scope,
            AgentMachine::new(SCOPE, cluster.clock.clone(), BTreeMap::new()),
            cluster.clock.clone(),
            ManualRunner,
            LEASE_MS,
        );
        cluster.at(1_001);
        engine.acquire().await.unwrap();
        send_input(
            &cluster,
            &mut engine,
            InboxItem::SubmitMessage(user_message(scope.writer(), "first")),
        )
        .await;
        let first = engine.start_next_effect().await.unwrap().unwrap();
        cluster.pull(scope, &cluster.iphone).await;

        let phone = &cluster.iphone;
        let entry = |id, text| QueuedMessage {
            id: QueuedMessageId([id; 16]),
            message: user_message(phone.writer(), text),
        };
        let mut promoted = entry(2, "promote me");
        let attachment = MessagePart::Content(InputContent::ResourceLink {
            file: FileRef {
                reference: "sha256:resource".into(),
                media_type: "text/plain".into(),
                filename: Some("attachment.txt".into()),
            },
            size: 20,
        });
        promoted.message.parts.push(attachment.clone());
        let promoted_id = promoted.id;
        let canceled = entry(3, "discard me");
        let canceled_id = canceled.id;
        let actions = [
            Add(entry(1, "wait first")),
            Add(promoted),
            Add(canceled),
            Add(entry(4, "wait second")),
            Edit {
                id: promoted_id,
                text: "edited before promotion".into(),
            },
            Promote(promoted_id),
            Promote(promoted_id),
            Edit {
                id: promoted_id,
                text: "stale edit".into(),
            },
            Cancel(canceled_id),
        ];
        let count = actions.len();
        for action in actions {
            submit_inbox(phone, cluster.at(1_003), &InboxItem::QueuedMessage(action))
                .await
                .unwrap();
        }
        assert!(
            phone
                .reader()
                .snapshot_non_fenced(phone.writer())
                .await
                .unwrap()
                .head()
                .unwrap()
                .is_detached()
        );
        assert_eq!(cluster.pull(phone, scope).await, count);
        for _ in 0..count {
            assert_eq!(engine.step().await.unwrap(), Step::Signal);
        }
        let state: AgentState = read_record(scope, STATE).await;
        assert_eq!(
            state
                .queued_messages()
                .iter()
                .map(|entry| entry.id.0[0])
                .collect::<Vec<_>>(),
            [1, 4]
        );

        let outcome = encode(&LlmResponse::default()).unwrap();
        let first_input: LlmTurnInput = decode(first.payload()).unwrap();
        engine
            .finish_effect(first, Ok(outcome.clone()))
            .await
            .unwrap();
        let steer = engine.start_next_effect().await.unwrap().unwrap();
        let steer_input: LlmTurnInput = decode(steer.payload()).unwrap();
        assert_eq!(first_input.turn_id, steer_input.turn_id);
        let event: ThreadEvent = read_event(scope, steer_input.through_seq).await;
        assert!(
            matches!(event, ThreadEvent::UserMessage { parts, sender_device, .. }
            if parts == [MessagePart::Content(InputContent::text("edited before promotion")), attachment]
                && sender_device == phone.writer())
        );
        engine
            .finish_effect(steer, Ok(outcome.clone()))
            .await
            .unwrap();
        let snapshot = scope.reader().snapshot().await.unwrap();
        let replies = read_timeline(scope.reader(), &snapshot)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|(_, event)| match event {
                ThreadEvent::AssistantTurn(reply) => Some(reply.turn_id),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(replies, [Some(first_input.turn_id); 2]);

        for expected in ["wait first", "wait second"] {
            assert_eq!(engine.step().await.unwrap(), Step::Signal);
            let queued = engine.start_next_effect().await.unwrap().unwrap();
            let input: LlmTurnInput = decode(queued.payload()).unwrap();
            assert_eq!(input.turn_id, input.through_seq);
            let event: ThreadEvent = read_event(scope, input.turn_id).await;
            assert!(matches!(event, ThreadEvent::UserMessage { parts, .. }
                if parts == [MessagePart::Content(InputContent::text(expected))]));
            engine
                .finish_effect(queued, Ok(outcome.clone()))
                .await
                .unwrap();
        }
        assert_eq!(engine.step().await.unwrap(), Step::Idle);
    }

    #[tokio::test]
    async fn stopping_a_turn_keeps_follow_ups_and_deleting_discards_them() {
        for (command, expected) in [
            (InboxItem::Cancel, Step::Signal),
            (InboxItem::DiscardThread, Step::Idle),
        ] {
            let cluster = SimCluster::new();
            let mut engine = begin_turn(&cluster, Mode::Default, &[("running", "read")]).await;
            let scope = &cluster.mac_executor;
            send_input(
                &cluster,
                &mut engine,
                InboxItem::QueuedMessage(QueuedMessageAction::Add(QueuedMessage {
                    id: QueuedMessageId([1; 16]),
                    message: user_message(scope.writer(), "follow up"),
                })),
            )
            .await;
            send_input(&cluster, &mut engine, command).await;
            assert_eq!(engine.step().await.unwrap(), expected);
            assert_eq!(
                engine.start_next_effect().await.unwrap().is_some(),
                expected == Step::Signal
            );
        }
    }

    fn script_machine(clock: SimClock) -> AgentMachine {
        AgentMachine::new(
            SCOPE,
            clock,
            BTreeMap::from([
                ("execute".into(), policy(Effect::Reads)),
                ("read".into(), policy(Effect::Reads)),
                ("question".into(), policy(Effect::Calls)),
                ("publish".into(), policy(Effect::External)),
                (
                    "grantable".into(),
                    policy(Effect::Acts {
                        tool: "grantable".into(),
                    }),
                ),
            ]),
        )
        .with_approval_authorizer(is_human_device)
    }

    async fn begin_turn<'a>(
        cluster: &'a SimCluster,
        mode: Mode,
        calls: &[(&str, &str)],
    ) -> ManualEngine<'a> {
        cluster
            .initialize_with_workspace(mode, Some("fixture".into()))
            .await;
        let scope = &cluster.mac_executor;
        let mut engine = DurableEngine::new(
            scope,
            script_machine(cluster.clock.clone()),
            cluster.clock.clone(),
            ManualRunner,
            LEASE_MS,
        );
        cluster.at(1_001);
        assert_eq!(engine.acquire().await.unwrap(), 1);
        send_input(
            cluster,
            &mut engine,
            InboxItem::SubmitMessage(user_message(scope.writer(), "Simulate a turn")),
        )
        .await;
        let ticket = engine.start_next_effect().await.unwrap().unwrap();
        assert_eq!(ticket.kind().as_ref(), LLM_EFFECT_KIND);
        engine
            .finish_effect(
                ticket,
                Ok(encode(&LlmResponse {
                    tool_calls: calls
                        .iter()
                        .map(|(id, name)| ToolCall {
                            id: (*id).into(),
                            name: (*name).into(),
                            arguments: json!({"input": "test"}),
                        })
                        .collect(),
                    ..LlmResponse::default()
                })
                .unwrap()),
            )
            .await
            .unwrap();
        engine
    }

    async fn send_input(cluster: &SimCluster, engine: &mut ManualEngine<'_>, item: InboxItem) {
        let scope = &cluster.mac_executor;
        submit_inbox(scope, cluster.at(1_002), &item).await.unwrap();
        assert_eq!(drain_inbox(scope, engine, &cluster.clock).await.unwrap(), 1);
        assert_eq!(engine.step().await.unwrap(), Step::Signal);
    }

    #[tokio::test]
    async fn platform_key_returns_the_durable_receipt_without_dispatching_twice() {
        let cluster = SimCluster::new();
        cluster.initialize(Mode::FullAccess).await;
        let scope = &cluster.mac_executor;
        let mut engine = DurableEngine::new(
            scope,
            script_machine(cluster.clock.clone()),
            cluster.clock.clone(),
            ManualRunner,
            LEASE_MS,
        );
        engine.acquire().await.unwrap();
        send_input(
            &cluster,
            &mut engine,
            InboxItem::SubmitMessage(user_message(scope.writer(), "Publish once")),
        )
        .await;
        let primary = json!({"idempotency_key":"external-operation", "target":{"a":1,"b":2}});
        let equivalent: serde_json::Value = serde_json::from_str(
            r#"{"target":{"b":2,"a":1},"idempotency_key":"external-operation"}"#,
        )
        .unwrap();
        let changed = json!({"idempotency_key":"external-operation", "target":{"a":2,"b":2}});
        let second = json!({"idempotency_key":"dropped-transport", "target":{"a":1,"b":2}});
        let call = |id: &str, arguments| ToolCall {
            id: id.into(),
            name: "publish".into(),
            arguments,
        };
        let llm = engine.start_next_effect().await.unwrap().unwrap();
        engine
            .finish_effect(
                llm,
                Ok(encode(&LlmResponse {
                    tool_calls: vec![
                        call("first", primary),
                        call("in-flight", equivalent.clone()),
                        call("changed", changed),
                        call("uncertain", second.clone()),
                    ],
                    ..LlmResponse::default()
                })
                .unwrap()),
            )
            .await
            .unwrap();
        let mut tools = start_tools(&mut engine, 2).await;
        let publish = tools.remove("first").unwrap();
        let uncertain = tools.remove("uncertain").unwrap();
        let uncertain_id = hex::encode(uncertain.id().0);
        let input: ToolEffectInput = decode(publish.payload()).unwrap();
        assert_eq!(input.call.arguments, json!({"target":{"a":1,"b":2}}));
        assert!(input.idempotency.is_some());
        assert!(engine.start_next_effect().await.unwrap().is_none());
        let outcome = json!({"receipt": ["exact", 7]});
        finish_tool(
            &mut engine,
            publish,
            ToolEffectOutput {
                result: outcome.clone(),
                ..ToolEffectOutput::default()
            },
        )
        .await;
        finish_tool(
            &mut engine,
            uncertain,
            ToolEffectOutput {
                result: json!({"error":"transport ended while waiting for the result"}),
                is_error: true,
                status: ToolEffectStatus::Unknown,
                ..ToolEffectOutput::default()
            },
        )
        .await;
        let llm = engine.start_next_effect().await.unwrap().unwrap();
        assert_eq!(llm.kind().as_ref(), LLM_EFFECT_KIND);
        engine
            .finish_effect(
                llm,
                Ok(encode(&LlmResponse {
                    tool_calls: vec![call("retry", equivalent), call("retry-uncertain", second)],
                    ..LlmResponse::default()
                })
                .unwrap()),
            )
            .await
            .unwrap();
        let next = engine.start_next_effect().await.unwrap().unwrap();
        assert_eq!(next.kind().as_ref(), LLM_EFFECT_KIND);

        let snapshot = scope.reader().snapshot().await.unwrap();
        let events = read_timeline(scope.reader(), &snapshot).await.unwrap();
        let mut results = events
            .into_iter()
            .filter_map(|(_, event)| match event {
                ThreadEvent::ToolResult {
                    call_id, output, ..
                } => Some((call_id, output)),
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(results.remove("first"), Some(outcome.clone()));
        assert_eq!(results.remove("retry"), Some(outcome));
        assert_eq!(results.remove("in-flight").unwrap()["status"], "in_flight");
        assert_eq!(
            results.remove("changed").unwrap()["code"],
            "idempotency_conflict"
        );
        let unknown = results.remove("uncertain").unwrap();
        assert_eq!(unknown["status"], "unknown");
        assert_eq!(unknown["effect_id"], uncertain_id);
        assert_eq!(results.remove("retry-uncertain"), Some(unknown));
    }

    async fn start_tools(
        engine: &mut ManualEngine<'_>,
        count: usize,
    ) -> BTreeMap<String, EffectTicket> {
        let mut tools = BTreeMap::new();
        for _ in 0..count {
            let ticket = engine.start_next_effect().await.unwrap().unwrap();
            let input: ToolEffectInput = decode(ticket.payload()).unwrap();
            assert!(tools.insert(input.call.id, ticket).is_none());
        }
        tools
    }

    async fn script_checkpoint(scope: &Replica<Authority>) -> ScriptCheckpoint {
        let snapshot = scope.reader().snapshot().await.unwrap();
        let blobs = BlobStore::new(scope.reader().chunks(), snapshot.crypto());
        ScriptCheckpoint {
            source: blobs
                .write(&b"return true;"[..], Durability::FullSync)
                .await
                .unwrap()
                .cap()
                .clone(),
            catalog: blobs
                .write(&b"[]"[..], Durability::FullSync)
                .await
                .unwrap()
                .cap()
                .clone(),
            seed: 42,
            began_ms: 1_010,
            history: ScriptHistory::default(),
            program: Default::default(),
            generation: 0,
            state: Default::default(),
            call_base: 0,
        }
    }

    async fn last_script_batch(
        scope: &Replica<Authority>,
        checkpoint: &ScriptCheckpoint,
    ) -> SettledBatch {
        let seq = checkpoint.history.latest.expect("settlement batch");
        let event = read_event(scope, seq).await;
        let ThreadEvent::ScriptSettlementBatch { batch, .. } = event else {
            panic!("settlement batch event expected");
        };
        batch
    }

    async fn yield_script(
        engine: &mut ManualEngine<'_>,
        ticket: EffectTicket,
        checkpoint: Option<ScriptCheckpoint>,
        calls: &[(u32, &str)],
    ) {
        finish_tool(
            engine,
            ticket,
            ToolEffectOutput {
                script: Some(ScriptYield {
                    checkpoint,
                    action: ScriptAction::Wait(
                        calls
                            .iter()
                            .map(|(id, name)| ScriptCall {
                                id: *id,
                                function: (*name).into(),
                                arguments: json!({}),
                            })
                            .collect(),
                    ),
                    progress: Vec::new(),
                    cancelled: Vec::new(),
                }),
                ..ToolEffectOutput::default()
            },
        )
        .await;
    }

    async fn finish_tool(
        engine: &mut ManualEngine<'_>,
        ticket: EffectTicket,
        output: ToolEffectOutput,
    ) {
        engine
            .finish_effect(ticket, Ok(encode(&output).unwrap()))
            .await
            .unwrap();
    }

    async fn assert_no_checkpoint(scope: &Replica<Authority>, outer: &str) {
        let snapshot = scope.reader().snapshot().await.unwrap();
        assert!(
            scope
                .reader()
                .get(&snapshot, &script_key(outer))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn parallel_script_batch_accepts_one_fenced_mixed_decision() {
        use crate::agent::{ApprovalKind, GRANT_EFFECT_KIND};

        let cluster = SimCluster::new();
        let scope = &cluster.mac_executor;
        let mut engine = begin_turn(&cluster, Mode::Default, &[("script", "execute")]).await;
        let checkpoint = script_checkpoint(scope).await;
        let outer = engine.start_next_effect().await.unwrap().unwrap();
        yield_script(
            &mut engine,
            outer,
            Some(checkpoint),
            &[(1, "publish"), (2, "publish"), (3, "grantable")],
        )
        .await;
        let state: AgentState = read_record(scope, STATE).await;
        let request = state.pending_approval.unwrap();
        let ApprovalKind::ToolCalls(calls) = &request.kind else {
            panic!("parallel script calls should share one approval request");
        };
        let [once, denied, always] = calls.as_slice() else {
            panic!("approval request should contain all three calls");
        };
        let decisions = BTreeMap::from([
            (once.call.id.clone(), ApprovalDecision::Approve),
            (denied.call.id.clone(), ApprovalDecision::Deny),
            (always.call.id.clone(), ApprovalDecision::Always),
        ]);
        let resolution = ApprovalResolution {
            id: request.id.clone(),
            outcome: ApprovalOutcome::ToolCalls {
                decisions,
                requested_instead: None,
            },
        };
        let intent = ApprovalIntent::new(&request, resolution.clone()).unwrap();
        let epoch = engine.epoch().unwrap();
        let now = cluster.clock.now_ms();
        let signed = SignedApprovalResolution::issue(
            intent,
            &request,
            SCOPE,
            epoch,
            now,
            &signing_key(MAC_SIGNER),
        )
        .unwrap();
        let contender = signed_approval(
            &request,
            ApprovalDecision::Approve,
            IPHONE_SIGNER,
            epoch,
            now,
        );
        send_input(&cluster, &mut engine, InboxItem::ResolveApproval(signed)).await;
        assert_eq!(engine.step().await.unwrap(), Step::Signal);
        send_input(&cluster, &mut engine, contender).await;
        assert!(
            read_record::<AgentState>(scope, STATE)
                .await
                .pending_approval
                .is_none()
        );

        let mut approved_once = None;
        let mut grant = None;
        let mut resume = None;
        for _ in 0..3 {
            let ticket = engine.start_next_effect().await.unwrap().unwrap();
            if ticket.kind().as_ref() == GRANT_EFFECT_KIND {
                let [input]: [ToolEffectInput; 1] = decode(ticket.payload()).unwrap();
                assert_eq!(input.call.id, always.call.id);
                assert!(grant.replace(ticket).is_none());
            } else {
                let input: ToolEffectInput = decode(ticket.payload()).unwrap();
                if input.call.id == "script" {
                    assert!(resume.replace(ticket).is_none());
                } else {
                    assert_eq!(input.call.id, once.call.id);
                    assert!(approved_once.replace(ticket).is_none());
                }
            }
        }
        assert!(engine.start_next_effect().await.unwrap().is_none());
        engine
            .finish_effect(
                grant.unwrap(),
                Ok(encode(&crate::permissions::Grants::default()).unwrap()),
            )
            .await
            .unwrap();
        let approved_always = engine.start_next_effect().await.unwrap().unwrap();
        let input: ToolEffectInput = decode(approved_always.payload()).unwrap();
        assert_eq!(input.call.id, always.call.id);
        assert!(engine.start_next_effect().await.unwrap().is_none());

        for ticket in [approved_once.unwrap(), approved_always] {
            finish_tool(&mut engine, ticket, ToolEffectOutput::default()).await;
        }
        yield_script(&mut engine, resume.unwrap(), None, &[]).await;
        assert_eq!(engine.step().await.unwrap(), Step::Signal);
        let checkpoint: ScriptCheckpoint = read_record(scope, &script_key("script")).await;
        assert_eq!(
            last_script_batch(scope, &checkpoint)
                .await
                .settlements
                .len(),
            2
        );
        let snapshot = scope.reader().snapshot().await.unwrap();
        let events = read_timeline(scope.reader(), &snapshot).await.unwrap();
        let outcomes = events
            .iter()
            .filter_map(|(_, event)| match event {
                ThreadEvent::ApprovalResolved(actual) => Some(actual),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(outcomes, [&resolution]);
        let results = events
            .iter()
            .filter_map(|(_, event)| match event {
                ThreadEvent::ScriptToolResult {
                    call_id, is_error, ..
                } => Some((call_id.as_str(), *is_error)),
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            results,
            BTreeMap::from([
                (once.call.id.as_str(), false),
                (denied.call.id.as_str(), true),
                (always.call.id.as_str(), false),
            ])
        );
    }

    #[tokio::test]
    async fn signed_managed_calls_reconcile_once_after_interruption() {
        use crate::agent::{GRANT_EFFECT_KIND, MANAGED_RECONCILE_EFFECT_KIND, ManagedToolApproval};

        for decision in [
            ApprovalDecision::Approve,
            ApprovalDecision::ForThread,
            ApprovalDecision::Always,
        ] {
            let cluster = SimCluster::new();
            let scope = &cluster.mac_executor;
            let mut engine = begin_turn(
                &cluster,
                Mode::Default,
                &[("managed", "grantable"), ("local", "grantable")],
            )
            .await;
            let state: AgentState = read_record(scope, STATE).await;
            let request = state.pending_approval.unwrap();
            let intent = ApprovalIntent::respond(&request, decision, None).unwrap();
            let proof = ManagedToolApproval {
                target: DeviceId([51; 32]),
                frame: vec![5, 6, 7],
            };
            let resolution = SignedApprovalResolution::issue_managed(
                intent,
                &request,
                SCOPE,
                1,
                cluster.clock.now_ms(),
                &signing_key(MAC_SIGNER),
                BTreeMap::from([("managed".into(), proof.clone())]),
            )
            .unwrap();
            send_input(
                &cluster,
                &mut engine,
                InboxItem::ResolveApproval(resolution),
            )
            .await;
            if decision == ApprovalDecision::Always {
                let grant = engine.start_next_effect().await.unwrap().unwrap();
                assert_eq!(grant.kind().as_ref(), GRANT_EFFECT_KIND);
                engine
                    .finish_effect(
                        grant,
                        Ok(encode(&crate::permissions::Grants::default()).unwrap()),
                    )
                    .await
                    .unwrap();
            }
            let started = start_tools(&mut engine, 2).await;
            let local: ToolEffectInput = decode(started["local"].payload()).unwrap();
            let initial: ToolEffectInput = decode(started["managed"].payload()).unwrap();
            assert!(local.managed_approval.is_none());
            assert_eq!(initial.managed_approval.as_ref(), Some(&proof));
            let original_id = started["managed"].id();
            drop(engine);

            cluster.at(1_060);
            let mut recovered = DurableEngine::new(
                scope,
                script_machine(cluster.clock.clone()),
                cluster.clock.clone(),
                ManualRunner,
                LEASE_MS,
            );
            assert_eq!(recovered.acquire().await.unwrap(), 2);
            let reconcile = recovered.start_next_effect().await.unwrap().unwrap();
            assert_eq!(reconcile.kind().as_ref(), MANAGED_RECONCILE_EFFECT_KIND);
            assert_ne!(reconcile.id(), original_id);
            assert_eq!(reconcile.payload(), started["managed"].payload(),);
            drop(recovered);

            cluster.at(1_120);
            let mut final_engine = DurableEngine::new(
                scope,
                script_machine(cluster.clock.clone()),
                cluster.clock.clone(),
                ManualRunner,
                LEASE_MS,
            );
            assert_eq!(final_engine.acquire().await.unwrap(), 3);
            let next = final_engine.start_next_effect().await.unwrap().unwrap();
            assert_eq!(next.kind().as_ref(), LLM_EFFECT_KIND);
            let events = read_timeline(scope.reader(), &scope.reader().snapshot().await.unwrap())
                .await
                .unwrap();
            assert_eq!(events.iter().filter(|(_, event)| matches!(
                event,
                ThreadEvent::ToolResult { call_id, interrupted: true, .. } if call_id == "managed"
            )).count(), 1);
        }
    }

    #[tokio::test]
    async fn parallel_scripts_settle_independent_batches_and_delete_their_checkpoints() {
        const A: &str = "script-a";
        let cluster = SimCluster::new();
        let scope = &cluster.mac_executor;
        let mut engine =
            begin_turn(&cluster, Mode::Default, &[(A, "execute"), ("b", "execute")]).await;
        let checkpoint = script_checkpoint(scope).await;
        let mut outer = start_tools(&mut engine, 2).await;
        yield_script(
            &mut engine,
            outer.remove(A).unwrap(),
            Some(checkpoint.clone()),
            &[(1, "read"), (2, "read")],
        )
        .await;
        yield_script(
            &mut engine,
            outer.remove("b").unwrap(),
            Some(checkpoint.clone()),
            &[(1, "unavailable")],
        )
        .await;
        let state: AgentState = read_record(scope, STATE).await;
        assert_eq!(state.active_scripts.len(), 2);
        let mut inner = start_tools(&mut engine, 2).await;
        finish_tool(
            &mut engine,
            inner.remove("script-script-a-2").unwrap(),
            ToolEffectOutput {
                result: json!("second"),
                completed_ms: Some(1_021),
                ..ToolEffectOutput::default()
            },
        )
        .await;

        // B can resume even though its whole batch was denied in the handler.
        assert_eq!(engine.step().await.unwrap(), Step::Signal);
        let saved_b: ScriptCheckpoint = read_record(scope, &script_key("b")).await;
        assert_eq!(saved_b.history.batches, 1);
        let batch = last_script_batch(scope, &saved_b).await;
        assert_eq!(batch.time_ms, checkpoint.began_ms);
        let denied: ThreadEvent = read_event(scope, batch.settlements[0].result_seq).await;
        assert!(
            matches!(denied, ThreadEvent::ScriptToolResult { outer_call_id, is_error: true, .. } if outer_call_id == "b")
        );
        let saved_a: ScriptCheckpoint = read_record(scope, &script_key(A)).await;
        assert_eq!(saved_a.history.batches, 0);
        let mut resume = start_tools(&mut engine, 1).await;
        let ticket = resume.remove("b").unwrap();
        let input: ToolEffectInput = decode(ticket.payload()).unwrap();
        assert!(input.call.arguments.is_null());
        engine
            .finish_effect(ticket, Err(Bytes::from_static(b"script threw")))
            .await
            .unwrap();
        assert_no_checkpoint(scope, "b").await;

        finish_tool(
            &mut engine,
            inner.remove("script-script-a-1").unwrap(),
            ToolEffectOutput {
                result: json!("first"),
                completed_ms: Some(1_020),
                ..ToolEffectOutput::default()
            },
        )
        .await;
        // The Mac loses its lease after the last settlement and before the replay signal.
        let scope = &cluster.vps_executor;
        let mut engine = DurableEngine::new(
            scope,
            script_machine(cluster.clock.clone()),
            cluster.clock.clone(),
            ManualRunner,
            LEASE_MS,
        );
        cluster.at(1_060);
        assert_eq!(engine.acquire().await.unwrap(), 2);
        assert_eq!(engine.step().await.unwrap(), Step::Signal);
        let saved_a: ScriptCheckpoint = read_record(scope, &script_key(A)).await;
        assert_eq!(saved_a.source, checkpoint.source);
        assert_eq!(saved_a.catalog, checkpoint.catalog);
        assert_eq!(saved_a.history.batches, 1);
        let batch = last_script_batch(scope, &saved_a).await;
        assert_eq!(batch.time_ms, 1_021);
        assert_eq!(batch.settlements.len(), 2);
        for (settlement, (call_id, value)) in
            batch.settlements.iter().zip([(2, "second"), (1, "first")])
        {
            assert_eq!(settlement.call_id, call_id);
            let event: ThreadEvent = read_event(scope, settlement.result_seq).await;
            assert!(
                matches!(event, ThreadEvent::ScriptToolResult { outer_call_id, output, is_error: false, .. }
                if outer_call_id == A && output == json!(value))
            );
        }
        let mut resume = start_tools(&mut engine, 1).await;
        yield_script(
            &mut engine,
            resume.remove(A).unwrap(),
            None,
            &[(3, "unavailable")],
        )
        .await;
        assert_eq!(engine.step().await.unwrap(), Step::Signal);
        let saved_a: ScriptCheckpoint = read_record(scope, &script_key(A)).await;
        assert_eq!(saved_a.history.batches, 2);
        assert_eq!(
            last_script_batch(scope, &saved_a).await.settlements[0].call_id,
            3
        );
        let mut resume = start_tools(&mut engine, 1).await;
        finish_tool(
            &mut engine,
            resume.remove(A).unwrap(),
            ToolEffectOutput {
                result: json!({"return": true}),
                ..ToolEffectOutput::default()
            },
        )
        .await;
        assert_no_checkpoint(scope, A).await;
        let state: AgentState = read_record(scope, STATE).await;
        assert!(state.active_scripts.is_empty());
        assert_eq!(state.phase, AgentPhase::RunningLlm);
    }

    #[tokio::test]
    async fn concurrent_review_fallbacks_get_distinct_queued_approval_ids() {
        let cluster = SimCluster::new();
        let scope = &cluster.mac_executor;
        let mut engine = begin_turn(
            &cluster,
            Mode::Auto,
            &[("q", "question"), ("a", "execute"), ("b", "execute")],
        )
        .await;
        let checkpoint = script_checkpoint(scope).await;
        let mut tools = start_tools(&mut engine, 3).await;
        finish_tool(
            &mut engine,
            tools.remove("q").unwrap(),
            ToolEffectOutput {
                wait: Some(ToolWait::Question {
                    prompt: "Proceed?".into(),
                    options: Vec::new(),
                    multi_select: false,
                    allow_custom: true,
                }),
                ..ToolEffectOutput::default()
            },
        )
        .await;
        for id in ["a", "b"] {
            yield_script(
                &mut engine,
                tools.remove(id).unwrap(),
                Some(checkpoint.clone()),
                &[(1, "publish")],
            )
            .await;
        }
        let before = event_cursor(scope).await;
        for _ in 0..2 {
            let review = engine.start_next_effect().await.unwrap().unwrap();
            assert_eq!(review.kind().as_ref(), REVIEW_EFFECT_KIND);
            engine
                .finish_effect(review, Err(Bytes::from_static(b"review unavailable")))
                .await
                .unwrap();
        }
        let queued: AgentState = read_record(scope, STATE).await;
        assert_eq!(event_cursor(scope).await, before);
        assert_eq!(queued.next_approval_seq, 3);
        let pending = queued.pending_approval.unwrap();
        let epoch = engine.epoch().unwrap();
        send_input(
            &cluster,
            &mut engine,
            signed_approval(
                &pending,
                ApprovalDecision::Approve,
                VPS_SIGNER,
                epoch,
                cluster.clock.now_ms(),
            ),
        )
        .await;
        assert_eq!(
            read_record::<AgentState>(scope, STATE)
                .await
                .pending_approval
                .unwrap()
                .id,
            pending.id
        );
        for expected in ["approval-0", "approval-1", "approval-2"] {
            let state: AgentState = read_record(scope, STATE).await;
            let pending = state.pending_approval.unwrap();
            assert_eq!(pending.id, expected);
            send_input(
                &cluster,
                &mut engine,
                signed_approval(
                    &pending,
                    ApprovalDecision::Deny,
                    MAC_SIGNER,
                    epoch,
                    cluster.clock.now_ms(),
                ),
            )
            .await;
            if expected == "approval-1" {
                assert_eq!(engine.step().await.unwrap(), Step::Signal);
            }
        }
        let state: AgentState = read_record(scope, STATE).await;
        assert!(state.pending_approval.is_none());
        assert_eq!(state.next_approval_seq, 3);
        assert_eq!(engine.step().await.unwrap(), Step::Signal);
        assert_eq!(start_tools(&mut engine, 2).await.len(), 2);
    }

    #[tokio::test]
    async fn cancellation_deletes_parallel_checkpoints_and_ignores_late_effects() {
        let cluster = SimCluster::new();
        let scope = &cluster.mac_executor;
        let mut engine = begin_turn(
            &cluster,
            Mode::Default,
            &[("a", "execute"), ("b", "execute")],
        )
        .await;
        let checkpoint = script_checkpoint(scope).await;
        let mut outer = start_tools(&mut engine, 2).await;
        yield_script(
            &mut engine,
            outer.remove("a").unwrap(),
            Some(checkpoint.clone()),
            &[(1, "read")],
        )
        .await;
        yield_script(
            &mut engine,
            outer.remove("b").unwrap(),
            Some(checkpoint),
            &[(1, "publish")],
        )
        .await;
        let mut inner = start_tools(&mut engine, 1).await;
        let running = inner.remove("script-a-1").unwrap();
        send_input(&cluster, &mut engine, InboxItem::Cancel).await;
        assert_no_checkpoint(scope, "a").await;
        assert_no_checkpoint(scope, "b").await;
        let cancelled: AgentState = read_record(scope, STATE).await;
        assert_eq!(cancelled.phase, AgentPhase::Idle);
        assert!(cancelled.active_scripts.is_empty());
        assert!(cancelled.pending_approval.is_none());
        assert!(cancelled.pending_effects.is_empty());
        finish_tool(&mut engine, running, ToolEffectOutput::default()).await;
        assert_eq!(engine.step().await.unwrap(), Step::Idle);
        let snapshot = scope.reader().snapshot().await.unwrap();
        let timeline = read_timeline(scope.reader(), &snapshot).await.unwrap();
        for outer in ["a", "b"] {
            assert_eq!(timeline.iter().filter(|(_, event)| matches!(event,
                ThreadEvent::ToolResult { call_id, is_error: true, interrupted: true, .. } if call_id == outer)).count(), 1);
            assert_eq!(timeline.iter().filter(|(_, event)| matches!(event,
                ThreadEvent::ScriptToolResult { outer_call_id, is_error: true, .. } if outer_call_id == outer)).count(), 1);
        }
        assert!(matches!(
            timeline.last().unwrap().1,
            ThreadEvent::TurnCancelled
        ));
    }

    #[tokio::test]
    async fn script_continuation_seals_the_cursor_and_cancels_a_pending_race_loser() {
        use crate::agent::{ScriptProgressEvent, ScriptState};

        let cluster = SimCluster::new();
        let scope = &cluster.mac_executor;
        let mut engine = begin_turn(&cluster, Mode::Default, &[("workflow", "execute")]).await;
        let checkpoint = script_checkpoint(scope).await;
        let mut tools = start_tools(&mut engine, 1).await;
        yield_script(
            &mut engine,
            tools.remove("workflow").unwrap(),
            Some(checkpoint.clone()),
            &[(1, "read"), (2, "read")],
        )
        .await;
        let mut children = start_tools(&mut engine, 2).await;
        finish_tool(
            &mut engine,
            children.remove("script-workflow-1").unwrap(),
            ToolEffectOutput {
                result: json!({"winner": true}),
                completed_ms: Some(1_026),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(engine.step().await.unwrap(), Step::Signal);
        let current: ScriptCheckpoint = read_record(scope, &script_key("workflow")).await;
        assert_eq!(current.history.batches, 1);
        let mut tools = start_tools(&mut engine, 1).await;
        finish_tool(
            &mut engine,
            tools.remove("workflow").unwrap(),
            ToolEffectOutput {
                script: Some(ScriptYield {
                    checkpoint: None,
                    action: ScriptAction::Continue {
                        state: serde_json::Value::Null,
                        call_cursor: 2,
                    },
                    progress: vec![ScriptProgressEvent {
                        id: 1,
                        data: json!("sealed"),
                    }],
                    cancelled: vec![2],
                }),
                ..Default::default()
            },
        )
        .await;
        let next: ScriptCheckpoint = read_record(scope, &script_key("workflow")).await;
        assert_eq!(next.generation, 1);
        assert_eq!(next.call_base, 2);
        assert_eq!(next.history, ScriptHistory::default());
        assert!(matches!(
            next.state,
            ScriptState::Json(serde_json::Value::Null)
        ));
        assert_eq!(next.source, checkpoint.source);
        assert_eq!(next.catalog, checkpoint.catalog);
        finish_tool(
            &mut engine,
            children.remove("script-workflow-2").unwrap(),
            ToolEffectOutput {
                result: json!({"late": true}),
                ..Default::default()
            },
        )
        .await;
        let mut tools = start_tools(&mut engine, 1).await;
        let resumed = tools.remove("workflow").unwrap();
        assert!(
            decode::<ToolEffectInput>(resumed.payload())
                .unwrap()
                .call
                .arguments
                .is_null()
        );
        finish_tool(
            &mut engine,
            resumed,
            ToolEffectOutput {
                script: Some(ScriptYield {
                    checkpoint: None,
                    action: ScriptAction::Complete,
                    progress: vec![ScriptProgressEvent {
                        id: 1,
                        data: json!("finished"),
                    }],
                    cancelled: Vec::new(),
                }),
                result: json!({"return": true}),
                ..Default::default()
            },
        )
        .await;
        assert_no_checkpoint(scope, "workflow").await;
        let snapshot = scope.reader().snapshot().await.unwrap();
        let events = read_timeline(scope.reader(), &snapshot).await.unwrap();
        let progress = events
            .iter()
            .filter_map(|(_, event)| match event {
                ThreadEvent::ScriptProgress {
                    outer_call_id,
                    generation,
                    event,
                } if outer_call_id == "workflow" => Some((*generation, event.id)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(progress, [(0, 1), (1, 1)]);
        assert!(events.iter().any(|(_, event)| matches!(event,
            ThreadEvent::ScriptGenerationSealed { generation: 0, last_batch, call_cursor: 2, .. }
            if *last_batch == current.history.latest)));
        assert!(events.iter().any(|(_, event)| matches!(event,
            ThreadEvent::ScriptToolResult { call_id, output, is_error: true, .. }
            if call_id == "script-workflow-2" && output["status"] == "cancelled")));
        assert!(!events.iter().any(|(_, event)| matches!(event,
            ThreadEvent::ScriptToolResult { output, .. } if output.get("late").is_some())));
    }

    #[tokio::test]
    async fn exhausted_script_settlement_ids_close_the_script_and_advance_the_turn() {
        let cluster = SimCluster::new();
        let scope = &cluster.mac_executor;
        let mut engine = begin_turn(&cluster, Mode::Default, &[("a", "execute")]).await;
        let mut checkpoint = script_checkpoint(scope).await;
        let mut outer = start_tools(&mut engine, 1).await;
        yield_script(
            &mut engine,
            outer.remove("a").unwrap(),
            Some(checkpoint.clone()),
            &[(1, "unavailable")],
        )
        .await;
        checkpoint.history.batches = u32::MAX;
        let encoded = encode(&checkpoint).unwrap();
        let mut tx = scope.begin().await.unwrap();
        tx.put(script_key("a"), encoded).unwrap();
        scope
            .commit(tx, cluster.at(1_003), Durability::FullSync)
            .await
            .unwrap();
        assert_eq!(engine.step().await.unwrap(), Step::Signal);
        assert_no_checkpoint(scope, "a").await;
        let state: AgentState = read_record(scope, STATE).await;
        let result: ThreadEvent = read_event(scope, event_cursor(scope).await).await;
        assert!(
            matches!(result, ThreadEvent::ToolResult { call_id, is_error: true, output, .. }
            if call_id == "a" && output == json!({"error": "script history exhausted its generation budget"}))
        );
        assert_eq!(state.phase, AgentPhase::RunningLlm);
        assert_eq!(
            engine
                .start_next_effect()
                .await
                .unwrap()
                .unwrap()
                .kind()
                .as_ref(),
            LLM_EFFECT_KIND
        );
    }
}
