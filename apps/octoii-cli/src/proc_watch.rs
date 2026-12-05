use std::{
    collections::BTreeMap,
    fmt::Write as _,
    io::{self, Write},
    time::Duration,
};

use octoii_client::rpc::{EntryFrame, OctoiiClient};
use octoii_core::{
    DriverKind, EntryApply, EntryBody, EntryDelta, EntryKey, EntryPosition, EntryProjection,
    MessageRole, ProcAction, ProcEntry, ProcRef, StatusEntry, Syscall, SyscallReply,
};
use serde::Serialize;

use super::{Result, invalid_reply};

const RETRY: Duration = Duration::from_millis(250);

pub(super) async fn run(
    client: &OctoiiClient,
    target: ProcRef,
    after: Option<u64>,
    json: bool,
) -> Result<()> {
    match follow(client, target, after, json, &mut io::stdout()).await {
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe) =>
        {
            Ok(())
        }
        result => result,
    }
}

async fn follow(
    client: &OctoiiClient,
    target: ProcRef,
    mut after: Option<u64>,
    json: bool,
    output: &mut impl Write,
) -> Result<()> {
    let SyscallReply::Process(proc) = client.call_syscall(Syscall::Get { target }).await? else {
        return Err(invalid_reply());
    };
    if matches!(proc.driver, DriverKind::Pty { .. }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Use proc attach to watch a terminal process",
        )
        .into());
    }
    let mut projection = EntryProjection::default();
    let mut renderer = Renderer::default();
    loop {
        let mut frames = client.observe_entries(proc.instance(), after).await?;
        loop {
            match frames.next_frame().await? {
                Some(EntryFrame::Live(delta)) => match projection.apply_live(delta.clone()) {
                    EntryApply::Updated if json => {
                        write_json_line(output, &LiveEntry { live: &delta })?;
                    }
                    EntryApply::Updated => {
                        if let Some(item) = projection.get(&delta.key) {
                            renderer.write_live(output, item)?;
                        }
                    }
                    EntryApply::Unchanged => {}
                    EntryApply::Gap => break,
                },
                Some(EntryFrame::Committed { seq, item }) => {
                    if after.is_some_and(|last| seq <= last) {
                        continue;
                    }
                    after = Some(seq);
                    let position = EntryPosition {
                        source_seq: seq,
                        entry_offset: 0,
                    };
                    if projection.apply_committed(position, item.clone()) == EntryApply::Updated {
                        if json {
                            write_json(output, seq, &item)?;
                        } else {
                            renderer.write_committed(output, &item)?;
                        }
                    }
                }
                Some(EntryFrame::ResyncRequired) => break,
                Some(frame @ (EntryFrame::ColdGap | EntryFrame::Ended)) => {
                    renderer.finish_line(output)?;
                    renderer.flush_exploration(output)?;
                    output.flush()?;
                    if frame == EntryFrame::ColdGap {
                        return Err(io::Error::other(
                            "Older entries is unavailable in this snapshot",
                        )
                        .into());
                    }
                    return Ok(());
                }
                None => {
                    renderer.finish_line(output)?;
                    output.flush()?;
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "The entry stream ended before final delivery",
                    )
                    .into());
                }
            }
            output.flush()?;
        }
        projection.discard_live();
        renderer.finish_line(output)?;
        if json {
            write_json_line(
                output,
                &ResyncEvent {
                    resync_required: true,
                },
            )?;
        }
        output.flush()?;
        tokio::time::sleep(RETRY).await;
    }
}

#[derive(Serialize)]
struct Event<'a> {
    seq: u64,
    item: &'a ProcEntry,
}

#[derive(Serialize)]
struct LiveEntry<'a> {
    live: &'a EntryDelta,
}

#[derive(Serialize)]
struct ResyncEvent {
    resync_required: bool,
}

fn write_json(output: &mut impl Write, seq: u64, item: &ProcEntry) -> Result<()> {
    write_json_line(output, &Event { seq, item })
}

fn write_json_line(output: &mut impl Write, event: &impl Serialize) -> Result<()> {
    let json = serde_json::to_string(event)?;
    let mut safe = String::with_capacity(json.len());
    for ch in json.chars() {
        if ch.is_control() {
            write!(safe, "\\u{:04x}", u32::from(ch))?;
        } else {
            safe.push(ch);
        }
    }
    writeln!(output, "{safe}")?;
    Ok(())
}

#[derive(Default)]
struct Renderer {
    exploration: usize,
    printed: BTreeMap<EntryKey, String>,
    line: Option<EntryKey>,
}

