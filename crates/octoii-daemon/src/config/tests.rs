use std::{fs, path::PathBuf, rc::Rc};

use octoii_core::{
    AccessMode, CallerPrincipal, Capability, DriverAdmission, DriverKind, GateError, ProcBudget,
    ProcKind, SessionId, SpawnRequest, WorkspaceId,
};
use octoii_protocol::{
    config_rpc::{ConfigRequest, ConfigSnapshot},
    syscall::{Syscall, SyscallReply},
};

use crate::{
    LocalProfile,
    error::DaemonError,
    exec::{ExecContext, ProcManager, Result},
    test_support::hub::run_native_fixture,
};

const ACTIONS: &str = r#"{
    "version": 1,
    "mcp": {
        "fixture": {
            "transport": "stdio",
            "command": "/bin/true",
            "env": {"FIXTURE_TOKEN": "secret-ref:fixture"}
        }
    },
    "triggers": [{
        "id": "fixture",
        "on": "interval:60s",
        "proc": {"kind":"command","program":"/bin/true"}
    }],
    "policy": {"max_access_mode":"read_only","max_concurrent_children":1}
}"#;

struct Fixture {
    _directory: tempfile::TempDir,
    _checkout: tempfile::TempDir,
    profile: LocalProfile,
    runtime: Rc<ProcManager>,
    workspace: WorkspaceId,
    session: SessionId,
    repo: PathBuf,
}

impl Fixture {
    async fn open(profile_source: Option<&str>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        if let Some(config) = profile_source {
            fs::write(directory.path().join("octoii.jsonc"), config).unwrap();
        }
        let runtime = Rc::new(
            ProcManager::open(&profile, directory.path().join("config.sock"), None)
                .await
                .unwrap(),
        );
        let SyscallReply::Workspace(workspace) = human(
            &runtime,
            Syscall::WorkspaceRegister {
                path: checkout.path().into(),
                id: None,
            },
        )
        .await
        .unwrap() else {
            panic!("expected registered workspace")
        };
        let SyscallReply::Session(session) = human(
            &runtime,
            Syscall::SessionCreate {
                workspace: workspace.id,
                title: "Policy fixture".into(),
            },
        )
        .await
        .unwrap() else {
            panic!("expected Session")
        };
        let dot = checkout.path().join(".octoii");
        fs::create_dir(&dot).unwrap();
        Self {
            _directory: directory,
            _checkout: checkout,
            profile,
            runtime,
            workspace: workspace.id,
            session: session.id,
            repo: dot.join("octoii.jsonc"),
        }
    }

    async fn config(&self, request: ConfigRequest) -> Result<ConfigSnapshot> {
        let SyscallReply::Config(snapshot) = human(&self.runtime, Syscall::Config(request)).await?
        else {
            panic!("expected configuration result")
        };
        Ok(*snapshot)
    }

    fn scope(&self) -> Option<WorkspaceId> {
        Some(self.workspace)
    }

    fn spawn(&self, spec: SpawnRequest) -> Syscall {
        Syscall::Spawn {
            session: self.session,
            spec,
        }
    }
}

async fn human(runtime: &ProcManager, call: Syscall) -> Result<SyscallReply> {
    runtime.call(&CallerPrincipal::human_root(), call).await
}

