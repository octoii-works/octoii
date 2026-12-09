use std::{sync::Arc, time::Duration};

use octoii_core::*;
use octoii_protocol::{
    interaction::{InteractionReply, InteractionSecret},
    overview::OverviewEvent,
    peer::{PeerChange, PeerReply, PeerScope},
    rpc::SessionHealthView,
    settings::PreferenceChange,
};
use tokio::sync::watch;

use super::{
    diff::{PatchLineKind, parse_unified_patch, patch_from_file_edit},
    fixture_backend::DemoIds as Id,
    live_activity::{ActivityLabels, ActivityPhase, project_live_activity},
    overview::{
        GroupBy, OverviewGroup, OverviewQuery, ProcActivity, SessionFilterKind, project_overview,
    },
    session::DockPromptKind,
    timeline::{TimelineStep, TurnKey, TurnWorkView},
    *,
};

fn setup() -> (Arc<AppHost>, FixtureBackend) {
    let backend = FixtureBackend::demo();
    let app = Arc::new(AppHost::new(
        Arc::new(HostRuntime::new().unwrap()),
        Arc::new(backend.clone()),
    ));
    (app, backend)
}

async fn changed<T>(mut state: watch::Receiver<T>, ready: impl Fn(&T) -> bool) {
    tokio::time::timeout(Duration::from_secs(6), state.wait_for(ready))
        .await
        .expect("application update did not arrive")
        .expect("application state closed");
}

async fn until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(6), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("application state did not settle");
}

fn rows(groups: &[OverviewGroup]) -> Vec<&overview::SessionRow> {
    groups
        .iter()
        .flat_map(|group| group.sessions.iter().chain(rows(&group.children)))
        .collect()
}

#[test]
fn focused_projection_keeps_groups_and_searches_hosts_workspaces_and_titles() {
    let fixture = FixtureBackend::demo();
    let mut state = fixture.snapshot();
    let all = project_overview(&state, &OverviewQuery::default());
    assert_eq!(all.len(), 2);
    let studio = all.iter().find(|group| group.label == "Studio").unwrap();
    let working = rows(&studio.children)
        .into_iter()
        .find(|row| row.session.id == Id::WORKING)
        .unwrap();
    assert_eq!(working.child_procs, 1);
    assert_eq!(working.remote_hosts, [Id::VPS]);
    assert!(working.needs_attention_dot);
    let terminal = rows(&all)
        .into_iter()
        .find(|row| row.session.id == Id::TERMINAL)
        .unwrap();
    assert!(terminal.running && !terminal.needs_attention_dot);

    state
        .local
        .collapsed_groups
        .insert(studio.children[0].key.storage_key());
    state.local.pinned_sessions.insert(Id::IDLE);
    let focused = OverviewQuery {
        focused_only: true,
        ..Default::default()
    };
    let groups = project_overview(&state, &focused);
    assert!(
        groups
            .iter()
            .any(|group| group.children.iter().any(|child| child.collapsed))
    );
    assert!(
        rows(&groups)
            .iter()
            .any(|row| row.session.id == Id::IDLE && row.pinned)
    );
    state.local.pinned_sessions.clear();
    let groups = project_overview(&state, &focused);
    assert!(!rows(&groups).iter().any(|row| row.session.id == Id::IDLE));

    let query = OverviewQuery {
        group_by: GroupBy::Workspace,
        filter_text: " STAGING-VPS ".into(),
        host_filter: Some(Id::VPS),
        status_filter: Some(SessionFilterKind::Blocked),
        ..Default::default()
    };
    let groups = project_overview(&state, &query);
    assert!(groups.iter().all(|group| group.children.is_empty()));
    assert!(
        rows(&groups)
            .iter()
            .any(|row| row.session.id == Id::WORKING && row.primary_host_label == "Studio")
    );
    for text in ["oCTOii", "LAUNCH SEQUENCE"] {
        let query = OverviewQuery {
            filter_text: text.into(),
            ..Default::default()
        };
        assert!(
            rows(&project_overview(&state, &query))
                .iter()
                .any(|row| row.session.id == Id::WORKING)
        );
    }

    state.apply(OverviewEvent::WorkspaceRemoved(Id::INFRA), 30_000);
    assert!(!state.sessions.contains_key(&Id::TERMINAL));
    assert!(!state.procs.contains_key(&Id::PTY_PROC.proc_id));
    assert!(!state.apply(OverviewEvent::ResyncRequired, 30_000));
}

