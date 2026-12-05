use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use octara::prelude::*;
use octara_inspect::HeadlessDriver;
use octoii_client::ui_os::{BlockPlacement, ControlledBlock, DisplayCommand, PaneRef};
use octoii_core::proc_kernel::{
    BlockKind, BlockRef, ProcId, ProcInstance, PtySize, SessionId, TerminalAttachment,
    TerminalFrame, ViewerId,
};
use octoii_ui::stage::{DisplayMount, display_command};

use super::super::terminal::{FrameOutcome, TerminalPresentation, TerminalSnapshot};

fn terminal(id: u8) -> ControlledBlock {
    let session = SessionId([1; 16]);
    let proc_id = ProcId([id; 16]);
    let kind = BlockKind::Terminal(proc_id);
    ControlledBlock {
        pane: PaneRef {
            block: BlockRef::for_kind(session, &kind),
            kind,
            owner: ProcInstance { proc_id, instance_gen: 1 },
            source_cursor: serde_json::from_value(serde_json::json!({
                "volume": vec![1; 16], "epoch": 1, "seq": 1, "key_epoch": 1, "head_hash": vec![0; 32],
            })).unwrap(),
            recorded: None,
        },
        title: format!("Terminal {id}"),
        text: None,
    }
}

fn p95_ms(samples: &mut [Duration]) -> f64 {
    samples.sort_unstable();
    let index = (samples.len() * 95).div_ceil(100) - 1;
    samples[index].as_secs_f64() * 1000.
}

#[test]
#[ignore = "Apple Silicon Stage projection benchmark"]
fn stage_frame_telemetry_under_terminal_output() {
    let first = terminal(2);
    let second = terminal(3);
    let mut presentation = TerminalPresentation::start(&TerminalAttachment {
        target: first.pane.owner,
        viewer: ViewerId(1),
        attachment_gen: 1,
        owner_epoch: None,
        size: PtySize {
            cols: 120,
            rows: 40,
        },
        stream_offset: 0,
        ansi: b"\x1b[2J\x1b[H".to_vec(),
    })
    .unwrap();
    let signal = Rc::new(Cell::<Option<Signal<TerminalSnapshot>>>::new(None));
    let display = DisplayMount::default().with_terminal({
        let signal = signal.clone();
        let initial = presentation.snapshot();
        move |b, _| {
            let screen = b.signal(initial.clone());
            signal.set(Some(screen));
            vstack().child(keyed(
                move |r| Screen(r.get(screen)),
                move |_, screen| screen.0.view(),
            ))
        }
    });
    let mut driver = HeadlessDriver::default();
    driver.app_mut().runtime_mut().enable_frame_telemetry();
    let window = driver
        .launch(octoii_ui::app_with_display(display.clone()))
        .unwrap()[0];
    display_command(
        &display,
        driver.app_mut(),
        window,
        DisplayCommand::Open {
            block: first.clone(),
            place: BlockPlacement::Replace,
            scope: None,
            focus: false,
        },
    )
    .unwrap();
    display_command(
        &display,
        driver.app_mut(),
        window,
        DisplayCommand::StageFollow {
            enabled: true,
            scope: None,
            focus: false,
        },
    )
    .unwrap();

    let projected = |driver: &HeadlessDriver| {
        driver
            .app()
            .runtime()
            .window(window)
            .unwrap()
            .frame_telemetry()
            .unwrap()
            .snapshot()
            .frames
            .last()
            .unwrap()
            .revision
    };
    let mut follow = Vec::new();
    let mut toggle = Vec::new();
    let mut output = Vec::new();
    let fence = presentation.fence();
    let mut offset = 0;
    let line = b"\x1b[32mOctoii Stage frame benchmark sets representative terminal text and styles\x1b[0m\r\n";
    let bytes = line.repeat(1024);
    for index in 0..64 {
        let previous = projected(&driver);
        let started = Instant::now();
        let block = if index % 2 == 0 {
            second.clone()
        } else {
            first.clone()
        };
        display_command(
            &display,
            driver.app_mut(),
            window,
            DisplayCommand::FollowBlock(block),
        )
        .unwrap();
        follow.push(started.elapsed());
        assert_ne!(projected(&driver), previous);

        let started = Instant::now();
        let frame = TerminalFrame::Data {
            stream_offset: offset,
            bytes: bytes.clone(),
        };
        assert_eq!(presentation.apply(&fence, &frame), FrameOutcome::Applied);
        let screen = signal.get().unwrap();
        driver
            .app_mut()
            .update_window(window, |w| w.set(screen, presentation.snapshot()))
            .unwrap();
        output.push(started.elapsed());
        offset += bytes.len() as u64;

        for _ in 0..2 {
            let started = Instant::now();
            display_command(
                &display,
                driver.app_mut(),
                window,
                DisplayCommand::ToggleStage {
                    scope: None,
                    focus: false,
                },
            )
            .unwrap();
            toggle.push(started.elapsed());
        }
    }
    let telemetry = driver
        .app()
        .runtime()
        .window(window)
        .unwrap()
        .frame_telemetry()
        .unwrap()
        .snapshot();
    let mut projection: Vec<_> = telemetry
        .frames
        .iter()
        .filter_map(|frame| frame.stages.project)
        .collect();
    assert!(!projection.is_empty());
    println!(
        "Stage wall p95 {:.3} ms, Follow wall p95 {:.3} ms, VT feed + UI wall p95 {:.3} ms ({offset} bytes), Octara projection p95 {:.3} ms ({sample_count} telemetry frames)",
        p95_ms(&mut toggle),
        p95_ms(&mut follow),
        p95_ms(&mut output),
        p95_ms(&mut projection),
        sample_count = projection.len(),
    );
}

#[derive(PartialEq)]
struct Screen(TerminalSnapshot);

impl std::fmt::Display for Screen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("benchmark screen")
    }
}