#[test]
fn synced_home_config_is_overlaid_before_workspace_review() {
    use serde_json::{Value, json};

    run_native_fixture(|| async {
        let fixture = Fixture::open(None).await;
        let profile = fixture._directory.path();
        fs::create_dir(profile.join("home")).unwrap();
        let server = |command: &str| json!({"transport":"stdio", "command":command});
        let trigger = |interval: &str| json!({"id":"common","on":interval,"proc":{"kind":"command","program":"/bin/true"}});
        fs::write(
            profile.join("home/octoii.jsonc"),
            json!({
                "version":1, "mcp":{"common":server("/bin/echo"),"shared":server("/bin/false")},
                "triggers":[trigger("interval:60s")],
                "policy":{"max_access_mode":"ask", "deny_tools":[{"tool":"proc.read"}]}
            })
            .to_string(),
        )
        .unwrap();
        let local = json!({
            "version":1, "mcp":{"common":server("/bin/true")}, "triggers":[trigger("interval:120s")],
            "policy":{"max_access_mode":"read_only", "deny_tools":[{"tool":"proc.spawn"}]}
        });
        fs::write(profile.join("octoii.jsonc"), local.to_string()).unwrap();
        fixture
            .config(ConfigRequest::Reload { workspace: None })
            .await
            .unwrap();
        fs::write(
            &fixture.repo,
            json!({"version":1,"mcp":{"common":server("/bin/pwd")}}).to_string(),
        )
        .unwrap();
        let checked = fixture
            .config(ConfigRequest::Check {
                workspace: fixture.scope(),
            })
            .await
            .unwrap();
        let effective: Value = serde_json::from_str(&checked.effective_json).unwrap();
        let pending: Value =
            serde_json::from_str(&checked.pending.unwrap().candidate_json).unwrap();
        assert_eq!(effective["mcp"]["common"]["command"], "/bin/true");
        assert_eq!(effective["mcp"]["shared"]["command"], "/bin/false");
        assert_eq!(pending["mcp"]["common"]["command"], "/bin/pwd");
        assert_eq!(effective["triggers"][0]["on"], "interval:120000ms");
        assert_eq!(effective["policy"]["max_access_mode"], "read_only");
        let denies = effective["policy"]["deny_tools"].as_array().unwrap();
        assert!(denies.iter().any(|rule| rule["tool"] == "proc.read"));
        assert!(denies.iter().any(|rule| rule["tool"] == "proc.spawn"));
        let mut wider = local;
        wider["policy"]["max_access_mode"] = json!("full");
        fs::write(profile.join("octoii.jsonc"), wider.to_string()).unwrap();
        assert!(
            fixture
                .config(ConfigRequest::Check { workspace: None })
                .await
                .is_err()
        );
        fixture.runtime.shutdown_store().await.unwrap();
    });
}

#[test]
fn concurrent_profile_reloads_publish_the_same_checked_snapshot() {
    run_native_fixture(|| async {
        let fixture = Fixture::open(None).await;
        let config = &fixture.runtime.state.config;
        let (poll, explicit) = tokio::join!(config.reload_profile(), config.reload_profile());
        assert_eq!(poll.unwrap(), explicit.unwrap());
        fixture.runtime.shutdown_store().await.unwrap();
    });
}

fn command(path: &str, access_mode: AccessMode) -> SpawnRequest {
    SpawnRequest {
        program: path.into(),
        kind: ProcKind::Command,
        access_mode,
        ..Default::default()
    }
}