#[tokio::test]
async fn pooled_parallel_handles_keep_one_subscription_until_the_last_reference() {
    let (app, fixture) = setup();
    let panes = (0..8)
        .map(|_| {
            tokio::spawn({
                let app = app.clone();
                async move {
                    (
                        app.session(Id::WORKING),
                        app.timeline(Id::MAIN_PROC),
                        app.terminal(Id::PTY_PROC),
                    )
                }
            })
        })
        .collect::<Vec<_>>();
    let mut handles = Vec::new();
    for pane in panes {
        handles.push(pane.await.unwrap());
    }
    let (session, timeline, terminal) = &handles[0];
    let same_workspace = app.session(Id::DELIVERY);
    assert!(handles.iter().all(|(s, t, p)| Arc::ptr_eq(s, session)
        && Arc::ptr_eq(t, timeline)
        && Arc::ptr_eq(p, terminal)));
    changed(session.subscribe(), |state| state.health.is_some()).await;
    changed(timeline.subscribe(), |state| state.latest_plan.is_some()).await;
    changed(terminal.subscribe(), |state| {
        *state != crate::terminal::TerminalSnapshot::NeedsRejoin
    })
    .await;
    changed(same_workspace.subscribe(), |state| state.health.is_some()).await;
    until(|| fixture.subscribers(Id::MAIN_PROC, Id::WORKING, Id::APP) == [1, 1, 1, 1]).await;

    let (first, second) = tokio::join!(terminal.control(), terminal.control());
    let first = first.unwrap();
    let second = second.unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(
        first.send_keys(vec![TerminalKey::Enter]).await.unwrap(),
        SendReceipt::Written
    );
    first.resize(PtySize { cols: 40, rows: 10 }).await.unwrap();
    changed(terminal.subscribe(), |view| matches!(view, crate::terminal::TerminalSnapshot::Live { screen, .. } if screen.size.cols == 40)).await;
    drop(first);
    drop(second);
    assert!(terminal.control().await.is_ok());

    drop(handles);
    until(|| fixture.subscribers(Id::MAIN_PROC, Id::WORKING, Id::APP) == [0, 0, 1, 0]).await;
    drop(same_workspace);
    until(|| fixture.subscribers(Id::MAIN_PROC, Id::WORKING, Id::APP) == [0, 0, 0, 0]).await;
}

#[tokio::test]
async fn overview_rejoins_after_resync_and_publishes_offline_state() {
    let (app, fixture) = setup();
    let overview = app.overview();
    changed(overview.subscribe(), |state| {
        state.sessions.contains_key(&Id::IDLE)
    })
    .await;
    overview.set_pinned(Id::IDLE, true).unwrap();
    fixture.publish_overview(OverviewEvent::ResyncRequired);
    fixture.publish_overview(OverviewEvent::SessionUpdated(SessionRecord {
        id: Id::IDLE,
        workspace: Id::APP,
        created_ms: 1_000,
        title: "Updated after reconnect".into(),
    }));
    changed(overview.subscribe(), |state| {
        state.connectivity == ConnectivityState::Live
            && state.sessions[&Id::IDLE].title == "Updated after reconnect"
            && state.local.pinned_sessions.contains(&Id::IDLE)
    })
    .await;
    fixture.set_connectivity(ConnectivityState::SyncedOffline);
    changed(overview.subscribe(), |state| {
        state.connectivity == ConnectivityState::SyncedOffline
    })
    .await;
}