impl Renderer {
    fn write_live(&mut self, output: &mut impl Write, item: &ProcEntry) -> io::Result<()> {
        let EntryBody::Message {
            role: MessageRole::Assistant,
            markdown,
        } = &item.body
        else {
            return Ok(());
        };
        self.printed.retain(|key, _| key.run_id == item.key.run_id);
        let prefix = self.printed.get(&item.key).map_or("", String::as_str);
        let Some(suffix) = markdown
            .strip_prefix(prefix)
            .filter(|suffix| !suffix.is_empty())
        else {
            return Ok(());
        };
        if self.line.as_ref() != Some(&item.key) {
            self.finish_line(output)?;
            self.flush_exploration(output)?;
            self.line = Some(item.key.clone());
        }
        write!(output, "{}", clean(suffix))?;
        self.printed
            .entry(item.key.clone())
            .or_default()
            .push_str(suffix);
        Ok(())
    }

    fn write_committed(&mut self, output: &mut impl Write, item: &ProcEntry) -> io::Result<()> {
        if let Some(prefix) = self.printed.remove(&item.key)
            && let EntryBody::Message { markdown, .. } = &item.body
            && let Some(suffix) = markdown.strip_prefix(&prefix)
        {
            if !suffix.is_empty() {
                if self.line.as_ref() != Some(&item.key) {
                    self.finish_line(output)?;
                }
                writeln!(output, "{}", clean(suffix))?;
                self.line = None;
            } else if self.line.as_ref() == Some(&item.key) {
                self.finish_line(output)?;
            }
            return Ok(());
        }
        self.finish_line(output)?;
        self.write_body(output, &item.body)
    }

    fn finish_line(&mut self, output: &mut impl Write) -> io::Result<()> {
        if self.line.take().is_some() {
            writeln!(output)?;
        }
        Ok(())
    }

    fn flush_exploration(&mut self, output: &mut impl Write) -> io::Result<()> {
        let count = std::mem::take(&mut self.exploration);
        if count != 0 {
            writeln!(output, "InspectOp steps: {count}")?;
        }
        Ok(())
    }

    fn write_body(&mut self, output: &mut impl Write, body: &EntryBody) -> io::Result<()> {
        if let EntryBody::Action(ProcAction::Explore { operations, .. }) = body {
            self.exploration += operations.len().max(1);
            return Ok(());
        }
        self.flush_exploration(output)?;
        match body {
            EntryBody::Message { markdown, .. } => writeln!(output, "{}", clean(markdown)),
            EntryBody::Reasoning { summary, .. } => {
                if let Some(summary) = summary.as_deref().and_then(|text| text.lines().next()) {
                    writeln!(output, "Reasoning · {}", clean(summary))?;
                }
                Ok(())
            }
            EntryBody::Plan(steps) => {
                for step in steps {
                    writeln!(output, "- {:?} · {}", step.state, clean(&step.label))?;
                }
                Ok(())
            }
            EntryBody::Action(ProcAction::Command { label, state, .. }) => {
                writeln!(output, "Command · {:?} · {}", state, clean(label))
            }
            EntryBody::Action(ProcAction::ToolCall { name, state, .. }) => {
                writeln!(output, "Tool · {:?} · {}", state, clean(name))
            }
            EntryBody::Action(ProcAction::FileEdit { files, state, .. }) => {
                for file in files {
                    writeln!(output, "Edit · {:?} · {}", state, clean(&file.path))?;
                }
                Ok(())
            }
            EntryBody::Action(ProcAction::Explore { .. }) => unreachable!("batched above"),
            EntryBody::Interaction(request) => {
                writeln!(output, "{:?} · {}", request.kind, clean(&request.summary))
            }
            EntryBody::Artifact(artifact) => {
                writeln!(output, "Artifact · {}", clean(&artifact.title))
            }
            EntryBody::Status(StatusEntry::SubProc { label, .. }) => {
                writeln!(output, "Subprocess · {}", clean(label))
            }
            EntryBody::Status(StatusEntry::Notice { kind, summary }) => {
                writeln!(output, "{:?} · {}", kind, clean(summary))
            }
        }
    }
}

