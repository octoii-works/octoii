//! Deterministic read-side fixtures for the real desktop shell.

use std::sync::Arc;

use octara::{
    App, AppDefinition,
    model::input::HostReply,
    prelude::{ColorScheme, SemanticAction, WindowId},
    runtime::Input,
};
use octoii_client::{
    projection::ProcEntries,
    rpc::{
        BlockPlacement, ModelChoice, ModelInfo, ModelSelection, MountedBlock, PaneRef,
        RecordedFile, WindowCommand, WindowSnapshot,
    },
};
use octoii_core::{
    AccessMode, BlockKind, BlockReason, BlockRef, DiffLine, DiffLineKind, DiffRef, DriverKind,
    EntryBody, EntryId, EntryKey, ExecState, FileEdit, FileRef, HostId, InspectOp, MessageRole,
    ProcAction, ProcEntry, ProcId, ProcRecord, ProcState, RunId, SessionId, SessionRecord,
    WorkspaceId, llm::ReasoningEffort,
};
use octoii_ui::{
    WindowMount, chrome,
    design::appearance::{ClientAppearancePrefs, ColorSchemePref, ToolbarLayout},
    model::Action,
};

const HOST: HostId = HostId::from_verification_bytes([1; 32]);
const BUILD: SessionId = SessionId([1; 16]);
const REVIEW: SessionId = SessionId([2; 16]);
const INDEX: SessionId = SessionId([3; 16]);
const IMPORT: SessionId = SessionId([4; 16]);
const NOTES: SessionId = SessionId([5; 16]);
const MAIN: ProcId = ProcId([1; 16]);
const DASHBOARD: WorkspaceId = WorkspaceId([1; 16]);
const CATALOG: WorkspaceId = WorkspaceId([2; 16]);
const DIFF_PATH: &str = "src/search/filter.rs";
const EDIT_SEQ: u64 = 4;
const DRAFT: &str = "Please add a test for a whitespace-only query.\nKeep the selected filters when the search is cleared.";
const CHECKS: &str = "Search filter checks\n\nPASS  empty query\nPASS  case-insensitive match\nPASS  combined filters\nPASS  clear search\n\n4 passed · 0 failed";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MainScene {
    Left,
    Narrow,
    Above,
    Right,
    Below,
    Agent,
    Palette,
    Activity,
}

pub(super) fn application(scene: MainScene, scheme: ColorScheme) -> (AppDefinition, WindowMount) {
    let appearance = ClientAppearancePrefs {
        color_scheme: match scheme {
            ColorScheme::Light => ColorSchemePref::Light,
            ColorScheme::Dark => ColorSchemePref::Dark,
        },
        toolbar_layout: match scene {
            MainScene::Above => ToolbarLayout::Above,
            MainScene::Right => ToolbarLayout::Right,
            MainScene::Below => ToolbarLayout::Below,
            _ => ToolbarLayout::Left,
        },
        sidebar_width: if scene == MainScene::Narrow {
            160
        } else {
            ClientAppearancePrefs::default().sidebar_width
        },
        ..ClientAppearancePrefs::default()
    };
    let mount = WindowMount::default()
        .with_host(HOST)
        .with_appearance(appearance.clone());
    (
        octoii_ui::desktop_app(mount.clone(), &appearance, scheme),
        mount,
    )
}