#[tokio::test]
async fn session_dock_binds_actions_and_reads_delivery_on_demand() {
    let (app, fixture) = setup();
    let main = app.session(Id::WORKING);
    let timeline = app.timeline(Id::MAIN_PROC);
    changed(main.subscribe(), |state| state.procs.len() == 2).await;
    changed(timeline.subscribe(), |state| state.latest_plan.is_some()).await;
    let dock = main.action_dock(Some(Id::MAIN_PROC), Some(&timeline.latest()));
    assert_eq!(
        dock.sticky_plan.unwrap().current.as_deref(),
        Some("Run focused tests")
    );
    assert_eq!(dock.child_approvals[0].target, Id::CHILD_PROC);
    let state = main.subscribe();
    let tree = state.borrow().proc_tree();
    assert_eq!(tree.roots, [Id::MAIN_PROC.proc_id]);
    assert_eq!(
        tree.nodes[&Id::MAIN_PROC.proc_id].children,
        [Id::CHILD_PROC.proc_id]
    );
    assert!(tree.nodes[&Id::CHILD_PROC.proc_id].is_autonomous_child);
    fixture
        .set_proc_state(Id::CHILD_PROC, ProcState::Running)
        .unwrap();
    changed(main.subscribe(), |state| {
        state
            .procs
            .iter()
            .any(|row| row.instance() == Id::CHILD_PROC && row.state == ProcState::Running)
    })
    .await;
    assert_eq!(
        main.action_dock(Some(Id::CHILD_PROC), None)
            .read_only_subproc
            .unwrap()
            .parent,
        Id::MAIN_PROC.proc_id
    );

    let approve = app.session(Id::APPROVAL);
    changed(approve.subscribe(), |state| {
        !state.procs.is_empty() && state.workspace_review.is_some()
    })
    .await;
    app.settings()
        .set_preference(PreferenceChange::RequireBiometrics(true))
        .await
        .unwrap();
    let dock = approve.action_dock(Some(Id::APPROVAL_PROC), None);
    let DockPromptKind::Approval { ticket } = &dock.page(0).unwrap().kind else {
        panic!("missing approval")
    };
    assert_eq!(dock.page(1).unwrap().review_digest, Some([9; 32]));
    assert!(dock.page(0).unwrap().requires_biometrics);
    let review = approve.review_approval(ticket.clone()).await.unwrap();
    let digest = review.ticket.review_digest();
    assert_eq!(
        approve.action_dock(Some(Id::APPROVAL_PROC), None).prompts[0].review_digest,
        Some(digest)
    );
    assert!(
        approve
            .decide_approval(ticket.clone(), true, [0; 32])
            .await
            .is_err()
    );
    approve
        .decide_approval(ticket.clone(), true, digest)
        .await
        .unwrap();
    approve.approve_workspace_config([9; 32]).await.unwrap();

    for (id, target, id_text, response) in [
        (
            Id::QUESTION,
            Id::QUESTION_PROC,
            "fixture-question",
            InteractionReply::Option("Retry once".into()),
        ),
        (
            Id::SECRET,
            Id::SECRET_PROC,
            "fixture-secret",
            InteractionReply::Secret(InteractionSecret("never persisted".into())),
        ),
    ] {
        let session = app.session(id);
        changed(session.subscribe(), |state| !state.procs.is_empty()).await;
        let dock = session.action_dock(Some(target), None);
        assert!(
            matches!(&dock.prompts[0].kind, DockPromptKind::Question { request_id } | DockPromptKind::SecretRequest { request_id } if request_id == id_text)
        );
        session
            .respond_interaction(id_text.into(), response)
            .await
            .unwrap();
        changed(session.subscribe(), |state| {
            state.procs[0].state == ProcState::Running
        })
        .await;
    }

    let session = app.session(Id::DELIVERY);
    changed(session.subscribe(), |state| !state.procs.is_empty()).await;
    let delivery = session
        .read_mailbox(Id::WORKTREE_PROC, true)
        .await
        .unwrap()
        .worktree
        .unwrap();
    let patch = session.read_delivery_patch(&delivery).await.unwrap();
    assert_eq!(patch.branch_hint.as_deref(), Some("refactor-startup"));
    assert_eq!((patch.total_additions, patch.total_deletions), (2, 1));
    assert_eq!(
        session
            .read_worktree_diff(ProcRef::local(Id::WORKTREE_PROC.proc_id.to_string()))
            .await
            .unwrap()
            .files,
        patch.files
    );
    let digest = delivery.patch_artifact.unwrap().content.digest;
    app.overview().mark_worktree_reviewed(Id::DELIVERY, digest);
    drop(
        session
            .read_mailbox(Id::WORKTREE_PROC, false)
            .await
            .unwrap(),
    );
    let overview = app.overview();
    assert_eq!(
        overview.subscribe().borrow().worktree_changes[&Id::DELIVERY][&digest],
        overview::WorktreeReview::Reviewed
    );

    fixture
        .set_session_health(
            Id::DELIVERY,
            SessionHealthView::FenceLost {
                observed_at_ms: 20_000,
            },
        )
        .unwrap();
    changed(session.subscribe(), |state| {
        matches!(state.health, Some(SessionHealthView::FenceLost { .. }))
    })
    .await;
    assert_eq!(
        session.recover_writer().await.unwrap(),
        SessionHealthView::Healthy { lease_gen: 2 }
    );
}

