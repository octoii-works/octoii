use octoii_protocol::{
    approval::ApprovalTicket,
    config::{CheckedConfig, ConfigDiagnostic, ConfigSnapshot},
};
use tokio::sync::OwnedSemaphorePermit;

use crate::automation::init_config::{approval::ScriptChange, check_graph, write_declarations};

use super::super::*;

impl ExecContext {
    pub(in crate::exec) async fn refresh_script_schedules(&mut self, now: u64) -> Result<()> {
        let automation = self.automation.clone();
        let Some(_reservation) = automation.try_reconcile(now) else {
            return Ok(());
        };
        let store = self.store.clone();
        let Some(approved) = store.approved_scripts().await? else {
            return Ok(());
        };
        let digest = approved.config.digest;
        automation.events.publish(ConfigSnapshot {
            approved: Some((&approved.config).into()),
        });
        if automation.applied(digest) {
            return Ok(());
        }
        let plan = self
            .script_schedule_plan(&approved.config, approved.approved_at_ms)
            .await?;
        self.apply_script_schedule_plan(plan).await?;
        automation.mark_applied(digest);
        Ok(())
    }
}

impl ProcManager {
    pub(crate) fn config_events(&self) -> crate::automation::config_events::ConfigEvents {
        self.state.automation.events.clone()
    }

    pub(in crate::exec) async fn check_script_config(
        &self,
        principal: &CallerPrincipal,
        generate: bool,
    ) -> Result<CheckedConfig> {
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        let (root, automation) = {
            let state = self.state.clone();
            (state.profile_root.join("scripts"), state.automation.clone())
        };
        let result = automation
            .workers
            .run(move || {
                let checked = check_graph(&root).map_err(host_error)?;
                if generate && root.is_dir() {
                    write_declarations(&root).map_err(host_error)?;
                }
                Ok(checked)
            })
            .await
            .map_err(host_error)
            .and_then(|checked| checked);
        if result.is_err() {
            automation
                .events
                .diagnostic(ConfigDiagnostic::InvalidCandidate);
        }
        result
    }

    pub(in crate::exec) async fn request_script_edit(
        &self,
        principal: &CallerPrincipal,
        relative: String,
        contents: Option<String>,
    ) -> Result<SyscallReply> {
        let actor = principal.proc_claims().ok_or(GateError::Unauthorized)?;
        let mut state = ExecContext::clone(&self.state);
        state
            .kernel
            .authorize(principal, Operation::RequestScriptChange, self.now())?;
        state.ensure_session_writer(actor.session)?;
        let generation = state.checkout_generation(actor.session)?;
        let root = state.profile_root.join("scripts");
        let workers = state.automation.workers.clone();
        let (action, checked) = workers
            .run(move || ScriptChange::propose(&root, relative, contents))
            .await
            .map_err(host_error)??;
        state.script_schedule_plan(&checked, self.now()).await?;
        let now = self.now();
        state
            .kernel
            .authorize(principal, Operation::RequestScriptChange, now)?;
        state.ensure_session_writer(actor.session)?;
        if state.checkout_generation(actor.session)? != generation {
            return Err(GateError::StaleWorkspace.into());
        }
        let host = state.kernel.host();
        let store = state.store.clone();
        let ticket = store
            .request_operator_approval(
                host,
                actor,
                generation,
                peer_management::PreparedChange::Script(action),
                now,
            )
            .await?;
        Err(GateError::ProcBlocked {
            ticket_id: Some(format!("{}/{}", ticket.session, hex::encode(ticket.id.0))),
        }
        .into())
    }

    pub(in crate::exec) async fn approve_script_config(
        &self,
        principal: &CallerPrincipal,
        digest: [u8; 32],
    ) -> Result<SyscallReply> {
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        let mut state = ExecContext::clone(&self.state);
        state.ensure_writer()?;
        let automation = state.automation.clone();
        let reservation = Arc::new(automation.reserve_config().await);
        let root = state.profile_root.join("scripts");
        let config = automation
            .workers
            .run(move || check_graph(&root))
            .await
            .map_err(host_error)?
            .map_err(|error| {
                automation
                    .events
                    .diagnostic(ConfigDiagnostic::InvalidCandidate);
                host_error(error)
            })?;
        if config.digest != digest {
            automation.events.diagnostic(ConfigDiagnostic::StaleReview);
            return Err(
                GateError::InvalidRequest("script graph changed after review".into()).into(),
            );
        }
        let now = self.now();
        let plan = state
            .script_schedule_plan(&config, now)
            .await
            .inspect_err(|_| {
                automation
                    .events
                    .diagnostic(ConfigDiagnostic::InvalidCandidate);
            })?;
        state
            .publish_script_config(config, now, plan, reservation)
            .await?;
        Ok(SyscallReply::Ack)
    }