#[test]
fn workspace_review_is_exact_durable_and_defaults_to_pending() {
    run_native_fixture(|| async {
        let fixture = Fixture::open(None).await;
        fs::write(&fixture.repo, ACTIONS).unwrap();
        let checked = fixture
            .config(ConfigRequest::Check {
                workspace: fixture.scope(),
            })
            .await
            .unwrap();
        let review = checked.pending.as_ref().unwrap();
        assert!(review.candidate_json.contains("/bin/true"));
        assert!(review.candidate_json.contains("secret-ref:fixture"));
        assert!(!checked.effective_json.contains("/bin/true"));
        assert!(checked.effective_json.contains("\"read_only\""));
        let state = &fixture.runtime.state;
        let scope = state.kernel.workspace(fixture.workspace).unwrap();
        let pending_actions = state
            .config
            .active_actions(&state.kernel, &state.store, Some(&scope))
            .await
            .unwrap();
        assert!(pending_actions.mcp.is_empty());
        assert!(pending_actions.triggers.is_empty());
        assert!(
            fixture
                .runtime
                .state
                .config
                .last_diagnostic(fixture.scope())
                .is_none()
        );
        let mut observed = fixture.runtime.state.config.subscribe();
        assert!(observed.try_recv().is_err());
        let pending = fixture
            .config(ConfigRequest::Reload {
                workspace: fixture.scope(),
            })
            .await
            .unwrap();
        assert_eq!(checked, pending);
        assert!(observed.try_recv().unwrap().is_for(fixture.scope()));

        fs::write(
            &fixture.repo,
            format!("// content changed after review\n{ACTIONS}"),
        )
        .unwrap();
        let stale = fixture
            .config(ConfigRequest::ApproveWorkspace {
                workspace: fixture.workspace,
                digest: review.digest,
            })
            .await;
        assert!(matches!(
            stale,
            Err(DaemonError::Gate(GateError::InvalidRequest(_)))
        ));
        assert!(
            fixture
                .runtime
                .store
                .workspace_config_approval(fixture.workspace)
                .await
                .unwrap()
                .is_none()
        );
        let checked = fixture
            .config(ConfigRequest::Check {
                workspace: fixture.scope(),
            })
            .await
            .unwrap();
        let latest = checked.pending.unwrap().digest;
        assert_ne!(latest, review.digest);
        let approved = fixture
            .config(ConfigRequest::ApproveWorkspace {
                workspace: fixture.workspace,
                digest: latest,
            })
            .await
            .unwrap();
        assert!(approved.pending.is_none());
        assert!(approved.effective_json.contains("/bin/true"));
        let active = state
            .config
            .active_actions(&state.kernel, &state.store, Some(&scope))
            .await
            .unwrap();
        assert_ne!(pending_actions.digest, active.digest);
        assert_eq!(
            active.mcp.values().next().unwrap().origin,
            super::ActionOrigin::Workspace
        );
        assert_eq!(active.triggers[0].origin, super::ActionOrigin::Workspace);
        fixture.runtime.shutdown_store().await.unwrap();
        let reopened = ProcManager::open(
            &fixture.profile,
            fixture.profile.directory().join("reopened.sock"),
            None,
        )
        .await
        .unwrap();
        let SyscallReply::Config(reloaded) = human(
            &reopened,
            Syscall::Config(ConfigRequest::Get {
                workspace: fixture.scope(),
            }),
        )
        .await
        .unwrap() else {
            panic!("expected read configuration")
        };
        assert_eq!(*reloaded, approved);

        fs::write(&fixture.repo, "{ unreadable candidate").unwrap();
        let SyscallReply::Config(safe) = human(
            &reopened,
            Syscall::Config(ConfigRequest::Get {
                workspace: fixture.scope(),
            }),
        )
        .await
        .unwrap() else {
            panic!("expected last checked non-activated projection")
        };
        assert!(!safe.effective_json.contains("/bin/true"));
        assert!(safe.effective_json.contains("read_only"));

        let destination = tempfile::tempdir().unwrap();
        let dot = destination.path().join(".octoii");
        fs::create_dir(&dot).unwrap();
        fs::write(
            dot.join("octoii.jsonc"),
            format!("// content changed after review\n{ACTIONS}"),
        )
        .unwrap();
        let SyscallReply::Workspace(moved) = human(
            &reopened,
            Syscall::WorkspaceRelocate {
                workspace: fixture.workspace,
                destination: destination.path().to_owned(),
            },
        )
        .await
        .unwrap() else {
            panic!("expected relocated Workspace")
        };
        let SyscallReply::Config(pending) = human(
            &reopened,
            Syscall::Config(ConfigRequest::Reload {
                workspace: fixture.scope(),
            }),
        )
        .await
        .unwrap() else {
            panic!("expected relocated configuration review")
        };
        assert_eq!(moved.id, fixture.workspace);
        assert_ne!(pending.pending.unwrap().digest, latest);
        assert!(!pending.effective_json.contains("/bin/true"));

        reopened.shutdown_store().await.unwrap();
    });
}

#[test]
fn removed_shortcuts_invalidate_workspace_actions_and_require_fresh_review() {
    run_native_fixture(|| async {
        let fixture = Fixture::open(None).await;
        let workspace = fixture.scope();
        fs::write(&fixture.repo, ACTIONS).unwrap();
        let checked = fixture
            .config(ConfigRequest::Check { workspace })
            .await
            .unwrap();
        let digest = checked.pending.as_ref().unwrap().digest;
        let approved = fixture
            .config(ConfigRequest::ApproveWorkspace {
                workspace: fixture.workspace,
                digest,
            })
            .await
            .unwrap();
        assert!(approved.pending.is_none());
        assert!(approved.effective_json.contains("/bin/true"));

        let edited = format!("// Updated workspace declaration\n{ACTIONS}");
        let retired = edited.replacen('{', r#"{"shortcuts":[],"#, 1);
        fs::write(&fixture.repo, &retired).unwrap();
        assert!(matches!(
            fixture.config(ConfigRequest::Check { workspace }).await,
            Err(DaemonError::Gate(GateError::InvalidRequest(_)))
        ));
        assert!(matches!(
            fixture
                .config(ConfigRequest::ApproveWorkspace {
                    workspace: fixture.workspace,
                    digest
                })
                .await,
            Err(DaemonError::Gate(GateError::InvalidRequest(_)))
        ));
        let projection = fixture
            .config(ConfigRequest::Get { workspace })
            .await
            .unwrap();
        assert!(!projection.effective_json.contains("/bin/true"));
        assert!(projection.effective_json.contains("read_only"));
        let state = &fixture.runtime.state;
        let scope = state.kernel.workspace(fixture.workspace).unwrap();
        assert!(
            state
                .config
                .active_actions(&state.kernel, &state.store, Some(&scope))
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&fixture.repo).unwrap(), retired);

        fs::write(&fixture.repo, &edited).unwrap();
        let fresh = fixture
            .config(ConfigRequest::Reload { workspace })
            .await
            .unwrap();
        let review = fresh.pending.as_ref().unwrap();
        assert_ne!(review.digest, digest);
        assert!(!fresh.effective_json.contains("/bin/true"));
        assert!(review.candidate_json.contains("/bin/true"));
        assert_eq!(
            fixture
                .runtime
                .store
                .workspace_config_approval(fixture.workspace)
                .await
                .unwrap()
                .unwrap()
                .digest,
            digest
        );
    });
}