fn entry(dispatch: Option<DispatchId>, id: &str, timestamp_ms: u64, body: EntryBody) -> ProcEntry {
    ProcEntry {
        key: EntryKey {
            run_id: RunId(dispatch.map_or_else(|| id.to_owned(), |id| id.to_string())),
            entry_id: EntryId(id.into()),
        },
        dispatch_id: dispatch,
        revision: 1,
        timestamp_ms: Some(timestamp_ms),
        body,
    }
}

#[tokio::test]
async fn timeline_pages_committed_history_clips_output_and_reconciles_the_detached_inbox() {
    let (app, fixture) = setup();
    let target = Id::MAIN_PROC;
    for index in 0..140 {
        let id = format!("checkpoint-{index}");
        fixture
            .append_entry(
                target,
                entry(
                    None,
                    &id,
                    2_500,
                    EntryBody::Checkpoint {
                        summary: id.clone(),
                        covers_up_to_seq: index + 1,
                    },
                ),
            )
            .unwrap();
    }
    let terminal = app.timeline(target);
    changed(terminal.subscribe(), |state| {
        state.last_committed_seq == Some(141)
    })
    .await;
    assert!(terminal.latest().has_older_entries);
    assert_eq!(terminal.load_older(8).await.unwrap(), 8);
    assert_eq!(terminal.load_older(64).await.unwrap(), 5);
    assert!(!terminal.latest().has_older_entries);
    assert!(
        terminal
            .latest()
            .turns
            .iter()
            .any(|turn| turn.id == TurnKey::Run(RunId("checkpoint-0".into())))
    );

    let dispatch = Id::TURN;
    let delta = EntryDelta {
        key: EntryKey {
            run_id: RunId(dispatch.to_string()),
            entry_id: EntryId("answer".into()),
        },
        dispatch_id: Some(dispatch),
        revision: 2,
        update: EntryPatch::Replace(EntryBody::Message {
            role: MessageRole::Assistant,
            markdown: "Streaming update".into(),
            attachments: vec![],
        }),
    };
    fixture.emit_delta(target, delta).unwrap();
    changed(terminal.subscribe(), |state| {
        state
            .turns
            .iter()
            .any(|turn| turn.assistant_markdown == "Streaming update")
    })
    .await;
    fixture
        .append_entry(
            target,
            entry(
                Some(dispatch),
                "command",
                4_000,
                EntryBody::Action(ProcAction::Command {
                    label: "Verify".into(),
                    command: Some("fixture check".into()),
                    state: ExecState::Completed,
                    exit_code: Some(2),
                    output_tail: Some((0..50).map(|i| format!("row {i}\n")).collect()),
                    output_artifact: None,
                }),
            ),
        )
        .unwrap();
    fixture
        .append_entry(
            target,
            entry(
                Some(dispatch),
                "answer",
                4_200,
                EntryBody::Message {
                    role: MessageRole::Assistant,
                    markdown: "Committed answer".into(),
                    attachments: vec![],
                },
            ),
        )
        .unwrap();
    fixture.set_active_turn(target, None).unwrap();
    changed(terminal.subscribe(), |snapshot| {
        snapshot.active_turn.is_none() && snapshot.last_committed_seq == Some(143)
    })
    .await;
    let snapshot = terminal.latest();
    let turn = snapshot
        .turns
        .iter()
        .find(|turn| turn.id == TurnKey::Dispatch(dispatch))
        .unwrap();
    assert_eq!(turn.assistant_markdown, "Committed answer");
    let Some(TurnWorkView::Settled(work)) = &turn.work else {
        panic!("expected a settled turn")
    };
    assert_eq!(work.duration_ms, Some(3_000));
    let TimelineStep::Command {
        output_tail: Some(tail),
        exit_code,
        ..
    } = &work.steps[0]
    else {
        panic!("missing command")
    };
    assert_eq!(*exit_code, Some(2));
    assert_eq!(tail.lines().count(), 40);
    assert!(tail.starts_with("row 10\n"));

    fixture.set_connectivity(ConnectivityState::SyncedOffline);
    let SendOutcome::QueuedOffline { dispatch_id } = terminal
        .send("Send after reconnect".into(), vec![])
        .await
        .unwrap()
    else {
        panic!("expected queued input")
    };
    assert_eq!(terminal.latest().queued_offline[0].dispatch_id, dispatch_id);
    assert!(
        app.create_session(Id::APP, "Offline mutation".into())
            .await
            .is_err()
    );
    drop(terminal);
    let terminal = app.timeline(target);
    changed(terminal.subscribe(), |state| {
        state
            .queued_offline
            .iter()
            .any(|row| row.dispatch_id == dispatch_id)
    })
    .await;
    fixture.set_connectivity(ConnectivityState::Live);
    changed(terminal.subscribe(), |state| {
        state.queued_offline.is_empty()
            && state.turns.iter().any(|turn| {
                turn.id == TurnKey::Dispatch(dispatch_id)
                    && turn
                        .user
                        .as_ref()
                        .is_some_and(|user| user.markdown == "Send after reconnect")
            })
    })
    .await;
}