fn clean(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{EntryId, EntryKey, ExecState, InspectOp, MessageRole, RunId};

    #[test]
    fn batches_exploration_and_never_emits_terminal_controls_in_text() {
        let mut renderer = Renderer::default();
        let mut output = Vec::new();
        let read = EntryBody::Action(ProcAction::Explore {
            operations: vec![InspectOp::Read {
                path: "README.md".into(),
            }],
            state: ExecState::Completed,
        });
        renderer.write_body(&mut output, &read).unwrap();
        renderer.write_body(&mut output, &read).unwrap();
        assert!(output.is_empty());
        renderer
            .write_body(
                &mut output,
                &EntryBody::Message {
                    role: MessageRole::Assistant,
                    markdown: "# Result\n\x1b[?1049h\u{009d}".into(),
                },
            )
            .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "InspectOp steps: 2\n# Result\n[?1049h\n"
        );
    }

    #[test]
    fn json_preserves_the_event_without_writing_raw_terminal_controls() {
        let item = ProcEntry {
            key: EntryKey {
                run_id: RunId("run".into()),
                entry_id: EntryId("message".into()),
            },
            dispatch_id: None,
            revision: 1,
            body: EntryBody::Message {
                role: MessageRole::Assistant,
                markdown: "é\n\x1b[?1049h\u{009d}52;clipboard".into(),
            },
        };
        let mut output = Vec::new();
        write_json(&mut output, 7, &item).unwrap();
        let line = std::str::from_utf8(&output).unwrap();
        assert!(
            line.strip_suffix('\n')
                .unwrap()
                .chars()
                .all(|ch| !ch.is_control())
        );
        let decoded: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(decoded["seq"], 7);
        assert_eq!(decoded["item"], serde_json::to_value(item).unwrap());
    }

    #[test]
    fn renders_the_live_prefix_and_committed_suffix_once() {
        let mut item = ProcEntry {
            key: EntryKey {
                run_id: RunId("run".into()),
                entry_id: EntryId("message".into()),
            },
            dispatch_id: None,
            revision: 1,
            body: EntryBody::Message {
                role: MessageRole::Assistant,
                markdown: "Live \u{1b}".into(),
            },
        };
        let mut output = Vec::new();
        let mut renderer = Renderer::default();
        renderer.write_live(&mut output, &item).unwrap();
        renderer.write_live(&mut output, &item).unwrap();
        assert_eq!(output, b"Live ");
        if let EntryBody::Message { markdown, .. } = &mut item.body {
            markdown.push_str("answer");
        }
        renderer.write_committed(&mut output, &item).unwrap();
        assert_eq!(output, b"Live answer\n");
    }

    #[tokio::test]
    async fn follows_live_updates_and_replays_committed_items_after_lag() {
        use octoii_client::{
            ipc::{read_frame, write_frame},
            rpc::{RpcCall, RpcCredential, RpcFrame, RpcRequest},
        };
        use octoii_core::{
            AccessMode, AccountSource, EntryPatch, HostId, ProcId, ProcKind, ProcRecord, ProcState,
            SessionId, WorkMode,
        };

        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let socket = directory.path().join("p.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let client = OctoiiClient::new(socket, RpcCredential::Host([7; 32]));
        let proc = ProcRecord {
            id: ProcId([1; 16]),
            instance_gen: 4,
            display_ref: "p1".into(),
            alias: Some("agent".into()),
            session_id: SessionId([2; 16]),
            kind: ProcKind::Agent,
            spawned_by: None,
            host: HostId([3; 32]),
            driver: DriverKind::Builtin,
            account_source: AccountSource::Default,
            access_mode: AccessMode::Ask,
            work_mode: WorkMode::Execute,
            state: ProcState::Idle,
            cwd_hint: String::new(),
            created_ms: 1,
            exited_ms: None,
        };
        let alias = ProcRef::local("agent");
        let target = proc.instance();
        let item = |id: &str| ProcEntry {
            key: EntryKey {
                run_id: RunId("run".into()),
                entry_id: EntryId(id.into()),
            },
            dispatch_id: None,
            revision: 1,
            body: EntryBody::Message {
                role: MessageRole::Assistant,
                markdown: id.into(),
            },
        };
        let late = EntryDelta {
            key: item("tail").key,
            dispatch_id: None,
            revision: 5,
            update: EntryPatch::Replace(item("preview").body),
        };
        let mut output = Vec::new();
        let responses = async {
            for (expected, reply, frames) in [
                (
                    RpcCall::Syscall(Syscall::Get {
                        target: alias.clone(),
                    }),
                    SyscallReply::Process(proc),
                    Vec::new(),
                ),
                (
                    RpcCall::ObserveEntries {
                        target,
                        after: Some(5),
                    },
                    SyscallReply::Ack,
                    vec![
                        EntryFrame::Committed {
                            seq: 6,
                            item: item("one"),
                        },
                        EntryFrame::Live(late.clone()),
                        EntryFrame::ResyncRequired,
                    ],
                ),
                (
                    RpcCall::ObserveEntries {
                        target,
                        after: Some(6),
                    },
                    SyscallReply::Ack,
                    vec![
                        EntryFrame::Committed {
                            seq: 6,
                            item: item("one"),
                        },
                        EntryFrame::Committed {
                            seq: 7,
                            item: item("tail"),
                        },
                        EntryFrame::Live(late.clone()),
                        EntryFrame::Ended,
                    ],
                ),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request: RpcRequest = read_frame(&mut stream).await.unwrap();
                assert!(request.call == expected);
                write_frame(&mut stream, &RpcFrame::syscall(Ok(reply)))
                    .await
                    .unwrap();
                for frame in frames {
                    write_frame(&mut stream, &RpcFrame::Entry(frame))
                        .await
                        .unwrap();
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            let (_, result) = tokio::join!(
                responses,
                follow(&client, alias.clone(), Some(5), true, &mut output)
            );
            result.unwrap();
        })
        .await
        .unwrap();
        let records: Vec<serde_json::Value> = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 4);
        assert_eq!(records[0]["seq"], 6);
        assert_eq!(records[1]["live"], serde_json::to_value(late).unwrap());
        assert_eq!(records[2]["resync_required"], true);
        assert_eq!(records[3]["seq"], 7);
    }
}