/// Seed the mounted production shell once, before capturing its next settled frame.
pub(super) fn prepare(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    scene: MainScene,
) -> Result<(), String> {
    let main = process(MAIN, BUILD, "Search agent", ProcState::Idle);
    let snapshot = snapshot(main.clone());
    chrome::update(mount, app, window, snapshot).map_err(|error| error.to_string())?;

    if matches!(scene, MainScene::Above | MainScene::Below) {
        // Open two background tabs through normal Session selection, then return to the work.
        app.update_window(window, |w| {
            for session in [REVIEW, INDEX, BUILD] {
                chrome::dispatch_action(
                    mount,
                    w,
                    window,
                    Action::SelectSession {
                        host: HOST,
                        session,
                    },
                );
            }
        })
        .map_err(|error| error.to_string())?;
    }

    let agent = block(&main, BlockKind::Agent(MAIN), "Search agent", None, None);
    let pane = agent.pane.clone();
    let mut blocks = vec![(agent, BlockPlacement::Replace)];
    if scene != MainScene::Agent {
        let diff = block(
            &main,
            BlockKind::Diff(diff_ref()),
            "Changes",
            Some(diff_text()),
            Some(RecordedFile {
                proc: MAIN,
                seq: EDIT_SEQ,
                path: DIFF_PATH.into(),
            }),
        );
        let checks = block(
            &main,
            BlockKind::File(FileRef {
                path: "reports/filter-checks.txt".into(),
                revision: None,
            }),
            "Checks",
            Some(CHECKS.into()),
            None,
        );
        blocks.extend([
            (diff, BlockPlacement::Right),
            (checks, BlockPlacement::Right),
        ]);
    }
    for (block, place) in blocks {
        chrome::display_command(
            mount,
            app,
            window,
            WindowCommand::Open {
                block,
                place,
                scope: Some(BUILD),
                focus: true,
            },
        )
        .map_err(|error| error.to_string())?;
    }
    chrome::display_command(mount, app, window, WindowCommand::Focus { pane })
        .map_err(|error| error.to_string())?;

    let reference = "local/General";
    chrome::complete_model(
        mount,
        app,
        window,
        main.instance(),
        Ok(Some(ModelInfo {
            selected: ModelSelection {
                reference: reference.into(),
                effort: Some(ReasoningEffort::Medium),
            },
            choices: vec![ModelChoice {
                reference: reference.into(),
                label: "General".into(),
                efforts: vec![ReasoningEffort::Medium],
            }],
            context_percent: Some(18),
        })),
        false,
    )
    .map_err(|error| error.to_string())?;

    if scene == MainScene::Agent {
        semantic(
            app,
            window,
            "agent-composer-input",
            SemanticAction::SetText(DRAFT.into()),
        )?;
    }
    let trigger = match scene {
        MainScene::Narrow => "toolbar-overflow",
        MainScene::Palette => "open-command-palette",
        MainScene::Activity => "open-activity",
        _ => return Ok(()),
    };
    semantic(app, window, trigger, SemanticAction::Activate)
}

fn semantic(
    app: &mut App,
    window: WindowId,
    test_id: &str,
    action: SemanticAction,
) -> Result<(), String> {
    let runtime = app
        .runtime()
        .window(window)
        .ok_or("The fixture window is missing")?;
    let tree = runtime.tree();
    let [node] = tree.test_ids(test_id) else {
        return Err(format!("Expected one {test_id} in the fixture window"));
    };
    let target = tree.guard(*node);
    let receipt = app
        .dispatch(
            window,
            Input::Host(HostReply::SemanticAction { target, action }),
        )
        .map_err(|error| error.to_string())?;
    if !receipt.handled {
        return Err(format!("The semantic action on {test_id} was not handled"));
    }
    Ok(())
}

fn snapshot(main: ProcRecord) -> WindowSnapshot {
    let instance = main.instance();
    WindowSnapshot {
        sessions: vec![
            session(BUILD, DASHBOARD, "Search filters"),
            session(REVIEW, DASHBOARD, "Review layout"),
            session(INDEX, CATALOG, "Refresh index"),
            session(IMPORT, CATALOG, "Import catalog"),
            session(NOTES, CATALOG, "Release notes"),
        ],
        processes: vec![
            main,
            process(
                ProcId([2; 16]),
                REVIEW,
                "Layout review",
                ProcState::Blocked {
                    reason: BlockReason::Question {
                        request_id: "layout-review".into(),
                    },
                    summary: "Choose a breakpoint for the filter panel".into(),
                },
            ),
            process(ProcId([3; 16]), INDEX, "Index worker", ProcState::Running),
            process(
                ProcId([4; 16]),
                IMPORT,
                "Catalog importer",
                ProcState::Failed {
                    reason: "Missing the category column".into(),
                },
            ),
            process(
                ProcId([5; 16]),
                BUILD,
                "Filter checks",
                ProcState::Exited { code: Some(0) },
            ),
        ],
        agent_sessions: [BUILD].into(),
        proc_entries: [(
            instance,
            Arc::new(ProcEntries {
                instance,
                entries: transcript(),
                provisional: Vec::new(),
                cold_gap: None,
                has_older_items: false,
            }),
        )]
        .into(),
        ..WindowSnapshot::default()
    }
}

