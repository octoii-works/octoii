//! Structured driver admission, context and dispatch reservations.
use super::{attachments::RunAttachments, *};
use crate::automation::schedule::ScheduledInputMode;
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
            self.entry_sources.publish_checkpoint(instance);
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
        self.start_queued_run(
            instance,
            text,
            now_ms,
            None,
            ScheduledInputMode::Plain { fresh },
        )
        .await
    }

    pub(super) async fn start_queued_run(
        &mut self,
        instance: ProcInstance,
        text: &str,
        now_ms: u64,
        delivery: Option<&octoii_storage::OutboxMessage>,
        mode: ScheduledInputMode,
    ) -> Result<()> {
        self.start_run(instance, text, now_ms, delivery, mode, None)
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
            ScheduledInputMode::Plain { fresh: false },
            Some(attachments),
        )
        .await
    }

    async fn start_run(
        &mut self,
        instance: ProcInstance,
        text: &str,
        now_ms: u64,
        delivery: Option<&octoii_storage::OutboxMessage>,
        mode: ScheduledInputMode,
        attachments: Option<Arc<RunAttachments>>,
    ) -> Result<()> {
        let fresh = matches!(mode, ScheduledInputMode::Plain { fresh: true });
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
        if matches!(record.state, ProcState::Waiting { .. }) {
            return Err(GateError::InvalidTransition.into());
        }
        let workspace = self.policy_workspace(record.session_id)?;
        self.ensure_policy_workspace(&workspace).await?;
        self.workspace_policy(&workspace)?
            .check_tool("proc.send", &[])?;
        if self.kernel.proc(instance)? != record {
            return Err(GateError::StaleInstance.into());
        }

        if fresh
            && (record.spawned_by.is_none()
                || record.state != ProcState::Idle
                || delivery.is_some())
        {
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
            self.entry_sources.publish_checkpoint(instance);
        }
        let record = self.kernel.proc(instance)?;
        let previous = if !fresh && record.driver == DriverKind::Builtin {
            store.builtin_context(&record).await?
        } else {
            None
        };
        let artifact_bytes = attachments
            .as_deref()
            .map_or_else(Vec::new, RunAttachments::artifact_bytes);
        if self.kernel.proc(instance)? != record || self.kernel.is_stopping(instance) {
            return Err(GateError::StaleInstance.into());
        }
        let dispatch = match store
            .reserve_dispatch(&record, text, delivery, generation, &artifact_bytes)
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
        if matches!(mode, ScheduledInputMode::Declared)
            && let Err(error) = self
                .recheck_declared_prompt(session_id, instance, dispatch.id)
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
        if let Err(error) = self.transition(instance, ProcState::Running, now_ms).await {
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
}