#[test]
fn escaped_and_escalating_candidates_cannot_replace_last_known_good() {
    run_native_fixture(|| async {
        let fixture = Fixture::open(Some(
            r#"{"version":1,"policy":{
            "max_access_mode":"auto","max_concurrent_children":2
        }}"#,
        ))
        .await;
        fs::write(&fixture.repo, ACTIONS).unwrap();
        let last = fixture
            .config(ConfigRequest::Reload {
                workspace: fixture.scope(),
            })
            .await
            .unwrap();

        for rejected in [
            r#"{"version":1,"policy":{"max_access_mode":"full"}}"#,
            r#"{"version":1,"policy":{"max_concurrent_children":3}}"#,
            r#"{"version":1,"mcp":{"fixture":{"transport":"stdio","command":"/bin/true","env":{"FIXTURE_TOKEN":"supplied-secret-phrase"}}}}"#,
        ] {
            fs::write(&fixture.repo, rejected).unwrap();
            assert!(
                fixture
                    .config(ConfigRequest::Reload {
                        workspace: fixture.scope()
                    })
                    .await
                    .is_err()
            );
            let event = fixture
                .runtime
                .state
                .config
                .last_diagnostic(fixture.scope())
                .unwrap();
            assert!(!format!("{event:?}").contains("supplied-secret-phrase"));
            assert_eq!(
                fixture
                    .config(ConfigRequest::Get {
                        workspace: fixture.scope()
                    })
                    .await
                    .unwrap(),
                last
            );
        }
        let outside = fixture.profile.directory().join("outside.jsonc");
        fs::write(&outside, r#"{"version":1}"#).unwrap();
        fs::remove_file(&fixture.repo).unwrap();
        std::os::unix::fs::symlink(outside, &fixture.repo).unwrap();
        assert!(
            fixture
                .config(ConfigRequest::Reload {
                    workspace: fixture.scope()
                })
                .await
                .is_err()
        );
        assert_eq!(
            fixture
                .config(ConfigRequest::Get {
                    workspace: fixture.scope()
                })
                .await
                .unwrap(),
            last
        );

        fs::write(
            fixture.profile.directory().join("octoii.jsonc"),
            r#"{
            "version":1,"policy":{"max_access_mode":"read_only"}
        }"#,
        )
        .unwrap();
        fixture
            .config(ConfigRequest::Reload { workspace: None })
            .await
            .unwrap();
        assert!(
            fixture
                .config(ConfigRequest::Get {
                    workspace: fixture.scope()
                })
                .await
                .is_err()
        );
        assert!(matches!(
            human(
                &fixture.runtime,
                fixture.spawn(command("/bin/true", AccessMode::Full))
            )
            .await,
            Err(DaemonError::Gate(GateError::AccessEscalation))
        ));
    });
}