    pub(in crate::exec) async fn apply_script_change(
        &self,
        change: ScriptChange,
        ticket: &ApprovalTicket,
    ) -> Result<SyscallReply> {
        let mut state = ExecContext::clone(&self.state);
        state.check_script_ticket(ticket, self.now())?;
        let automation = state.automation.clone();
        let reservation = Arc::new(automation.reserve_config().await);
        let root = state.profile_root.join("scripts");
        let verifier_root = root.clone();
        let (change, checked) = automation
            .workers
            .run(move || {
                let checked = change.verify(&verifier_root)?;
                Ok::<_, DaemonError>((change, checked))
            })
            .await
            .map_err(host_error)??;
        let now = self.now();
        let plan = state.script_schedule_plan(&checked, now).await?;
        let worker = automation.workers.reserve().await.map_err(host_error)?;
        state.verify_script_effect(ticket).await?;
        let worker_reservation = reservation.clone();
        worker
            .run(move || {
                let _reservation = worker_reservation;
                change.apply(&root)
            })
            .await
            .map_err(host_error)??;
        state.verify_script_effect(ticket).await?;
        state
            .publish_script_config(checked, now, plan, reservation)
            .await?;
        Ok(SyscallReply::Ack)
    }
}

impl ExecContext {
    fn check_script_ticket(&self, ticket: &ApprovalTicket, now: u64) -> Result<()> {
        self.ensure_writer()?;
        self.ensure_session_writer(ticket.session)?;
        if now >= ticket.expires_ms {
            return Err(GateError::Expired.into());
        }
        if self.checkout_generation(ticket.session)? != ticket.checkout_generation {
            return Err(GateError::StaleWorkspace.into());
        }
        if ticket.writer != self.kernel.host()
            || self.kernel.proc(ticket.target)?.session_id != ticket.session
            || self.kernel.is_stopping(ticket.target)
        {
            return Err(GateError::Unauthorized.into());
        }
        let requester = CallerPrincipal::from_proc_claims(
            self.kernel.proc_claims(ticket.target, ticket.expires_ms)?,
        );
        self.kernel
            .authorize(&requester, Operation::RequestScriptChange, now)?;
        Ok(())
    }
}

impl ExecContext {
    async fn verify_script_effect(&mut self, ticket: &ApprovalTicket) -> Result<()> {
        self.check_script_ticket(ticket, self.clock.now_ms())?;
        let store = self.store.clone();
        let host = self.kernel.host();
        store.check_operator_effect_fence(host, ticket).await?;
        self.check_script_ticket(ticket, self.clock.now_ms())
    }

    async fn publish_script_config(
        &mut self,
        config: CheckedConfig,
        now: u64,
        plan: schedule::ScriptSchedulePlan,
        reservation: Arc<OwnedSemaphorePermit>,
    ) -> Result<()> {
        self.ensure_writer()?;
        let digest = config.digest;
        let mut state = self.clone();
        // The store owns an accepted write even if the requesting connection goes away.
        // Keep the publication permit through acknowledgment and its observable projection.
        tokio::task::spawn_local(async move {
            let _reservation = reservation;
            let events = &state.automation.events;
            let snapshot = ConfigSnapshot {
                approved: Some((&config).into()),
            };
            state
                .store
                .approve_config(config, now)
                .await
                .inspect_err(|_| {
                    events.diagnostic(ConfigDiagnostic::PublicationFailed);
                })?;
            events.publish(snapshot);
            state
                .apply_script_schedule_plan(plan)
                .await
                .inspect_err(|_| {
                    state
                        .automation
                        .events
                        .diagnostic(ConfigDiagnostic::ReconcileFailed);
                })?;
            state.automation.mark_applied(digest);
            Ok(())
        })
        .await
        .map_err(host_error)?
    }
}

#[cfg(test)]
mod tests {
    use crate::error::DaemonError;
    use std::fs;

    use octoii_core::{AccessMode, Capability};

    use super::*;

