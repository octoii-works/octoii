//! Structured driver admission, context and dispatch reservations.
use super::{attachments::RunAttachments, *};
use crate::{automation::schedule::TurnInputMode, store::mailbox::MailboxDispatch};
use octoii_core::ProviderBinding;

impl ExecContext {
    pub(super) async fn complete_structured_start(
        &mut self,
        instance: ProcInstance,
        session: drivers::Session,
        admission: DriverAdmission,
        input: Option<String>,
        now_ms: u64,
    ) -> Result<()> {
        if let Some(handoff) = &session.handoff {
            let record = self.kernel.proc(instance)?;
            let store = self.store.clone();
            let binding = store.reset_context(&record, handoff.clone()).await?;
            if self.kernel.proc(instance)? != record || self.kernel.is_stopping(instance) {
                return Err(GateError::StaleInstance.into());
            }
            self.kernel
                .mutate(|tx| tx.set_provider_binding(instance, binding))?;
            self.entry_sources.publish_committed(instance);
        }
        let (_, delta) = self.kernel.stage(|tx| {
            if let Some(mut binding) = tx.proc(instance)?.provider_binding.clone() {
                binding.native_session_id = session.native_session_id.clone();
                tx.set_provider_binding(instance, binding)?;
            }
            tx.complete_start(instance, admission, now_ms)?;
            tx.transition(instance, ProcState::Idle, now_ms)?;
            Ok(())
        })?;
        self.publish(delta).await?;
        self.executions
            .insert_driver(instance, StructuredProc::Idle(session));
        if let Some(input) = input {
            self.start_structured_run(instance, &input, now_ms, false)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn start_structured_run(
        &mut self,
        instance: ProcInstance,
        text: &str,
        now_ms: u64,
        fresh: bool,
    ) -> Result<()> {
        self.start_run(
            instance,
            text,
            now_ms,
            None,
            TurnInputMode::Plain { fresh },
            None,
        )
        .await
    }

    pub(super) async fn start_mailbox_run(
        &mut self,
        instance: ProcInstance,
        text: &str,
        now_ms: u64,
        delivery: &MailboxDispatch,
        mode: TurnInputMode,
    ) -> Result<()> {
        self.start_run(instance, text, now_ms, Some(delivery), mode, None)
            .await
    }

    pub(super) async fn start_composer_run(
        &mut self,
        instance: ProcInstance,
        text: &str,
        now_ms: u64,
        attachments: Arc<RunAttachments>,
    ) -> Result<()> {
        self.start_run(
            instance,
            text,
            now_ms,
            None,
            TurnInputMode::Plain { fresh: false },
            Some(attachments),
        )
        .await
    }

    async fn start_run(
        &mut self,
        instance: ProcInstance,
        text: &str,
        now_ms: u64,
        delivery: Option<&MailboxDispatch>,
        mode: TurnInputMode,
        attachments: Option<Arc<RunAttachments>>,
    ) -> Result<()> {
        let fresh = matches!(mode, TurnInputMode::Plain { fresh: true });
        self.ensure_session_writer(self.kernel.proc(instance)?.session_id)?;
        if text.len() > drivers::MAX_PROMPT_BYTES {
            return Err(GateError::InvalidRequest("prompt exceeds the input budget".into()).into());
        }
        if !self.executions.driver(instance, |driver| {
            matches!(driver, Some(StructuredProc::Idle(_)))
        }) {
            return Err(
                GateError::Unsupported("structured session is busy or unavailable".into()).into(),
            );
        }
        let record = self.kernel.proc(instance)?;
        if matches!(record.state, ProcState::Waiting { .. }) && delivery.is_none() {
            return Err(GateError::InvalidTransition.into());
        }
        let workspace = self.policy_workspace(record.session_id)?;
        self.ensure_policy_workspace(&workspace).await?;
        self.workspace_policy(&workspace)?
            .check_tool("proc.send", &[])?;
        if self.kernel.proc(instance)? != record {
            return Err(GateError::StaleInstance.into());
        }

        if fresh && (record.spawned_by.is_none() || record.state != ProcState::Idle) {
            return Err(GateError::InvalidRequest(
                "fresh input requires an idle structured child".into(),
            )
            .into());
        }
        if !fresh
            && record
                .provider_binding
                .as_ref()
                .is_some_and(|binding| binding.tainted)
        {
            return Err(GateError::Unsupported(
                "provider context is tainted; use a fresh context or handoff".into(),
            )
            .into());
        }
        let session_id = record.session_id;
        let generation = self.checkout_generation(session_id)?;
        // Charge the durable lineage before admitting a provider effect.
        // Paid execution cannot be admitted under a monetary ceiling without a driver quote.
        if self
            .kernel
            .inspect(|kernel| kernel.has_turn_cost_ceiling(instance))?
        {
            return Err(GateError::CostAccountingUnavailable.into());
        }
        let (_, charge) = self.kernel.stage(|tx| tx.charge_turn(instance, 0))?;
        self.publish(charge).await?;
        // The journal and provider binding are a single same-Session effect.
        let reservation = self.kernel.reserve_session(session_id).ok_or_else(|| {
            octoii_storage::StoreError::Transient {
                detail: "Session publication is in progress".into(),
            }
        })?;
        let store = self.store.clone();
        if fresh {
            let record = self.kernel.proc(instance)?;
            let binding = store.reset_context(&record, String::new()).await?;
            if self.kernel.proc(instance)? != record || self.kernel.is_stopping(instance) {
                return Err(GateError::StaleInstance.into());
            }
            self.kernel
                .mutate(|tx| tx.set_provider_binding(instance, binding))?;
            self.entry_sources.publish_committed(instance);
        }
        let record = self.kernel.proc(instance)?;
        let previous = if !fresh && record.driver == DriverKind::Builtin {
            store.builtin_context(&record).await?
        } else {
            None
        };
        let artifacts = attachments
            .as_deref()
            .map_or_else(Vec::new, RunAttachments::artifacts);
        if self.kernel.proc(instance)? != record || self.kernel.is_stopping(instance) {
            return Err(GateError::StaleInstance.into());
        }
        let dispatch = match store
            .reserve_dispatch(&record, text, delivery, generation, &artifacts)
            .await
        {
            Ok(dispatch) => dispatch,
            Err(error) => {
                self.session_health.failed(session_id, &error, now_ms);
                if self.session_health.is_degraded(session_id) {
                    self.local_outcomes.insert(
                        instance,
                        health::LocalOutcome {
                            session: session_id,
                            status: ProcState::Idle,
                            reconcile: true,
                        },
                    );
                }
                return Err(error);
            }
        };
        self.entry_sources.publish_committed(instance);
        if let TurnInputMode::Declared { schedule } = mode
            && let Err(error) = self
                .recheck_declared_prompt(session_id, instance, dispatch.id, schedule)
                .await
        {
            if let Err(cleanup) = store
                .finish_dispatch(&record, &dispatch, NoticeKind::Expired, &[])
                .await
            {
                self.session_health.failed(session_id, &cleanup, now_ms);
                self.local_outcomes.insert(
                    instance,
                    health::LocalOutcome {
                        session: session_id,
                        status: ProcState::Idle,
                        reconcile: true,
                    },
                );
            }
            return Err(error);
        }
        if self.kernel.proc(instance)? != record || self.kernel.is_stopping(instance) {
            return Err(GateError::StaleInstance.into());
        }
        if let Some(binding) = record.provider_binding.clone() {
            self.kernel.mutate(|tx| {
                tx.set_provider_binding(
                    instance,
                    ProviderBinding {
                        tainted: true,
                        ..binding
                    },
                )
            })?;
        }
        let tool_gateway = ToolGateway::new(
            self.tool_commands.get(),
            CallerPrincipal::from_proc_claims(
                self.kernel
                    .proc_claims(instance, now_ms.saturating_add(5 * 60 * 1000))?,
            ),
        );
        drop(reservation);
        let transition = async {
            if matches!(record.state, ProcState::Waiting { .. }) {
                let (_, delta) = self.kernel.stage(|tx| {
                    tx.wake_waiting(instance, now_ms)?;
                    tx.transition(instance, ProcState::Running, now_ms)
                })?;
                self.publish(delta).await
            } else {
                self.transition(instance, ProcState::Running, now_ms).await
            }
        }
        .await;
        if let Err(error) = transition {
            self.local_outcomes.insert(
                instance,
                health::LocalOutcome {
                    session: session_id,
                    status: ProcState::Idle,
                    reconcile: true,
                },
            );
            return Err(error);
        }
        let approval = dispatch.approved_until.map(|_| ApprovalDispatchGate {
            scope: DispatchScope {
                kernel: self.kernel.clone(),
                health: self.session_health.clone(),
                workspace_fence: self.workspace_pending.clone(),
                session: session_id,
                instance,
                generation,
            },
            store: self.store.clone(),
            dispatch: dispatch.clone(),
        });
        let Some(StructuredProc::Idle(session)) = self.executions.take_driver(instance) else {
            unreachable!("checked while holding the runtime lock");
        };
        let model = session.model.clone();
        let (cancel, signal) = session
            .can_cancel_turn
            .then(|| watch::channel(false))
            .unzip();
        let live = self
            .entry_sources
            .start(instance, dispatch.id, cancel.is_some());
        let task = drivers::start_run(
            session,
            dispatch.id,
            drivers::RunInput {
                prompt: text.to_owned(),
                previous,
                fresh,
                attachments,
                cancel: signal,
                #[cfg(feature = "harnesses")]
                interactions: super::interactions::TurnInteractions::new(self, instance),
            },
            tool_gateway,
            approval,
            live.publisher(),
        );
        self.executions.insert_driver(
            instance,
            StructuredProc::Running {
                task,
                dispatch,
                live,
                model,
                cancel,
            },
        );
        Ok(())
    }

    pub(super) async fn refresh_structured(
        &mut self,
        instance: ProcInstance,
        proc: StructuredProc,
        now_ms: u64,
    ) -> Result<()> {
        let store = self.store.clone();
        match proc {
            StructuredProc::Starting {
                task,
                mut admission,
                input,
            } if task.is_finished() => {
                return match task.finish().await.and_then(|result| result) {
                    Ok((session, caps)) => {
                        admission.caps = caps;
                        let result = self
                            .complete_structured_start(instance, session, admission, input, now_ms)
                            .await;
                        if let Err(error) = &result
                            && self
                                .kernel
                                .proc(instance)
                                .is_ok_and(|row| row.state == ProcState::Starting)
                        {
                            self.abandon_structured(instance, error, now_ms).await?;
                        }
                        result
                    }
                    Err(error) => {
                        self.finish_local_outcome(instance, ProcState::Unknown, false)
                            .await?;
                        Err(error)
                    }
                };
            }
            StructuredProc::Running {
                task,
                mut dispatch,
                live,
                ..
            } if task.is_finished() => {
                let finished = task.finish().await.ok();
                let run = finished.as_ref().and_then(|(_, run)| run.as_ref());
                let (status, entries) = run.map_or((NoticeKind::Unknown, &[][..]), |run| {
                    (run.status, run.entries.as_slice())
                });
                if status != NoticeKind::Expired
                    && let Err(error) = store.maintain_dispatch(&mut dispatch).await
                {
                    self.abandon_structured(instance, &error, now_ms).await?;
                    return Err(error);
                }
                let mut record = self.kernel.proc(instance)?.clone();
                if let Some((Some(session), _)) = &finished
                    && let Some(binding) = &mut record.provider_binding
                {
                    binding.native_session_id = session.native_session_id.clone();
                }
                let binding = match store
                    .finish_dispatch(&record, &dispatch, status, entries)
                    .await
                {
                    Ok(binding) => binding,
                    Err(error) => {
                        self.abandon_structured(instance, &error, now_ms).await?;
                        return Err(error);
                    }
                };
                if let Some(binding) = binding {
                    self.kernel
                        .mutate(|tx| tx.set_provider_binding(instance, binding))?;
                }
                live.commit(entries);
                if (matches!(status, NoticeKind::Completed | NoticeKind::Expired)
                    || status == NoticeKind::Cancelled
                        && matches!(
                            record.driver,
                            DriverKind::Builtin | DriverKind::Direct { .. }
                        ))
                    && let Some((Some(session), _)) = finished
                {
                    self.executions
                        .insert_driver(instance, StructuredProc::Idle(session));
                    let pending_children: std::collections::BTreeSet<_> = self
                        .kernel
                        .processes()
                        .filter(|child| {
                            child.spawned_by == Some(instance.proc_id)
                                && !self.child_has_settled(child)
                                && self
                                    .kernel
                                    .policy(child.instance())
                                    .is_ok_and(|policy| policy.spawn_turn == Some(dispatch.id))
                        })
                        .map(|child| child.id)
                        .collect();
                    let next = if status == NoticeKind::Completed && !pending_children.is_empty() {
                        ProcState::Waiting { pending_children }
                    } else {
                        ProcState::Idle
                    };
                    if status == NoticeKind::Completed {
                        let settled = octoii_core::SettledTurn {
                            dispatch: dispatch.id,
                            notified_parent: self.mailbox_parent_messages.get(&instance)
                                == Some(dispatch.id),
                        };
                        let (_, delta) = self.kernel.stage(|tx| {
                            tx.record_settled_turn(instance, settled)?;
                            match next {
                                ProcState::Waiting { pending_children } => {
                                    tx.park_waiting(instance, pending_children, now_ms)
                                }
                                state => tx.transition(instance, state, now_ms),
                            }
                        })?;
                        if let Err(error) = self.publish(delta).await {
                            self.abandon_structured(instance, &error, now_ms).await?;
                            return Err(error);
                        }
                        self.mailbox_parent_messages.remove(&instance);
                        return Ok(());
                    }
                    return self
                        .finish_local_outcome(instance, next, false)
                        .await
                        .map(drop);
                }
                let state = match status {
                    NoticeKind::NeedsHandoff => ProcState::NeedsHandoff {
                        reason: "Provider interaction requires handoff".into(),
                    },
                    _ => ProcState::Unknown,
                };
                return self
                    .finish_local_outcome(instance, state, false)
                    .await
                    .map(drop);
            }
            StructuredProc::Running {
                task,
                mut dispatch,
                live,
                model,
                cancel,
            } => {
                if let Err(error) = store.maintain_dispatch(&mut dispatch).await {
                    drop(task);
                    self.abandon_structured(instance, &error, now_ms).await?;
                    return Err(error);
                }
                self.executions.insert_driver(
                    instance,
                    StructuredProc::Running {
                        task,
                        dispatch,
                        live,
                        model,
                        cancel,
                    },
                );
            }
            StructuredProc::Idle(session) if session.is_closed() => {
                return self
                    .finish_local_outcome(instance, ProcState::Unknown, false)
                    .await
                    .map(drop);
            }
            proc => {
                self.executions.insert_driver(instance, proc);
            }
        }
        Ok(())
    }
}