fn session(id: SessionId, workspace: WorkspaceId, title: &str) -> SessionRecord {
    SessionRecord {
        id,
        workspace,
        title: title.into(),
        created_ms: 1_800_000_000_000,
    }
}

fn process(id: ProcId, session_id: SessionId, name: &str, state: ProcState) -> ProcRecord {
    let created_ms = 1_800_000_001_000 + u64::from(id.0[0]);
    let exited_ms = state.is_terminal().then_some(created_ms + 1_000);
    ProcRecord {
        id,
        instance_gen: 1,
        display_ref: format!("p{}", id.0[0]),
        name: Some(name.into()),
        session_id,
        kind: octoii_core::ProcKind::Agent,
        spawned_by: None,
        depth: 0,
        budget: Default::default(),
        isolation: Default::default(),
        host: HOST,
        driver: DriverKind::Builtin,
        provider_binding: None,
        account_source: Default::default(),
        access_mode: AccessMode::Auto,
        work_mode: Default::default(),
        state,
        cwd_hint: if matches!(session_id, BUILD | REVIEW) {
            "/work/dashboard"
        } else {
            "/work/catalog"
        }
        .into(),
        created_ms,
        exited_ms,
    }
}

fn block(
    owner: &ProcRecord,
    kind: BlockKind,
    title: &str,
    text: Option<String>,
    recorded: Option<RecordedFile>,
) -> MountedBlock {
    let session = owner.session_id;
    let block = recorded.as_ref().map_or_else(
        || BlockRef::for_kind(session, &kind),
        |recorded| BlockRef::recorded_diff(session, recorded.proc, recorded.seq, &recorded.path),
    );
    MountedBlock {
        pane: PaneRef {
            block,
            kind,
            owner: owner.instance(),
            // The desktop has no storage dependency. Match the wire cursor used by MountedBlock.
            source_cursor: serde_json::from_value(serde_json::json!({
                "volume": session.0,
                "epoch": 1,
                "seq": 6,
                "key_epoch": 1,
                "head_hash": vec![1; 32],
            }))
            .expect("fixture cursor matches the wire format"),
            recorded,
        },
        title: title.into(),
        text,
        browser: None,
        browser_evidence: None,
    }
}

fn transcript() -> Vec<(u64, ProcEntry)> {
    use EntryBody::{Action, Message, Reasoning};
    [
        (1, "request", Message {
            role: MessageRole::User,
            markdown: "Keep the active filters when I clear the search field.".into(),
        }),
        (2, "reasoning", Reasoning {
            summary: Some("Trace how the search field updates the result list".into()),
            detail: "The query and selected filters flow through the same update handler.".into(),
        }),
        (3, "read", Action(ProcAction::Explore {
            operations: vec![InspectOp::Read { path: DIFF_PATH.into() }],
            state: ExecState::Completed,
        })),
        (EDIT_SEQ, "edit", Action(ProcAction::FileEdit {
            files: vec![FileEdit {
                path: DIFF_PATH.into(),
                previous_path: None,
                diff: Some(diff_ref()),
                patch: None,
                lines: diff_lines().into_iter().collect(),
            }],
            state: ExecState::Completed,
            unified_patch: None,
        })),
        (5, "checks", Action(ProcAction::Command {
            label: "Run search filter checks".into(),
            command: None,
            state: ExecState::Completed,
            exit_code: Some(0),
        })),
        (6, "summary", Message {
            role: MessageRole::Assistant,
            markdown: "Clearing the search now preserves the active filters.\n\n- Kept active filter chips intact inside `clear_search()`.\n- Verified `empty query`, `case-insensitive match`, `combined filters`, and `clear search`.\n\n```rust\nself.query.clear();\nself.refresh_results();\n```".into(),
        }),
    ]
    .into_iter()
    .map(|(seq, id, body)| (seq, ProcEntry {
        key: EntryKey { run_id: RunId("search-filter-update".into()), entry_id: EntryId(id.into()) },
        dispatch_id: None,
        revision: 1,
        body,
    }))
    .collect()
}