    #[test]
    fn config_approval_waits_for_a_worker_without_holding_execution_state() {
        crate::exec::test_hub::run_native_fixture(|| async {
            let directory = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(directory.path()).await.unwrap();
            let runtime = ProcManager::open(&profile, directory.path().join("fixture.sock"), None)
                .await
                .unwrap();
            let root = directory.path().join("scripts");
            fs::write(root.join("init.ts"), "export const revision = 1;").unwrap();
            let digest = check_graph(&root).unwrap().digest;
            let workers = runtime.state.clone().automation.workers.clone();
            let mut releases = Vec::new();
            for _ in 0..2 {
                let (release, waiting) = tokio::sync::oneshot::channel::<()>();
                workers
                    .submit(move || {
                        assert!(waiting.blocking_recv().is_ok());
                    })
                    .await
                    .unwrap();
                releases.push(release);
            }
            let human = CallerPrincipal::human_root();
            let approval = runtime.call(&human, Syscall::ApproveConfig { digest });
            tokio::pin!(approval);
            tokio::select! {
                biased;
                reply = &mut approval => panic!("approval completed without a worker: {reply:?}"),
                _ = tokio::task::yield_now() => {}
            }
            assert!(matches!(
                runtime.call(&human, Syscall::SessionList).await.unwrap(),
                SyscallReply::Sessions(_)
            ));
            for release in releases {
                release.send(()).unwrap();
            }
            assert_eq!(approval.await.unwrap(), SyscallReply::Ack);
        });
    }

    #[test]
    fn config_check_requires_the_operator_and_explicit_declaration_generation() {
        crate::exec::test_hub::run_native_fixture(|| async {
            let directory = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(directory.path()).await.unwrap();
            let runtime = ProcManager::open(&profile, directory.path().join("fixture.sock"), None)
                .await
                .unwrap();
            let root = directory.path().join("scripts");
            fs::write(root.join("init.ts"),
                "await octoii.config.shortcut({chord:'mod+alt+n', action:'chrome.show_navigation'});",
            ).unwrap();
            let declarations = root.join("octoii.d.ts");
            let request = |write_declarations| Syscall::CheckConfig { write_declarations };
            for write_declarations in [false, true] {
                assert!(matches!(
                    runtime
                        .call(
                            &CallerPrincipal::host_schedule(),
                            request(write_declarations)
                        )
                        .await,
                    Err(DaemonError::Gate(GateError::Unauthorized)),
                ));
            }
            assert!(!declarations.exists());
            let human = CallerPrincipal::human_root();
            let checked = runtime.call(&human, request(false)).await.unwrap();
            assert!(!declarations.exists());
            let generated = runtime.call(&human, request(true)).await.unwrap();
            assert_eq!(checked, generated);
            assert!(
                runtime
                    .state
                    .clone()
                    .store
                    .approved_config()
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                fs::read_to_string(declarations).unwrap(),
                octoii_protocol::config::declarations(),
            );
        });
    }