#[tokio::test]
async fn settings_review_and_synced_home_cas_expose_portable_data() {
    let (app, _fixture) = setup();
    let settings = app.settings();
    assert_eq!(
        settings.status().await.unwrap().peers.unwrap()[0]
            .path
            .as_ref()
            .unwrap()
            .rtt_ms,
        19
    );
    assert!(
        !settings
            .preferences()
            .await
            .unwrap()
            .security
            .require_biometrics
    );
    let review = settings
        .review_peer(PeerChange::Invite {
            scope: PeerScope {
                workspaces: vec![Id::APP],
                ceiling: AccessMode::Ask,
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        settings.decide_peer(&review, true).await.unwrap(),
        PeerReply::Exchange { .. }
    ));
    assert!(settings.decide_peer(&review, true).await.is_err());

    let files = settings.list_files(Some("memory".into())).await.unwrap();
    assert!(files.iter().any(|entry| entry.is_conflict));
    let budget = settings.memory_budget().await.unwrap();
    assert_eq!(
        (budget.lines, budget.line_limit, budget.byte_limit),
        (3, 150, 8192)
    );
    let path = "memory/note.md".to_owned();
    let first = settings
        .write_file(path.clone(), "first".into(), None)
        .await
        .unwrap();
    let second = settings
        .write_file(path.clone(), "second".into(), Some(first.rev))
        .await
        .unwrap();
    assert!(
        settings
            .write_file(path.clone(), "stale".into(), Some(first.rev))
            .await
            .is_err()
    );
    assert_eq!(
        settings.read_file(path.clone()).await.unwrap().content,
        "second"
    );
    settings
        .delete_file(path.clone(), second.rev)
        .await
        .unwrap();
    assert!(settings.read_file(path.clone()).await.is_err());
    assert_eq!(
        settings
            .write_file(path, "back".into(), None)
            .await
            .unwrap()
            .rev,
        4
    );
}

#[test]
fn activity_uses_explicit_time_and_only_public_labels_and_opaque_routes() {
    let mut state = FixtureBackend::demo().snapshot();
    state.sessions.retain(|id, _| *id == Id::WORKING);
    state.procs.retain(|id, _| *id == Id::MAIN_PROC.proc_id);
    state.sessions.get_mut(&Id::WORKING).unwrap().title = "PRIVATE transcript title".into();
    state.activity.insert(
        Id::MAIN_PROC,
        ProcActivity {
            started_ms: Some(1_000),
            ..Default::default()
        },
    );
    assert!(project_live_activity(&state, 11_000, false).is_none());
    let live = project_live_activity(&state, 11_001, false).unwrap();
    assert_eq!(live.state, ActivityPhase::Working);
    assert!(live.session_title.is_none());
    assert!(!serde_json::to_string(&live).unwrap().contains("PRIVATE"));

    state.activity_labels = ActivityLabels::default()
        .with_host(Id::STUDIO, "Studio")
        .with_session(Id::WORKING, &"公".repeat(40));
    let mut proc = state.procs[&Id::MAIN_PROC.proc_id].clone();
    proc.state = ProcState::Blocked {
        reason: BlockReason::Secret {
            request_id: "PRIVATE request".into(),
        },
        summary: "PRIVATE reason".into(),
    };
    state.apply(OverviewEvent::ProcUpdated(Box::new(proc.clone())), 2_000);
    let blocked = project_live_activity(&state, 2_000, false).unwrap();
    assert_eq!(blocked.state, ActivityPhase::ApprovalNeeded);
    assert_eq!(blocked.session_title.unwrap().chars().count(), 32);
    assert_eq!(
        blocked.deep_link,
        format!("octoii://session/{}", Id::WORKING)
    );
    assert!(
        project_live_activity(&state, 2_000, true)
            .unwrap()
            .session_title
            .is_none()
    );
    proc.state = ProcState::Idle;
    state.apply(OverviewEvent::ProcUpdated(Box::new(proc)), 2_100);
    assert_eq!(
        project_live_activity(&state, 302_099, true).unwrap().state,
        ActivityPhase::Ready
    );
    assert!(project_live_activity(&state, 302_100, true).is_none());
}

#[test]
fn diff_matches_hunk_ranges_and_file_patch_fallbacks() {
    let diff = concat!(
        "diff --git \"a/na\\303\\257ve.md\" \"b/na\\303\\257ve.md\"\n",
        "--- \"a/na\\303\\257ve.md\"\n+++ \"b/na\\303\\257ve.md\"\n",
        "@@ -6,2 +6,3 @@ Section\n context\n-old\n+new\n+extra\n\\ No newline at end of file\n",
        "diff --git a/renamed b/renamed-again\nsimilarity index 100%\nrename from renamed\nrename to renamed-again\n",
        "diff --git a/new-file b/new-file\n--- /dev/null\n+++ b/new-file\n@@ -0,0 +1 @@\n+added\n",
    );
    let document = parse_unified_patch("base".into(), Some("branch".into()), diff).unwrap();
    assert_eq!((document.total_additions, document.total_deletions), (3, 1));
    assert_eq!(document.files[0].new_path.as_deref(), Some("naïve.md"));
    assert_eq!(document.files[1].old_path.as_deref(), Some("renamed"));
    assert_eq!(document.files[1].hunks.len(), 0);
    assert_eq!(document.files[2].old_path, None);
    let lines = &document.files[0].hunks[0].lines;
    assert_eq!(
        (lines[1].kind, lines[1].old_line, lines[1].new_line),
        (PatchLineKind::Removed, Some(7), None)
    );
    assert_eq!(lines[3].new_line, Some(8));
    assert!(lines[3].no_newline);
    assert!(parse_unified_patch(String::new(), None, "--- a\n+++ b\n@@ -1 +1 @@\n-old\n").is_err());

    let file = patch_from_file_edit(&FileEdit {
        path: "path".into(),
        previous_path: Some("old-path".into()),
        patch: Some(FilePatch {
            before: Some("keep\nold\ntail\n".into()),
            after: "keep\nnew\ntail\n".into(),
        }),
    });
    assert_eq!((file.additions, file.deletions), (1, 1));
    assert_eq!(file.hunks[0].old_start, 2);
    assert_eq!(file.old_path.as_deref(), Some("old-path"));
}
