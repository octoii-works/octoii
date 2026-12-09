use octoii_protocol::{
    approval::ApprovalTicket,
    config_rpc::WorkspaceConfigReview,
    settings::{ModelProfile, ProviderSettings},
};

use super::*;

/// Stable addresses for fixture-driven inspection and tests.
pub struct DemoIds;

impl DemoIds {
    pub const STUDIO: HostId = HostId([1; 32]);
    pub const VPS: HostId = HostId([2; 32]);
    pub const APP: WorkspaceId = WorkspaceId([3; 16]);
    pub const INFRA: WorkspaceId = WorkspaceId([4; 16]);
    pub const WORKING: SessionId = SessionId([11; 16]);
    pub const APPROVAL: SessionId = SessionId([12; 16]);
    pub const QUESTION: SessionId = SessionId([13; 16]);
    pub const SECRET: SessionId = SessionId([14; 16]);
    pub const DELIVERY: SessionId = SessionId([15; 16]);
    pub const TERMINAL: SessionId = SessionId([16; 16]);
    pub const IDLE: SessionId = SessionId([17; 16]);

    pub const MAIN_PROC: ProcInstance = instance(21);
    pub const CHILD_PROC: ProcInstance = instance(22);
    pub const APPROVAL_PROC: ProcInstance = instance(23);
    pub const QUESTION_PROC: ProcInstance = instance(24);
    pub const SECRET_PROC: ProcInstance = instance(25);
    pub const WORKTREE_PROC: ProcInstance = instance(26);
    pub const PTY_PROC: ProcInstance = instance(27);
    pub const TURN: DispatchId = DispatchId([50; 16]);
}

const fn instance(id: u8) -> ProcInstance {
    ProcInstance {
        proc_id: ProcId([id; 16]),
        instance_gen: 1,
    }
}

const PATCH: &str = "diff --git a/app.rs b/app.rs\n--- a/app.rs\n+++ b/app.rs\n@@ -1,2 +1,3 @@\n fn main() {\n-    start();\n+    check();\n+    start();\n";

const RICH_WORKING_MARKDOWN: &str = "\
## Launch Sequence Audit

The launch path is now isolated behind a pure `BootConfig` boundary so cold-start checks run deterministically without spawning a live socket or touching the system keychain.

### Key Improvements

1. **Separated config validation** from daemon transport startup in `crates/octoii-host/src/boot.rs`.
2. **Removed ambient clock reads** — boot timestamps now flow through the injected `Clock` trait.

```rust
pub async fn prepare_launch(cfg: &BootConfig, clock: &dyn Clock) -> Result<LaunchLease, BootError> {
    cfg.validate()?;
    let started_at = clock.now_ms();
    let lease = cfg.backend.acquire_writer_lease(started_at).await?;
    Ok(LaunchLease { lease, started_at })
}
```

| Stage | Before | After | Status |
| :--- | ---: | ---: | :--- |
| Config decode | 18.4 ms | 2.1 ms | Verified |
| Lease handshake | 64.0 ms | 19.3 ms | Verified |
| First timeline frame | 112.5 ms | 38.0 ms | Checking |

> **Note:** Keychain prompts remain strictly opt-in on macOS and are skipped automatically when `--fixture` or an isolated `--data-dir` profile is active.

### Remaining Checks

- Confirm `Verifier` approves the staging manifest diff before merging.
- Re-run `cargo test -p octoii-host --locked` under `--all-features`.";

const RICH_DELIVERY_MARKDOWN: &str = "\
## Startup Pre-Flight Check Added

Added a fast `check()` guard right before `start()` in `app.rs` so invalid profiles fail closed before allocating background workers.

### Summary of Changes

- Guarded `main()` entry with `check()` prior to `start()`.
- Preserved zero-allocation happy path when workspace policy is already verified.
- Verified with unit & integration tests (`+2 −1` in `app.rs`).

```sh
cargo test -p octoii-host -p octoii-ui --locked
```

> Ready to review and apply whenever you want to merge the worktree patch.";