fn diff_ref() -> DiffRef {
    DiffRef {
        path: DIFF_PATH.into(),
        base_revision: None,
        head_revision: None,
    }
}

fn diff_lines() -> [DiffLine; 5] {
    [
        (DiffLineKind::Context, 41, "fn clear_search(&mut self) {"),
        (DiffLineKind::Removed, 42, "    self.reset_filters();"),
        (DiffLineKind::Added, 42, "    self.query.clear();"),
        (DiffLineKind::Added, 43, "    self.refresh_results();"),
        (DiffLineKind::Context, 44, "}"),
    ]
    .map(|(kind, line, text)| DiffLine {
        kind,
        line,
        text: text.into(),
    })
}

fn diff_text() -> String {
    let mut patch = format!("{DIFF_PATH}\n\n");
    for line in diff_lines() {
        let prefix = match line.kind {
            DiffLineKind::Context => ' ',
            DiffLineKind::Removed => '-',
            DiffLineKind::Added => '+',
        };
        patch.push(prefix);
        patch.push_str(&line.text);
        patch.push('\n');
    }
    patch
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara::{model::window::WindowChrome, prelude::Rect};
    use octara_inspect::HeadlessDriver;
    use octoii_client::rpc::WindowReply;

    #[test]
    fn prepares_every_main_scene_through_the_shell() {
        for scene in [
            MainScene::Left,
            MainScene::Narrow,
            MainScene::Above,
            MainScene::Right,
            MainScene::Below,
            MainScene::Agent,
            MainScene::Palette,
            MainScene::Activity,
        ] {
            let mut driver = HeadlessDriver::default();
            let (definition, mount) = application(scene, ColorScheme::Dark);
            let window = driver.launch(definition).unwrap()[0];
            driver
                .dispatch(
                    window,
                    Input::Host(HostReply::ChromeChanged(WindowChrome {
                        titlebar_height: 28.,
                        traffic_light_rect: Some(Rect::new(16., 14., 60., 14.)),
                        leading_inset: 76.,
                        trailing_inset: 0.,
                    })),
                )
                .unwrap();
            prepare(&mount, driver.app_mut(), window, scene).unwrap_or_else(|error| {
                panic!("{scene:?}: {error}");
            });
            let (reply, _) =
                chrome::display_command(&mount, driver.app_mut(), window, WindowCommand::Status)
                    .unwrap();
            let WindowReply::Status(status) = reply else {
                panic!("{scene:?}: no window status");
            };
            assert_eq!(
                status.pane.unwrap().kind,
                BlockKind::Agent(MAIN),
                "{scene:?}"
            );
            assert_eq!(
                status.panes.len(),
                if scene == MainScene::Agent { 1 } else { 3 }
            );

            let runtime = driver.app().runtime().window(window).unwrap();
            let tree = runtime.tree();
            let bounds = |id| {
                let [node] = tree.test_ids(id) else {
                    panic!("{scene:?}: expected one {id}");
                };
                runtime.devtools_node_bounds(*node).unwrap()
            };
            let canvas = bounds("workspace-canvas");
            match scene {
                MainScene::Above => assert!(bounds("window-chrome").y < canvas.y),
                MainScene::Below => assert!(bounds("window-chrome").y > canvas.y),
                MainScene::Right => assert!(bounds("session-sidebar").x > canvas.x),
                _ => assert!(bounds("session-sidebar").x < canvas.x),
            }
            assert_eq!(tree.test_ids("entry-open-diff").len(), 1, "{scene:?}");
            match scene {
                MainScene::Narrow => {
                    assert_eq!(bounds("session-sidebar").w, 160.);
                    assert_eq!(tree.test_ids("toolbar-overflow-menu").len(), 1);
                }
                MainScene::Palette => assert_eq!(tree.test_ids("command-palette").len(), 1),
                MainScene::Activity => assert_eq!(tree.test_ids("activity-popover").len(), 1),
                MainScene::Agent => {
                    let [node] = tree.test_ids("agent-composer-input") else {
                        panic!("Agent Composer is missing");
                    };
                    assert_eq!(tree.editor(*node).unwrap().value(), DRAFT);
                }
                _ => {}
            }
        }
    }
}