#[test]
fn invalid_startup_policy_fails_closed_and_direct_spawn_checks_paths_and_approval() {
    run_native_fixture(|| async {
        let fixture = Fixture::open(Some("{ broken")).await;
        assert!(
            human(
                &fixture.runtime,
                fixture.spawn(command("/bin/true", AccessMode::Ask))
            )
            .await
            .is_err()
        );
        fs::write(
            fixture.profile.directory().join("octoii.jsonc"),
            r#"{
            "version":1,
            "policy":{
                "deny_tools":[{"tool":"proc.spawn","path_glob":"**/.env"}],
                "require_approval":[{"tool":"proc.spawn"}]
            }
        }"#,
        )
        .unwrap();
        fixture
            .config(ConfigRequest::Reload { workspace: None })
            .await
            .unwrap();
        let mut denied = command("/bin/true", AccessMode::Ask);
        denied.args = vec!["--input=folder/../.env".into()];
        assert!(matches!(
            human(&fixture.runtime, fixture.spawn(denied)).await,
            Err(DaemonError::Gate(GateError::Unauthorized))
        ));
        assert!(
            matches!(human(&fixture.runtime, fixture.spawn(command("/bin/true", AccessMode::Ask))).await,
            Err(DaemonError::Gate(GateError::PolicyApprovalRequired { tool })) if tool == "proc.spawn")
        );
        assert!(fixture.runtime.kernel.processes().next().is_none());
    });
}