pub(super) fn populate(fixture: &FixtureBackend) {
    let mut state = fixture.0.state.lock().expect("fixture state");
    state.view.local_host = Some(DemoIds::STUDIO);
    state.view.connectivity = ConnectivityState::Live;
    for (id, name, os) in [
        (DemoIds::STUDIO, "Studio", "macos"),
        (DemoIds::VPS, "staging-vps", "linux"),
    ] {
        state.view.hosts.insert(
            id,
            HostProfile {
                host_id: id,
                name: name.into(),
                os: os.into(),
                arch: "aarch64".into(),
                tags: vec![],
                repos: vec![],
                online: true,
                ceiling: AccessMode::Auto,
                updated_at_ms: 1_000,
            },
        );
    }
    for (id, path, inode) in [
        (DemoIds::APP, "/fixture/octoii", 1),
        (DemoIds::INFRA, "/fixture/infra", 2),
    ] {
        state.view.workspaces.insert(
            id,
            WorkspaceRegistration {
                id,
                root: path.into(),
                generation: 1,
                identity: WorkspaceIdentity { device: 1, inode },
            },
        );
    }
    for (id, workspace, title) in [
        (
            DemoIds::WORKING,
            DemoIds::APP,
            "Improve the launch sequence",
        ),
        (DemoIds::APPROVAL, DemoIds::INFRA, "Deploy to staging"),
        (DemoIds::QUESTION, DemoIds::APP, "Choose a retry policy"),
        (DemoIds::SECRET, DemoIds::INFRA, "Operator credentials"),
        (DemoIds::DELIVERY, DemoIds::APP, "Refactor startup"),
        (DemoIds::TERMINAL, DemoIds::INFRA, "Build logs"),
        (DemoIds::IDLE, DemoIds::APP, "Notes"),
    ] {
        state.view.sessions.insert(
            id,
            SessionRecord {
                id,
                workspace,
                title: title.into(),
                created_ms: 1_000,
            },
        );
    }

    for (target, session, host, name) in [
        (
            DemoIds::MAIN_PROC,
            DemoIds::WORKING,
            DemoIds::STUDIO,
            "Main",
        ),
        (
            DemoIds::CHILD_PROC,
            DemoIds::WORKING,
            DemoIds::VPS,
            "Verifier",
        ),
        (
            DemoIds::APPROVAL_PROC,
            DemoIds::APPROVAL,
            DemoIds::VPS,
            "Deploy",
        ),
        (
            DemoIds::QUESTION_PROC,
            DemoIds::QUESTION,
            DemoIds::STUDIO,
            "Planner",
        ),
        (DemoIds::SECRET_PROC, DemoIds::SECRET, DemoIds::VPS, "Sign"),
        (
            DemoIds::WORKTREE_PROC,
            DemoIds::DELIVERY,
            DemoIds::STUDIO,
            "Refactor",
        ),
        (
            DemoIds::PTY_PROC,
            DemoIds::TERMINAL,
            DemoIds::VPS,
            "Terminal",
        ),
    ] {
        let terminal = target == DemoIds::PTY_PROC;
        let child = target == DemoIds::CHILD_PROC;
        let cwd_hint = state.view.workspaces[&state.view.sessions[&session].workspace]
            .root
            .to_string_lossy()
            .into_owned();
        let row = ProcRecord {
            id: target.proc_id,
            instance_gen: target.instance_gen,
            display_ref: format!("%{}", target.proc_id.0[0]),
            name: Some(name.into()),
            session_id: session,
            kind: if terminal {
                ProcKind::Command
            } else {
                ProcKind::Agent
            },
            spawned_by: child.then_some(DemoIds::MAIN_PROC.proc_id),
            depth: u8::from(child),
            budget: ProcBudget::default(),
            isolation: if target == DemoIds::WORKTREE_PROC {
                ProcIsolation::Worktree {
                    base_ref: Some("main".into()),
                }
            } else {
                ProcIsolation::Shared
            },
            host,
            driver: if terminal {
                DriverKind::RemoteTerminal
            } else {
                DriverKind::Builtin
            },
            provider_binding: None,
            account_source: AccountSource::Default,
            access_mode: AccessMode::Ask,
            state: ProcState::Running,
            cwd_hint,
            created_ms: 1_000,
            exited_ms: None,
        };
        state
            .view
            .apply(OverviewEvent::ProcUpdated(Box::new(row)), 1_000);
    }
    for (id, target) in [(51, DemoIds::APPROVAL_PROC), (52, DemoIds::CHILD_PROC)] {
        let session = state.proc(target).unwrap().session_id;
        let dispatch = DispatchId([id; 16]);
        let locator = format!("{session}/{dispatch}");
        let text = "Check the staging deployment manifest".to_owned();
        let ticket = ApprovalTicket {
            id: dispatch,
            session,
            volume: session.0,
            target,
            approver: DemoIds::STUDIO,
            writer: DemoIds::VPS,
            lease_epoch: 1,
            checkout_generation: 1,
            expires_ms: 80_000,
            input_digest: ApprovalRequest::digest(&text),
        };
        state.approvals.insert(
            locator.clone(),
            ApprovalRequest {
                ticket,
                text: text.clone(),
            },
        );
        fixture
            .transition(
                &mut state,
                target,
                ProcState::Blocked {
                    reason: BlockReason::Approval {
                        approval_id: locator,
                    },
                    summary: text,
                },
            )
            .unwrap();
    }

    for (target, reason, kind, id, text) in [
        (
            DemoIds::QUESTION_PROC,
            BlockReason::Question {
                request_id: "fixture-question".into(),
            },
            InteractionKind::Question,
            "fixture-question",
            "Retry once or leave the service paused?",
        ),
        (
            DemoIds::SECRET_PROC,
            BlockReason::Secret {
                request_id: "fixture-secret".into(),
            },
            InteractionKind::SecretRequest,
            "fixture-secret",
            "Unlock the signing session",
        ),
    ] {
        fixture
            .transition(
                &mut state,
                target,
                ProcState::Blocked {
                    reason,
                    summary: text.into(),
                },
            )
            .unwrap();
        state.tape(target).append(entry(
            DispatchId([target.proc_id.0[0]; 16]),
            "prompt",
            20_000,
            EntryBody::Interaction(InteractionPrompt {
                request_id: id.into(),
                kind,
                summary: text.into(),
            }),
        ));
    }

    let tape = state.tape(DemoIds::MAIN_PROC);
    tape.append(entry(
        DemoIds::TURN,
        "input",
        1_200,
        EntryBody::Message {
            role: MessageRole::User,
            markdown: "Make startup easier to test.".into(),
            attachments: vec![],
        },
    ));
    tape.active(Some(DemoIds::TURN));
    for (key, body) in [
        (
            "delegate",
            EntryBody::Status(StatusEntry::SubProc {
                instance: DemoIds::CHILD_PROC,
                label: "Verifier".into(),
            }),
        ),
        (
            "answer",
            EntryBody::Message {
                role: MessageRole::Assistant,
                markdown: RICH_WORKING_MARKDOWN.into(),
                attachments: vec![],
            },
        ),
    ] {
        let item = entry(DemoIds::TURN, key, 0, body);
        tape.provisional.apply_live(EntryDelta {
            key: item.key,
            dispatch_id: item.dispatch_id,
            revision: 1,
            update: EntryPatch::Replace(item.body),
        });
    }

    let session = DemoIds::DELIVERY;
    let pointer = ArtifactPointer {
        origin: DemoIds::STUDIO,
        size: PATCH.len() as u32,
        digest: *blake3::hash(PATCH.as_bytes()).as_bytes(),
    };
    let delivery = WorktreeDelivery {
        branch: "refactor-startup".into(),
        worktree_path: "/fixture/worktree".into(),
        base_commit: "base".into(),
        head_commit: "head".into(),
        diff_stat: "app.rs | 3 ++-".into(),
        patch_artifact: Some(ArtifactLink {
            session_id: session,
            title: "Startup patch".into(),
            content: pointer,
        }),
    };
    state
        .artifacts
        .insert((session, pointer.digest), PATCH.as_bytes().to_vec());
    state.deliveries.insert(DemoIds::WORKTREE_PROC, delivery);
    state.patches.insert(
        DemoIds::WORKTREE_PROC,
        WorktreeDiff {
            base: "base".into(),
            patch: PATCH.into(),
        },
    );
    let completed = DispatchId([53; 16]);
    let tape = state.tape(DemoIds::WORKTREE_PROC);
    tape.append(entry(
        completed,
        "input",
        2_000,
        EntryBody::Message {
            role: MessageRole::User,
            markdown: "Add a check before startup.".into(),
            attachments: vec![],
        },
    ));
    tape.append(entry(
        completed,
        "edit",
        9_000,
        EntryBody::Action(ProcAction::FileEdit {
            files: vec![],
            state: ExecState::Completed,
            unified_patch: Some(PATCH.into()),
        }),
    ));
    tape.append(entry(
        completed,
        "answer",
        19_000,
        EntryBody::Message {
            role: MessageRole::Assistant,
            markdown: RICH_DELIVERY_MARKDOWN.into(),
            attachments: vec![],
        },
    ));
    fixture
        .transition(
            &mut state,
            DemoIds::WORKTREE_PROC,
            ProcState::Exited { code: Some(0) },
        )
        .unwrap();

    let review = WorkspaceConfigReview {
        workspace: DemoIds::INFRA,
        digest: [9; 32],
        candidate_json: "{}".into(),
    };
    state
        .config(Some(DemoIds::INFRA))
        .unwrap()
        .send_replace(ConfigSnapshot {
            workspace: Some(DemoIds::INFRA),
            digest: review.digest,
            effective_json: "{}".into(),
            pending: Some(review),
        });

    state.settings.models.push(ModelProfile {
        reference: "fixture/reasoner".into(),
        label: "Fixture Reasoner".into(),
        efforts: vec![],
    });
    state.settings.providers.push(ProviderSettings {
        id: "fixture".into(),
        label: "Fixture Provider".into(),
        detail: "In-memory provider".into(),
        key_configured: Some(true),
        can_check: true,
    });
    let choices = state.settings.models.clone();
    state.models.insert(
        DemoIds::MAIN_PROC,
        ModelInfo {
            selected: ModelSelection {
                reference: "fixture/reasoner".into(),
                effort: None,
            },
            choices,
            context_percent: Some(12),
        },
    );
    let now = state.milliseconds;
    for (path, content) in [
        (
            "memory/MEMORY.md",
            "# Memory\n\n- Prefer deterministic fixtures.\n",
        ),
        (
            "memory/topics/build.md",
            "# Build\n\nThe launch tests run offline.\n",
        ),
        (
            "memory/topics/build.conflict-02020202.md",
            "# Build\n\nAlternative staging notes.\n",
        ),
    ] {
        state
            .settings
            .synced_home(
                SyncedHomeRequest::Write {
                    path: path.into(),
                    content: content.into(),
                    expected_rev: None,
                },
                DemoIds::STUDIO,
                now,
            )
            .unwrap();
    }
    drop(state);
    fixture
        .present_terminal(
            DemoIds::PTY_PROC,
            PtySize { cols: 64, rows: 12 },
            b"$ cargo test\r\n   Compiling octoii-host\r\n   Finished tests\r\n$ ",
        )
        .unwrap();
}

fn entry(dispatch_id: DispatchId, id: &str, time: u64, body: EntryBody) -> ProcEntry {
    ProcEntry {
        key: EntryKey {
            run_id: RunId(dispatch_id.to_string()),
            entry_id: EntryId(id.into()),
        },
        dispatch_id: Some(dispatch_id),
        revision: 1,
        timestamp_ms: Some(time).filter(|time| *time > 0),
        body,
    }
}
