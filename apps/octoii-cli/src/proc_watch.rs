use std::{
    fmt::Write as _,
    io::{self, Write},
    time::Duration,
};

use octoii_client::proc_os::ProcClient;
use octoii_core::proc_kernel::{
    DriverKind, ProcRecord, ProcRef, Syscall, SyscallReply, TranscriptContent, TranscriptItem,
    TranscriptStatus, WorkStep,
};
use serde::Serialize;

use super::{Result, invalid_reply};

const POLL: Duration = Duration::from_millis(250);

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
    let mut current = process(client, &target).await?;
    if matches!(current.driver, DriverKind::Pty { .. }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Use proc attach to watch a terminal process",
        )
        .into());
    }
    let instance = current.instance();
    let target = ProcRef {
        host: target.host,
        handle: instance.proc_id.to_string(),
    };
    let mut renderer = Renderer::default();
    loop {
        let SyscallReply::Transcript(page) = client
            .call(Syscall::Transcript {
                target: target.clone(),
                after,
            })
            .await?
        else {
            return Err(invalid_reply());
        };
        {
            for (seq, item) in page.items {
                if after.is_some_and(|last| seq <= last) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "The transcript cursor moved backward",
                    )
                    .into());
                }
                if json {
                    write_json(output, seq, &item)?;
                } else {
                    renderer.write_item(output, &item.content)?;
                }
                after = Some(seq);
            }
            if page.next_after.is_none() || page.cold_gap {
                renderer.flush_exploration(output)?;
            }
            output.flush()?;
        }
        if page.cold_gap {
            return Err(
                io::Error::other("Older transcript data is unavailable in this snapshot").into(),
            );
        }
        if let Some(end) = page.next_after {
            if after != Some(end) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid transcript page boundary",
                )
                .into());
            }
            continue;
        }
        if current.state.is_terminal() {
            return Ok(());
        }
        tokio::time::sleep(POLL).await;
        current = process(client, &target).await?;
        if current.instance() != instance {
            return Err(io::Error::other(
                "The process instance changed while following its transcript",
            )
            .into());
        }
    }
}

async fn process(client: &ProcClient, target: &ProcRef) -> Result<ProcRecord> {
    match client
        .call(Syscall::Get {
            target: target.clone(),
        })
        .await?
    {
        SyscallReply::Process(record) => Ok(record),
        _ => Err(invalid_reply()),
    }
}

#[derive(Serialize)]
struct Event<'a> {
    seq: u64,
    item: &'a TranscriptItem,
}

fn write_json(output: &mut impl Write, seq: u64, item: &TranscriptItem) -> Result<()> {
    let json = serde_json::to_string(&Event { seq, item })?;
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
}

impl Renderer {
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

    #[tokio::test]
    async fn follows_pages_and_drains_the_last_events_after_exit() {
        use octoii_client::{
            ipc::{read_frame, write_frame},
            proc_os::{Frame, ProcCredential, Request},
        };
        use octoii_core::proc_kernel::{
            AccessMode, AccountSource, HostId, ProcId, ProcKind, ProcState, SessionId,
            TranscriptPage, WorkMode,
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
        let target = ProcRef::local(proc.id.to_string());
        let terminal = ProcRecord {
            state: ProcState::Exited { code: Some(0) },
            ..proc.clone()
        };
        let page = |items, next_after| {
            SyscallReply::Transcript(TranscriptPage {
                items,
                next_after,
                cold_gap: false,
            })
        };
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
        let mut output = Vec::new();
        let responses = async {
            for (expected, reply) in [
                (
                    Syscall::Get {
                        target: alias.clone(),
                    },
                    SyscallReply::Process(proc),
                ),
                (
                    Syscall::Transcript {
                        target: target.clone(),
                        after: Some(5),
                    },
                    page(vec![(6, item("one"))], Some(6)),
                ),
                (
                    Syscall::Transcript {
                        target: target.clone(),
                        after: Some(6),
                    },
                    page(vec![], None),
                ),
                (
                    Syscall::Get {
                        target: target.clone(),
                    },
                    SyscallReply::Process(terminal),
                ),
                (
                    Syscall::Transcript {
                        target,
                        after: Some(6),
                    },
                    page(vec![(7, item("tail"))], None),
                ),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request: Request = read_frame(&mut stream).await.unwrap();
                assert_eq!(request.syscall, expected);
                write_frame(&mut stream, &Frame::reply(Ok(reply)))
                    .await
                    .unwrap();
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
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["seq"], 6);
        assert_eq!(records[1]["seq"], 7);
    }
}