#[test]
fn tighter_child_policy_limits_existing_parents_and_cannot_be_raced() {
    run_native_fixture(|| async {
        let fixture = Fixture::open(None).await;
        let SyscallReply::Spawned(parent) = human(
            &fixture.runtime,
            fixture.spawn(SpawnRequest {
                driver: DriverKind::Builtin,
                kind: ProcKind::Agent,
                access_mode: AccessMode::Auto,
                budget: Some(ProcBudget {
                    max_concurrent_children: 5,
                    ..Default::default()
                }),
                granted_caps: [Capability::Spawn].into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap() else {
            panic!("expected parent Proc")
        };
        let instance = parent.instance();
        let now = fixture.runtime.now();
        let mut state = ExecContext::clone(&fixture.runtime.state);
        let (_, staged) = state
            .kernel
            .stage(|tx| {
                tx.complete_start(instance, DriverAdmission::native_pty(), now)?;
                Ok(())
            })
            .unwrap();
        state.publish(staged).await.unwrap();
        let claims = state.kernel.proc_claims(instance, now + 60_000).unwrap();
        let principal = CallerPrincipal::from_proc_claims(claims);
        assert!(matches!(
            fixture
                .runtime
                .call(
                    &principal,
                    Syscall::Config(ConfigRequest::Get {
                        workspace: fixture.scope()
                    })
                )
                .await,
            Err(DaemonError::Unauthorized)
        ));
        fs::write(
            &fixture.repo,
            r#"{"version":1,"policy":{"max_concurrent_children":1}}"#,
        )
        .unwrap();
        fixture
            .config(ConfigRequest::Reload {
                workspace: fixture.scope(),
            })
            .await
            .unwrap();
        let child = || {
            fixture.spawn(SpawnRequest {
                driver: DriverKind::Builtin,
                kind: ProcKind::Agent,
                ..Default::default()
            })
        };
        let (left, right) = tokio::join!(
            fixture.runtime.call(&principal, child()),
            fixture.runtime.call(&principal, child())
        );
        assert_eq!(
            [left.is_ok(), right.is_ok()]
                .into_iter()
                .filter(|ok| *ok)
                .count(),
            1
        );
        assert!(matches!(
            fixture.runtime.call(&principal, child()).await,
            Err(DaemonError::Gate(GateError::ChildQuotaExceeded {
                active: 1,
                limit: 1,
                ..
            }))
        ));
        assert_eq!(
            fixture
                .runtime
                .kernel
                .processes()
                .filter(|proc| proc.spawned_by == Some(parent.id))
                .count(),
            1
        );
        fs::write(
            &fixture.repo,
            r#"{"version":1,"policy":{"require_approval":[{"tool":"proc.read"}]}}"#,
        )
        .unwrap();
        fixture
            .config(ConfigRequest::Reload {
                workspace: fixture.scope(),
            })
            .await
            .unwrap();
        let commands = fixture.runtime.start_tool_commands().await.unwrap();
        let target = serde_json::json!({"Exact": instance});
        let code = format!(
            "await tools.proc.spawn({{brief:{{text:'Review this workspace'}}}}); await tools.proc.read({{target:{target}}}); return 'approved-resume';"
        );
        let SyscallReply::ToolValue { json } = fixture
            .runtime
            .call(&principal, Syscall::ExecuteProc { code })
            .await
            .unwrap()
        else {
            panic!("expected CodeMode outcome");
        };
        let suspended: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(suspended["status"], "suspended");
        let ticket = suspended["tickets"][0].as_str().unwrap();
        let journal = fixture
            .runtime
            .store
            .code_mode_journal(fixture.session, parent.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(journal.batches.len(), 1);
        assert_eq!(journal.batches[0].calls[0].function, "proc.spawn");
        let children = || {
            fixture
                .runtime
                .kernel
                .processes()
                .filter(|proc| proc.spawned_by == Some(parent.id))
                .count()
        };
        assert_eq!(children(), 2);
        let SyscallReply::ApprovalReview(review) = human(
            &fixture.runtime,
            Syscall::ReviewApproval {
                ticket: ticket.into(),
            },
        )
        .await
        .unwrap() else {
            panic!("expected an exact approval ticket");
        };
        assert!(review.text.contains("proc.read"));
        assert!(matches!(
            fixture
                .runtime
                .call(
                    &principal,
                    Syscall::DecideApproval {
                        ticket: ticket.into(),
                        approved: true,
                        review_digest: review.ticket.review_digest(),
                    },
                )
                .await,
            Err(DaemonError::Gate(GateError::Unauthorized))
        ));
        assert!(
            fixture
                .runtime
                .store
                .code_mode_journal(fixture.session, parent.id)
                .await
                .unwrap()
                .is_some()
        );

        assert!(matches!(
            human(
                &fixture.runtime,
                Syscall::DecideApproval {
                    ticket: ticket.into(),
                    approved: true,
                    review_digest: review.ticket.review_digest(),
                }
            )
            .await
            .unwrap(),
            SyscallReply::Ack
        ));
        assert_eq!(children(), 2);
        assert!(
            fixture
                .runtime
                .store
                .code_mode_journal(fixture.session, parent.id)
                .await
                .unwrap()
                .is_none()
        );
        let record = fixture.runtime.kernel.proc(instance).unwrap();
        let entries = fixture.runtime.store.entries(&record, None).await.unwrap();
        assert!(entries.entries.iter().any(|(_, entry)| matches!(&entry.body,
            octoii_core::EntryBody::Action(octoii_core::ProcAction::ToolCall { summary: Some(summary), .. })
                if summary.contains("approved-resume"))));

        let code = format!(
            "try {{ await tools.proc.read({{target:{target}}}); }} catch (error) {{ return [error.name, error.status, error.effect_id]; }} return 'unexpected-redispatch';"
        );
        let SyscallReply::ToolValue { json } = fixture
            .runtime
            .call(&principal, Syscall::ExecuteProc { code })
            .await
            .unwrap()
        else {
            panic!("expected CodeMode outcome");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap()["status"],
            "suspended"
        );
        let journal = fixture
            .runtime
            .store
            .code_mode_journal(fixture.session, parent.id)
            .await
            .unwrap()
            .unwrap();
        let effect = hex::encode(journal.effect_id(journal.waiting[0].call.id).0);
        let mut interrupted = journal.clone();
        interrupted.waiting[0].state = crate::store::codemode::IntentState::InFlight;
        fixture
            .runtime
            .store
            .put_code_mode(Some(journal), interrupted)
            .await
            .unwrap();
        commands.close().await.unwrap();
        fixture.runtime.shutdown_store().await.unwrap();
        let restarted = ProcManager::open(
            &fixture.profile,
            fixture.profile.directory().join("restart.sock"),
            None,
        )
        .await
        .unwrap();
        restarted
            .code_mode_decided(fixture.session, instance)
            .await
            .unwrap();
        assert!(
            restarted
                .store
                .code_mode_journal(fixture.session, parent.id)
                .await
                .unwrap()
                .is_none()
        );
        let record = restarted.kernel.proc(instance).unwrap();
        let entries = restarted.store.entries(&record, None).await.unwrap();
        assert!(entries.entries.iter().any(|(_, entry)| matches!(&entry.body,
            octoii_core::EntryBody::Action(octoii_core::ProcAction::ToolCall { summary: Some(summary), .. })
                if summary.contains("ToolError") && summary.contains("unknown") && summary.contains(&effect))));
        restarted.shutdown_store().await.unwrap();
    });
}