    #[test]
    fn script_edits_require_exact_human_review_and_keep_the_approved_graph_on_drift() {
        crate::exec::test_hub::run_native_fixture(|| async {
            let directory = tempfile::tempdir().unwrap();
            let checkout = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(directory.path()).await.unwrap();
            let runtime = ProcManager::open(&profile, directory.path().join("sock"), None)
                .await
                .unwrap();
            let host = crate::test_profile::load_host(&profile).unwrap();
            let human = runtime.principal(RpcCredential::Host(host)).await.unwrap();
            let SyscallReply::Workspace(workspace) = runtime
                .call(
                    &human,
                    Syscall::WorkspaceRegister {
                        path: checkout.path().into(),
                        id: None,
                    },
                )
                .await
                .unwrap()
            else {
                panic!("missing Workspace")
            };
            let SyscallReply::Session(session) = runtime
                .call(
                    &human,
                    Syscall::SessionCreate {
                        workspace: workspace.id,
                        title: "Review extension".into(),
                    },
                )
                .await
                .unwrap()
            else {
                panic!("missing Session")
            };
            let root = directory.path().join("scripts");
            let source_path = root.join("init.ts");
            let mut previous = "export const revision = 1;\n";
            fs::write(&source_path, previous).unwrap();
            let digest = check_graph(&root).unwrap().digest;
            runtime
                .call(&human, Syscall::ApproveConfig { digest })
                .await
                .unwrap();
            fs::write(&source_path, concat!(
                "await octoii.config.schedule({id: 'invalid', session: '00000000000000000000000000000000', ",
                "title: 'Reminder', trigger: {Once: {at_ms: 1000}}, target: {Notify: {title: 'Time', body: ''}}});"
            )).unwrap();
            let invalid = check_graph(&root).unwrap().digest;
            assert!(
                runtime
                    .call(&human, Syscall::ApproveConfig { digest: invalid })
                    .await
                    .is_err()
            );
            assert_eq!(
                runtime
                    .state
                    .clone()
                    .store
                    .approved_config()
                    .await
                    .unwrap()
                    .unwrap()
                    .digest,
                digest
            );
            fs::write(&source_path, previous).unwrap();

            for (access_mode, contents) in [
                (AccessMode::Auto, "export const revision = 2;\n"),
                (AccessMode::Full, "export const revision = 3;\n"),
            ] {
                let agent = {
                    let mut state = ExecContext::clone(&runtime.state);
                    let now = runtime.now();
                    let (actor, delta) = state
                        .kernel
                        .stage(|next| {
                            let admission = DriverAdmission::native_pty();
                            let actor = next
                                .begin_execution(
                                    &human,
                                    ExecutorEntrance::Spawn(session.id),
                                    SpawnRequest {
                                        driver: DriverKind::Builtin,
                                        kind: ProcKind::Agent,
                                        access_mode,
                                        granted_caps: [Capability::RequestScriptChange]
                                            .into_iter()
                                            .collect(),
                                        ..Default::default()
                                    },
                                    admission,
                                    ProcId(rand::random()),
                                    now,
                                )
                                .unwrap()
                                .instance;
                            next.complete_start(actor, admission, now).unwrap();
                            next.transition(actor, ProcState::Idle, now).unwrap();
                            Ok(actor)
                        })
                        .unwrap();
                    state.publish(delta).await.unwrap();
                    let token = ProcToken::from_bytes(rand::random());
                    let claims = state.kernel.proc_claims(actor, now + 60_000).unwrap();
                    state.bearers.insert(crate::exec::digest(&token), claims);
                    drop(state);
                    runtime.principal(RpcCredential::Proc(token)).await.unwrap()
                };
                let Err(DaemonError::Gate(GateError::ProcBlocked {
                    ticket_id: Some(ticket),
                })) = runtime
                    .call(
                        &agent,
                        Syscall::ScriptEdit {
                            path: "init.ts".into(),
                            contents: Some(contents.into()),
                        },
                    )
                    .await
                else {
                    panic!("extension edit escaped review")
                };
                assert_eq!(fs::read_to_string(&source_path).unwrap(), previous);
                let SyscallReply::ScriptApprovalReview(review) = runtime
                    .call(
                        &human,
                        Syscall::ReviewApproval {
                            ticket: ticket.clone(),
                        },
                    )
                    .await
                    .unwrap()
                else {
                    panic!("missing script review")
                };
                assert!(review.text.contains(&format!("-{}", previous.trim_end())));
                assert!(review.text.contains(&format!("+{}", contents.trim_end())));
                let decide = |review_digest| Syscall::DecideApproval {
                    ticket: ticket.clone(),
                    approved: true,
                    review_digest,
                };
                let digest = review.ticket.review_digest();
                assert!(matches!(
                    runtime.call(&agent, decide(digest)).await,
                    Err(DaemonError::Gate(GateError::Unauthorized))
                ));
                let mut tampered = digest;
                tampered[0] ^= 1;
                assert!(matches!(
                    runtime.call(&human, decide(tampered)).await,
                    Err(DaemonError::Gate(GateError::Unauthorized))
                ));
                if access_mode == AccessMode::Auto {
                    assert_eq!(
                        runtime.call(&human, decide(digest)).await.unwrap(),
                        SyscallReply::Ack
                    );
                    previous = contents;
                } else {
                    let expected = check_graph(&root).unwrap().digest;
                    fs::write(root.join("unrelated.ts"), "export const drift = true;\n").unwrap();
                    assert!(matches!(
                        runtime.call(&human, decide(digest)).await,
                        Err(DaemonError::Gate(GateError::InvalidRequest(_)))
                    ));
                    assert_eq!(
                        runtime
                            .state
                            .clone()
                            .store
                            .approved_config()
                            .await
                            .unwrap()
                            .unwrap()
                            .digest,
                        expected
                    );
                }
                assert_eq!(fs::read_to_string(&source_path).unwrap(), previous);
                assert!(matches!(
                    runtime.call(&human, decide(digest)).await,
                    Err(DaemonError::Gate(GateError::AlreadyExists))
                ));
            }
        });
    }
}
