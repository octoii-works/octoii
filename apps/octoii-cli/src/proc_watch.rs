use std::{
    collections::BTreeMap,
    fmt::Write as _,
    io::{self, Write},
    time::Duration,
};

use octoii_client::proc_os::{ProcClient, TranscriptFrame};
use octoii_core::proc_kernel::{
    DriverKind, LiveDelta, MessageRole, ProcRef, Syscall, SyscallReply, TranscriptApply,
    TranscriptContent, TranscriptItem, TranscriptKey, TranscriptPosition, TranscriptProjection,
    TranscriptStatus, WorkStep,
};
use serde::Serialize;

use super::{Result, invalid_reply};

const RETRY: Duration = Duration::from_millis(250);

pub(super) async fn run(
    client: &ProcClient,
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
    client: &ProcClient,
    target: ProcRef,
    mut after: Option<u64>,
    json: bool,
    output: &mut impl Write,
) -> Result<()> {
    let SyscallReply::Process(proc) = client.call(Syscall::Get { target }).await? else {
        return Err(invalid_reply());
    };
    if matches!(proc.driver, DriverKind::Pty { .. }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Use proc attach to watch a terminal process",
        )
        .into());
    }
    let mut transcript = TranscriptProjection::default();
    let mut renderer = Renderer::default();
    loop {
        let mut frames = client.follow_transcript(proc.instance(), after).await?;
        loop {
            match frames.next_frame().await? {
                Some(TranscriptFrame::Live(delta)) => match transcript.apply_live(delta.clone()) {
                    TranscriptApply::Updated if json => {
                        write_json_line(output, &LiveEvent { live: &delta })?;
                    }
                    TranscriptApply::Updated => {
                        if let Some(item) = transcript.get(&delta.key) {
                            renderer.write_live(output, item)?;
                        }
                    }
                    TranscriptApply::Unchanged => {}
                    TranscriptApply::Gap => break,
                },
                Some(TranscriptFrame::Committed { seq, item }) => {
                    if after.is_some_and(|last| seq <= last) {
                        continue;
                    }
                    after = Some(seq);
                    let position = TranscriptPosition {
                        source_seq: seq,
                        item_offset: 0,
                    };
                    if transcript.apply_committed(position, item.clone())
                        == TranscriptApply::Updated
                    {
                        if json {
                            write_json(output, seq, &item)?;
                        } else {
                            renderer.write_committed(output, &item)?;
                        }
                    }
                }
                Some(TranscriptFrame::ResyncRequired) => break,
                Some(frame @ (TranscriptFrame::ColdGap | TranscriptFrame::Ended)) => {
                    renderer.finish_line(output)?;
                    renderer.flush_exploration(output)?;
                    output.flush()?;
                    if frame == TranscriptFrame::ColdGap {
                        return Err(io::Error::other(
                            "Older transcript data is unavailable in this snapshot",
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
                        "The transcript stream ended before final delivery",
                    )
                    .into());
                }
            }
            output.flush()?;
        }
        transcript.discard_live();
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
    item: &'a TranscriptItem,
}

#[derive(Serialize)]
struct LiveEvent<'a> {
    live: &'a LiveDelta,
}

#[derive(Serialize)]
struct ResyncEvent {
    resync_required: bool,
}

fn write_json(output: &mut impl Write, seq: u64, item: &TranscriptItem) -> Result<()> {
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
    printed: BTreeMap<TranscriptKey, String>,
    line: Option<TranscriptKey>,
}

impl Renderer {
    fn write_live(&mut self, output: &mut impl Write, item: &TranscriptItem) -> io::Result<()> {
        let TranscriptContent::Message {
            role: MessageRole::Assistant,
            markdown,
        } = &item.content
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

    fn write_committed(
        &mut self,
        output: &mut impl Write,
        item: &TranscriptItem,
    ) -> io::Result<()> {
        if let Some(prefix) = self.printed.remove(&item.key)
            && let TranscriptContent::Message { markdown, .. } = &item.content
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
        self.write_item(output, &item.content)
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
            writeln!(output, "Exploration steps: {count}")?;
        }
        Ok(())
    }

