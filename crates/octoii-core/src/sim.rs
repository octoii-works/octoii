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
    use siphon_db::{
        BlobStore, DbError, InlineWorkPool, KeyRange, Scope, ScopeConfig, ScopeSnapshot,
        sync::{
            ApplyOutcome, SyncAction, SyncFrame, SyncOptions, SyncPreference, SyncSession,
            TransferPlan, WireChunk,
        },
    };
    use siphon_durable::{Clock, DurableEngine, DurableError, EffectId, EffectRunner, Step};
    use siphon_store::{
        AuthorizedRefStore, ChunkPin, ChunkStore, CipherSuite, Codec, DeviceId, DeviceRoster,
        Durability, EncryptedChunkAccess, FaultInjectingStore, HlcTimestamp, MasterRootKey,
        MemStore, Padding, Permission, PersonalMembership, PersonalVerifier, RefStore,
        RosterDevice, ScopeId, ScopeKeyMode, StorageFault, StoreError, TieredStore,
        WatermarkTracker,
    };

    use crate::{
        agent::{
            AgentError, AgentMachine, AgentPhase, AgentState, AgentToolPolicy, ApprovalDecision,
            ApprovalPolicy, ApprovalResolution, ArtifactMutation, InboxItem, LLM_EFFECT_KIND,
            LlmTurnInput, MessagePart, ThreadEvent, ToolEffectInput, ToolEffectOutput, ToolWait,
            UserMessage, ViewMutation, WatchDirective, WatchRecord, WatchTrigger, drain_inbox,
            read_timeline, submit_inbox,
        },
        llm::{LlmProvider, LlmRequest, LlmResponse, MockLlmProvider, ToolCall},
        routing::DeviceSelector,
        schema::{
            Audience, INBOX, META, STATE, ThreadMeta, artifact_key, decode, encode,
            thread_policies, view_key,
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

    type Storage = Arc<FaultInjectingStore<MemStore>>;
    type Verifier = Arc<PersonalVerifier>;
    type Membership = Arc<PersonalMembership>;
    type Replica<R = Storage> = Scope<Storage, R, Verifier, Membership>;
    type Authority = Arc<AuthorizedRefStore<Storage, Verifier>>;
    type Session = SyncSession<Verifier, Membership>;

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
        incoming: Replica,
        relay: Storage,
        verifier: Verifier,
        membership: Membership,
        clock: SimClock,
    }

    impl SimCluster {
        fn new() -> Self {
            let authority = SigningKey::from_bytes(&[1; 32]);
            let signers = [2, 3, 4].map(|seed| SigningKey::from_bytes(&[seed; 32]));
            let mut roster = DeviceRoster::new(SCOPE, 1, 0, ScopeKeyMode::Derived);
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
            let mut config = ScopeConfig::new(SCOPE);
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
                incoming: open_scope(
                    relay.clone(),
                    Self::store(),
                    &vps_signer,
                    &verifier,
                    &membership,
                    config,
                ),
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

        async fn initialize(&self) {
            let mac_scope = &self.mac_executor;
            let at = self.at(1_000);
            let mut tx = mac_scope.begin().await.unwrap();
            tx.put(
                META,
                encode(&ThreadMeta {
                    thread_id: "thread".into(),
                    title: "Recovery".into(),
                    model: "mock".into(),
                    workspace_id: None,
                    parent_thread_id: None,
                    audience: Audience::Root,
                    system_prompt_hash: [0; 32],
                    created_hlc: at,
                })
                .unwrap(),
            );
            mac_scope
                .commit(tx, at, Durability::FullSync)
                .await
                .unwrap();
        }

        async fn pull<S: RefStore, R: RefStore>(&self, source: &Replica<S>, receiver: &Replica<R>) {
            let mut source = self.peer(source).await;
            let mut receiver = self.peer(receiver).await;
            receiver.session.start_catalog();
            for _ in 0..256 {
                let mut progressed = false;
                progressed |= forward(&mut source, &mut receiver).await;
                progressed |= forward(&mut receiver, &mut source).await;
                if !progressed {
                    return;
                }
            }
            panic!("Siphon simulation did not quiesce");
        }

        async fn peer<'a, R: RefStore>(&self, scope: &'a Replica<R>) -> Peer<'a, R> {
            let snapshot = scope.snapshot().await.unwrap();
            let session = SyncSession::new(
                self.verifier.clone(),
                self.membership.clone(),
                WatermarkTracker::new(),
                snapshot.head().cloned(),
                SyncOptions {
                    preference: SyncPreference::Merkle,
                    suite: SUITE,
                    codec: Codec::None,
                    padding: Padding::None,
                    relay_salt: [6; 32],
                },
            )
            .unwrap();
            Peer {
                scope,
                snapshot,
                session,
                pins: ChunkPin::default(),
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
            access,
            refs,
            verifier.clone(),
            signer.clone(),
            config,
            InlineWorkPool,
        )
    }

    struct Peer<'a, R> {
        scope: &'a Replica<R>,
        snapshot: ScopeSnapshot,
        session: Session,
        pins: ChunkPin,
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
            let chunks = self.scope.chunks();
            while let Some(action) = pending.pop_front() {
                match action {
                    SyncAction::Prepare {
                        transfer, commit, ..
                    } => {
                        assert_eq!(self.snapshot.commit_cap(), Some(commit));
                        let ids: Vec<_> = self
                            .scope
                            .reachable_ids(&self.snapshot, usize::MAX)
                            .await
                            .unwrap()
                            .into_iter()
                            .collect();
                        self.pins.extend(chunks.pin_batch(&ids).unwrap());
                        self.session
                            .start_transfer(transfer, TransferPlan::Merkle { commit: None })
                            .unwrap();
                    }
                    SyncAction::Read { transfer, ids } => {
                        self.pins.extend(chunks.pin_batch(&ids).unwrap());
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
                        self.pins.extend(chunks.pin_batch(&ids).unwrap());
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
                        assert_eq!(self.scope.snapshot().await.unwrap().ref_hash(), expected);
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
                    SyncAction::ServeSnapshot { .. } | SyncAction::Rebuild { .. } => {
                        panic!("snapshot action in a Merkle transfer");
                    }
                }
            }
        }
    }

    struct ScriptedRunner {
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
            assert_eq!(scope, SCOPE);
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
                b"tool.publish" | b"tool.watch" => {
                    let effect: ToolEffectInput = decode(&payload).unwrap();
                    assert_eq!(effect.selector, DeviceSelector::Local);
                    Ok(encode(&self.output).unwrap())
                }
                _ => panic!("unexpected effect kind"),
            }
        }
    }

    fn policy(approval: ApprovalPolicy) -> AgentToolPolicy {
        AgentToolPolicy {
            selector: DeviceSelector::Local,
            approval,
            allowed_in_explorer: false,
        }
    }

    fn machine() -> AgentMachine {
        AgentMachine::new(BTreeMap::from([
            ("write".into(), policy(ApprovalPolicy::Automatic)),
            ("publish".into(), policy(ApprovalPolicy::Required)),
        ]))
    }

    fn user_message(device: DeviceId, text: &str) -> UserMessage {
        UserMessage {
            parts: vec![MessagePart::Text(text.into())],
            active_view: None,
            sender_device: device,
        }
    }

    async fn read_record<T: DeserializeOwned>(replica: &Replica<impl RefStore>, key: &[u8]) -> T {
        let view = replica.snapshot().await.unwrap();
        let value = replica.get(&view, key).await.unwrap().unwrap();
        decode(value.as_ref()).unwrap()
    }

    #[tokio::test]
    async fn three_devices_converge_after_crash_without_replaying_the_tool() {
        let cluster = SimCluster::new();
        let mac_scope = &cluster.mac_executor;
        let vps_scope = &cluster.vps_executor;
        cluster.initialize().await;
        cluster.pull(mac_scope, &cluster.iphone).await;

        let trace = Rc::new(RefCell::new(Vec::new()));
        let mac_runner = ScriptedRunner::new(
            LlmResponse {
                tool_calls: ["write", "publish"]
                    .map(|tool| ToolCall {
                        id: format!("{tool}-1"),
                        name: tool.into(),
                        arguments: json!({}),
                    })
                    .into(),
                ..LlmResponse::default()
            },
            ToolEffectOutput::default(),
            &trace,
        );
        let mut mac = DurableEngine::new(
            mac_scope,
            machine(),
            cluster.clock.clone(),
            &mac_runner,
            LEASE_MS,
        );
        let mut contender = DurableEngine::new(
            vps_scope,
            machine(),
            cluster.clock.clone(),
            &mac_runner,
            LEASE_MS,
        );
        cluster.at(1_001);
        assert_eq!(mac.acquire().await.unwrap(), Some(1));
        assert_eq!(contender.acquire().await.unwrap(), None);

        submit_inbox(
            mac_scope,
            cluster.at(1_002),
            &InboxItem::SubmitMessage(user_message(mac_scope.writer(), "Prepare a report")),
        )
        .await
        .unwrap();
        assert_eq!(drain_inbox(mac_scope, &mut mac).await.unwrap(), 1);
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
            &InboxItem::ResolveApproval(ApprovalResolution {
                id: approval.id,
                decision: ApprovalDecision::Approve,
                answer: None,
            }),
        )
        .await
        .unwrap();

        cluster.pull(mac_scope, &cluster.vps).await;
        // A local replica already observing the other owner's lease cannot append
        // an inbox row to that ref. The offline phone forked from epoch zero.
        assert!(matches!(
            submit_inbox(&cluster.vps, cluster.at(1_005), &InboxItem::Cancel).await,
            Err(AgentError::Db(DbError::Store(StoreError::EpochFenced)))
        ));

        cluster.at(1_060);
        let old = vps_scope.snapshot().await.unwrap();
        let blob = BlobStore::new(vps_scope.chunks(), old.crypto())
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
                files: BTreeMap::from([(
                    "report.txt".into(),
                    ArtifactEntry {
                        media_type: "text/plain".into(),
                        size: ARTIFACT_DATA.len() as u64,
                        blob: blob.cap(),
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
            machine(),
            cluster.clock.clone(),
            &vps_runner,
            LEASE_MS,
        );
        assert_eq!(vps.acquire().await.unwrap(), Some(2));

        let before = vps_scope.snapshot().await.unwrap().ref_hash();
        assert!(matches!(
            mac.finish_effect(ticket, Ok(Bytes::new())).await,
            Err(DurableError::EpochFenced)
        ));
        assert_eq!(vps_scope.snapshot().await.unwrap().ref_hash(), before);

        // The session keeps its rollback watermark. Receive the older divergent
        // head in a separate incoming replica, then use Siphon's authenticated merge.
        cluster.pull(&cluster.iphone, &cluster.incoming).await;
        let incoming = cluster.incoming.snapshot().await.unwrap();
        assert_eq!(incoming.head().unwrap().epoch, 0);
        vps_scope
            .merge_head(
                incoming.head().unwrap().clone(),
                cluster.at(1_061),
                &thread_policies(),
                Durability::FullSync,
            )
            .await
            .unwrap()
            .unwrap();

        assert_eq!(drain_inbox(vps_scope, &mut vps).await.unwrap(), 2);
        assert_eq!(drain_inbox(vps_scope, &mut vps).await.unwrap(), 0);
        for expected in [
            Step::Signal,
            Step::Signal,
            Step::Effect,
            Step::Effect,
            Step::Idle,
        ] {
            assert_eq!(vps.step().await.unwrap(), expected);
        }
        assert_eq!(
            *trace.borrow(),
            ["llm.turn", "tool.write", "tool.publish", "llm.turn"]
        );
        let authoritative = vps_scope.snapshot().await.unwrap();
        let timeline = read_timeline(vps_scope, &authoritative).await.unwrap();
        assert_eq!(
            timeline.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            (0..timeline.len() as u64).collect::<Vec<_>>()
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
            event, ThreadEvent::ToolResult { call_id, is_error: true, interrupted: true, .. } if call_id == "write-1"
        )));
        assert!(timeline.iter().any(|(_, event)| matches!(
            event,
            ThreadEvent::ApprovalResolved(ApprovalResolution {
                decision: ApprovalDecision::Approve,
                ..
            })
        )));
        assert_eq!(timeline.iter().filter(|(_, event)| matches!(
            event, ThreadEvent::UserMessage { sender_device, .. } if *sender_device == cluster.iphone.writer()
        )).count(), 1);
        assert!(matches!(timeline.last().unwrap().1,
            ThreadEvent::AssistantTurn(ref reply) if reply.text == "Report complete"));
        assert!(
            vps_scope
                .read_range(&authoritative, KeyRange::prefix(INBOX))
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
            let snapshot = replica.snapshot().await.unwrap();
            assert_eq!(snapshot.root(), authoritative.root());
            assert_eq!(snapshot.ref_hash(), authoritative.ref_hash());
        }
        let view: DurableView = read_record(&cluster.iphone, &view_key("report")).await;
        assert_eq!((view.kind(), view.revision), (ViewKind::Surface, 1));
        let manifest: ArtifactManifest =
            read_record(&cluster.iphone, &artifact_key("report-data")).await;
        let cap = manifest.files["report.txt"].blob;
        assert_eq!(
            cluster
                .iphone
                .chunks()
                .has_batch(&[cap.id()])
                .await
                .unwrap(),
            [false]
        );
        let cache = TieredStore::new(cluster.iphone.chunks().clone(), cluster.relay.clone());
        let phone = cluster.iphone.snapshot().await.unwrap();
        let downloaded = BlobStore::new(&cache, phone.crypto())
            .read_range(cap, 0, ARTIFACT_DATA.len())
            .await
            .unwrap();
        assert_eq!(downloaded.as_ref(), ARTIFACT_DATA);
        assert_eq!(
            cluster
                .iphone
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
        cluster.initialize().await;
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
                watches: vec![WatchDirective::Register(WatchRecord {
                    id: "timer".into(),
                    trigger: WatchTrigger::Timer { at: 1_090 },
                    reason: "Check again".into(),
                })],
                wait: Some(ToolWait::Dormant),
                ..ToolEffectOutput::default()
            },
            &trace,
        );
        let machine = AgentMachine::new(BTreeMap::from([(
            "watch".into(),
            policy(ApprovalPolicy::Automatic),
        )]));
        let mac_scope = &cluster.mac_executor;
        let mut mac = DurableEngine::new(
            mac_scope,
            machine,
            cluster.clock.clone(),
            &mac_runner,
            LEASE_MS,
        );
        cluster.at(1_001);
        assert_eq!(mac.acquire().await.unwrap(), Some(1));
        submit_inbox(
            mac_scope,
            cluster.at(1_002),
            &InboxItem::SubmitMessage(user_message(mac_scope.writer(), "Check again later")),
        )
        .await
        .unwrap();
        assert_eq!(drain_inbox(mac_scope, &mut mac).await.unwrap(), 1);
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
            AgentMachine::default(),
            cluster.clock.clone(),
            &vps_runner,
            LEASE_MS,
        );
        cluster.at(1_060);
        assert_eq!(vps.acquire().await.unwrap(), Some(2));
        assert_eq!(vps.step().await.unwrap(), Step::Idle);
        cluster.at(1_090);
        for expected in [Step::Alarm, Step::Effect, Step::Idle] {
            assert_eq!(vps.step().await.unwrap(), expected);
        }
        let state: AgentState = read_record(vps_scope, STATE).await;
        assert_eq!(state.phase, AgentPhase::Idle);
        assert!(state.active_watches.is_empty());
        let snapshot = vps_scope.snapshot().await.unwrap();
        let timeline = read_timeline(vps_scope, &snapshot).await.unwrap();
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
}
