use std::{sync::Arc, time::Duration};

use octoii_core::{
    AccessMode, DriverKind, EntryBody, EntryId, EntryKey, HostId, MessageRole, ProcEntry, ProcId,
    ProcKind, ProcState, RunId, SessionId, WorkMode,
};
use tokio::sync::mpsc;

use super::*;

fn fixture_proc() -> ProcRecord {
    ProcRecord {
        id: ProcId([1; 16]),
        instance_gen: 1,
        display_ref: "p1".into(),
        name: None,
        depth: 0,
        budget: Default::default(),
        isolation: Default::default(),
        session_id: SessionId([2; 16]),
        kind: ProcKind::Agent,
        spawned_by: None,
        host: HostId([3; 32]),
        driver: DriverKind::Builtin,
        provider_binding: None,
        account_source: Default::default(),
        access_mode: AccessMode::Full,
        work_mode: WorkMode::Execute,
        state: ProcState::Idle,
        cwd_hint: String::new(),
        created_ms: 1,
        exited_ms: None,
    }
}

fn entry(id: &str, role: MessageRole, markdown: String) -> ProcEntry {
    ProcEntry {
        key: EntryKey {
            run_id: RunId("run".into()),
            entry_id: EntryId(id.into()),
        },
        revision: 1,
        dispatch_id: None,
        timestamp_ms: None,
        body: EntryBody::Message {
            role,
            markdown,
            attachments: Vec::new(),
        },
    }
}

fn committed_update(entry: ProcEntry) -> Update {
    Update::Committed(Box::new(entry))
}

struct Harness {
    model: Model,
    keys: Keys,
    outgoing: Sender<Command>,
    incoming: Receiver<Command>,
}

impl Harness {
    fn new() -> Self {
        let (outgoing, incoming) = mpsc::channel(1);
        Self {
            model: Model::new(fixture_proc()),
            keys: Keys::default(),
            outgoing,
            incoming,
        }
    }

    fn input(&mut self, bytes: &[u8]) {
        for key in self.keys.feed(bytes) {
            assert!(self.model.key(key, &self.outgoing));
        }
    }

    fn update(&mut self, update: Update) -> Option<String> {
        self.model.update(update, Duration::from_millis(20))
    }

    fn footer(&self) -> String {
        self.model.footer(79, 13).rows.join("\n")
    }

    fn sent(&mut self) -> Option<String> {
        self.incoming
            .try_recv()
            .ok()
            .map(|Command::Send(text)| text)
    }
}

#[test]
fn host_drains_ordered_native_history_before_exit() {
    let mut model = Model::new(fixture_proc());
    let mut screen = Screen::new(Vec::new()).unwrap();
    let start = Instant::now();
    screen.paint(model.footer(79, 13)).unwrap();
    let long = (0..310)
        .map(|row| format!("LongHistory{row:03}\n"))
        .collect();
    assert!(
        present(
            committed_update(entry("long", MessageRole::User, long)),
            &mut model,
            &mut screen,
            start
        )
        .unwrap()
    );
    for row in 0..25 {
        let part = format!("FinalHistory{row:03}");
        assert!(
            present(
                committed_update(entry(&part, MessageRole::User, part.clone())),
                &mut model,
                &mut screen,
                start
            )
            .unwrap()
        );
        screen.paint(model.footer(79, 13)).unwrap();
    }
    assert!(!present(Update::End, &mut model, &mut screen, start).unwrap());
    let wire = String::from_utf8_lossy(&screen.output);
    for mode in ["\x1b[?1049h", "\x1b[?1049l", "\x1b[?1000h", "\x1b[?1006h"] {
        assert!(!wire.contains(mode));
    }
    for text in [
        "LongHistory000",
        "LongHistory309",
        "FinalHistory000",
        "FinalHistory024",
    ] {
        assert_eq!(wire.matches(text).count(), 1, "{text}");
    }
    assert!(wire.find("LongHistory309").unwrap() < wire.find("FinalHistory000").unwrap());
    assert!(wire.find("FinalHistory000").unwrap() < wire.find("FinalHistory024").unwrap());
}

#[test]
fn edited_confirmation_and_failed_receipt_require_a_new_explicit_send() {
    let mut host = Harness::new();
    host.input(b"first\r\r");
    assert!(host.sent().is_none());
    host.input(b" edited\x13");
    assert!(host.sent().is_none());
    host.input(b"\r\x13");
    assert_eq!(host.sent().as_deref(), Some("first edited"));
    host.update(Update::Receipt(Err("Rejected".into())));
    host.input(b"\x13");
    assert!(host.sent().is_none());
    host.input(b"\r\x13");
    assert_eq!(host.sent().as_deref(), Some("first edited"));
}

#[test]
fn commit_retires_its_live_tail_and_references_follow_proc_status() {
    let mut host = Harness::new();
    let preview = entry("ref", MessageRole::Assistant, "PreviewTail".into());
    host.update(Update::Live(vec![preview]));
    assert!(host.footer().contains("PreviewTail"));
    let committed = entry(
        "ref",
        MessageRole::Assistant,
        "DurableRef\n\n:::ref proc=p1\n:::\n".into(),
    );
    let history = host.update(committed_update(committed)).unwrap();
    let before = host.footer();
    assert!(!before.contains("PreviewTail"));
    assert!(before.contains("p1 · Idle"), "{before}");
    let mut running = fixture_proc();
    running.state = ProcState::Running;
    host.update(Update::Procs(Arc::from([running])));
    let after = host.footer();
    assert!(after.contains("p1 · Working"), "{after}");
    assert_eq!(history.matches("DurableRef").count(), 1);
}

#[test]
fn choices_prefer_recent_entries_and_invalidate_revised_offers() {
    let mut host = Harness::new();
    let directive =
        |label: &str| format!(":::choice id=reply mode=multi\n- [a] {label}\n- [b] Second\n:::\n");
    for (key, label) in [("old", "Old"), ("new", "Recent")] {
        host.update(committed_update(entry(
            key,
            MessageRole::Assistant,
            directive(label),
        )));
    }
    host.input(b"\t \x1b[B \r");
    assert!(host.sent().is_none());
    host.update(committed_update(entry(
        "new",
        MessageRole::Assistant,
        directive("Revised"),
    )));
    host.input(b"\x13");
    assert!(host.sent().is_none());
    host.input(b"\t\r\x13");
    let text = host.sent().unwrap();
    assert!(text.starts_with("Choice reply: [a], [b]"));
    host.update(Update::Receipt(Ok(())));
    assert!(host.footer().contains("Old"));
}

#[test]
fn a_split_paste_and_terminal_control_string_cannot_confirm_a_draft() {
    let mut host = Harness::new();
    host.input(b"\x1b[20");
    host.input(b"0~one\r\x13two\x1b[20");
    host.input(b"1~");
    host.input(b"\r\x1b]52;c;ignored\x13\x07");
    assert!(host.sent().is_none());
    host.input(b"\x13");
    assert_eq!(host.sent().as_deref(), Some("one\ntwo"));
}