    fn write_item(
        &mut self,
        output: &mut impl Write,
        content: &TranscriptContent,
    ) -> io::Result<()> {
        if let TranscriptContent::WorkStep(WorkStep::Explore { operations, .. }) = content {
            self.exploration += operations.len().max(1);
            return Ok(());
        }
        self.flush_exploration(output)?;
        match content {
            TranscriptContent::Message { markdown, .. } => writeln!(output, "{}", clean(markdown)),
            TranscriptContent::Reasoning { summary, .. } => {
                if let Some(summary) = summary.as_deref().and_then(|text| text.lines().next()) {
                    writeln!(output, "Reasoning · {}", clean(summary))?;
                }
                Ok(())
            }
            TranscriptContent::Plan(steps) => {
                for step in steps {
                    writeln!(output, "- {:?} · {}", step.state, clean(&step.label))?;
                }
                Ok(())
            }
            TranscriptContent::WorkStep(WorkStep::Command { label, state, .. }) => {
                writeln!(output, "Command · {:?} · {}", state, clean(label))
            }
            TranscriptContent::WorkStep(WorkStep::ToolCall { name, state, .. }) => {
                writeln!(output, "Tool · {:?} · {}", state, clean(name))
            }
            TranscriptContent::WorkStep(WorkStep::FileEdit { files, state, .. }) => {
                for file in files {
                    writeln!(output, "Edit · {:?} · {}", state, clean(&file.path))?;
                }
                Ok(())
            }
            TranscriptContent::WorkStep(WorkStep::Explore { .. }) => unreachable!("batched above"),
            TranscriptContent::Interaction(request) => {
                writeln!(output, "{:?} · {}", request.kind, clean(&request.summary))
            }
            TranscriptContent::ArtifactRef(artifact) => {
                writeln!(output, "Artifact · {}", clean(&artifact.title))
            }
            TranscriptContent::Status(TranscriptStatus::SubProc { label, .. }) => {
                writeln!(output, "Subprocess · {}", clean(label))
            }
            TranscriptContent::Status(TranscriptStatus::Notice { kind, summary }) => {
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
    use octoii_core::proc_kernel::{
        Exploration, ItemId, MessageRole, RunId, StepState, TranscriptKey,
    };

    #[test]
    fn batches_exploration_and_never_emits_terminal_controls_in_text() {
        let mut renderer = Renderer::default();
        let mut output = Vec::new();
        let read = TranscriptContent::WorkStep(WorkStep::Explore {
            operations: vec![Exploration::Read {
                path: "README.md".into(),
            }],
            state: StepState::Completed,
        });
        renderer.write_item(&mut output, &read).unwrap();
        renderer.write_item(&mut output, &read).unwrap();
        assert!(output.is_empty());
        renderer
            .write_item(
                &mut output,
                &TranscriptContent::Message {
                    role: MessageRole::Assistant,
                    markdown: "# Result\n\x1b[?1049h\u{009d}".into(),
                },
            )
            .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Exploration steps: 2\n# Result\n[?1049h\n"
        );
    }

    #[test]
    fn json_preserves_the_event_without_writing_raw_terminal_controls() {
        let item = TranscriptItem {
            key: TranscriptKey {
                run_id: RunId("run".into()),
                item_id: ItemId("message".into()),
            },
            dispatch_id: None,
            revision: 1,
            content: TranscriptContent::Message {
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
        let mut item = TranscriptItem {
            key: TranscriptKey {
                run_id: RunId("run".into()),
                item_id: ItemId("message".into()),
            },
            dispatch_id: None,
            revision: 1,
            content: TranscriptContent::Message {
                role: MessageRole::Assistant,
                markdown: "Live \u{1b}".into(),
            },
        };
        let mut output = Vec::new();
        let mut renderer = Renderer::default();
        renderer.write_live(&mut output, &item).unwrap();
        renderer.write_live(&mut output, &item).unwrap();
        assert_eq!(output, b"Live ");
        if let TranscriptContent::Message { markdown, .. } = &mut item.content {
            markdown.push_str("answer");
        }
        renderer.write_committed(&mut output, &item).unwrap();
        assert_eq!(output, b"Live answer\n");
    }

    #[tokio::test]
    async fn follows_live_updates_and_replays_committed_items_after_lag() {
        use octoii_client::{
            ipc::{read_frame, write_frame},
            proc_os::{Frame, ProcCredential, Request},
        };
        use octoii_core::proc_kernel::{
            AccessMode, AccountSource, HostId, ProcId, ProcKind, ProcRecord, ProcState, SessionId,
            TranscriptDelta, WorkMode,
        };

        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let socket = directory.path().join("p.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let client = ProcClient::new(socket, ProcCredential::Host([7; 32]));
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
        let item = |id: &str| TranscriptItem {
            key: TranscriptKey {
                run_id: RunId("run".into()),
                item_id: ItemId(id.into()),
            },
            dispatch_id: None,
            revision: 1,
            content: TranscriptContent::Message {
                role: MessageRole::Assistant,
                markdown: id.into(),
            },
        };
        let late = LiveDelta {
            key: item("tail").key,
            dispatch_id: None,
            revision: 5,
            update: TranscriptDelta::Replace(item("preview").content),
        };
        let mut output = Vec::new();
        let responses = async {
            for (expected, reply, frames) in [
                (
                    Syscall::Get {
                        target: alias.clone(),
                    },
                    SyscallReply::Process(proc),
                    Vec::new(),
                ),
                (
                    Syscall::FollowTranscript {
                        target,
                        after: Some(5),
                    },
                    SyscallReply::Ack,
                    vec![
                        TranscriptFrame::Committed {
                            seq: 6,
                            item: item("one"),
                        },
                        TranscriptFrame::Live(late.clone()),
                        TranscriptFrame::ResyncRequired,
                    ],
                ),
                (
                    Syscall::FollowTranscript {
                        target,
                        after: Some(6),
                    },
                    SyscallReply::Ack,
                    vec![
                        TranscriptFrame::Committed {
                            seq: 6,
                            item: item("one"),
                        },
                        TranscriptFrame::Committed {
                            seq: 7,
                            item: item("tail"),
                        },
                        TranscriptFrame::Live(late.clone()),
                        TranscriptFrame::Ended,
                    ],
                ),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request: Request = read_frame(&mut stream).await.unwrap();
                assert_eq!(request.syscall, expected);
                write_frame(&mut stream, &Frame::reply(Ok(reply)))
                    .await
                    .unwrap();
                for frame in frames {
                    write_frame(&mut stream, &Frame::Transcript(frame))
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
