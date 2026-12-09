use std::{
    fmt::Write as _,
    io::{self, IsTerminal, Write},
    sync::Arc,
    time::Duration,
};

use serde::Serialize;
use tokio::sync::mpsc;
use {octoii_client::client::OctoiiClient, octoii_protocol::rpc::EntryFrame};
use {
    octoii_core::{
        EntryApply, EntryDelta, EntryPosition, EntryProjection, ProcEntry, ProcInstance,
        ProcRecord, ProcRef, SendReceipt,
    },
    octoii_protocol::syscall::{Syscall, SyscallReply},
};

use crate::{Result, commands::invalid_reply};

mod directives;
mod inline;

const RETRY: Duration = Duration::from_millis(250);

pub(super) enum Update {
    Committed(Box<ProcEntry>),
    Live(Vec<ProcEntry>),
    Procs(Arc<[ProcRecord]>),
    Status(String),
    Receipt(std::result::Result<(), String>),
    End,
}

pub(super) enum Command {
    Send(String),
}

enum Event {
    Live(EntryDelta),
    Committed { seq: u64, item: ProcEntry },
    Resync,
}

pub(super) async fn run(
    client: &OctoiiClient,
    target: ProcRef,
    after: Option<u64>,
    json: bool,
) -> Result<()> {
    let outcome = if !json && io::stdin().is_terminal() && io::stdout().is_terminal() {
        interactive(client, target, after).await
    } else {
        machine(client, target, after, &mut io::stdout()).await
    };
    match outcome {
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe) =>
        {
            Ok(())
        }
        Err(error) => Err(io::Error::other(clean(&error.to_string())).into()),
        Ok(()) => Ok(()),
    }
}

async fn watched_proc(client: &OctoiiClient, target: ProcRef) -> Result<ProcRecord> {
    let SyscallReply::Process(proc) = client.call_syscall(Syscall::Get { target }).await? else {
        return Err(invalid_reply());
    };
    if !proc.driver.has_entries() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "proc watch requires a structured process. For a PTY use proc attach.",
        )
        .into());
    }
    Ok(proc)
}

async fn follow(
    client: &OctoiiClient,
    instance: ProcInstance,
    mut after: Option<u64>,
    mut emit: impl AsyncFnMut(Event, &EntryProjection) -> Result<()>,
) -> Result<()> {
    let mut projection = EntryProjection::default();
    loop {
        let mut frames = client.observe_entries(instance, after).await?;
        loop {
            match frames.next_frame().await? {
                Some(EntryFrame::Live(delta)) => match projection.apply_live(delta.clone()) {
                    EntryApply::Updated => emit(Event::Live(delta), &projection).await?,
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
                        emit(Event::Committed { seq, item }, &projection).await?;
                    }
                }
                Some(EntryFrame::ResyncRequired) => break,
                Some(EntryFrame::ActiveTurn(_)) => return Err(invalid_reply()),
                Some(EntryFrame::Ended) => return Ok(()),
                Some(EntryFrame::ColdGap) => {
                    return Err(
                        io::Error::other("Older entries are unavailable in this snapshot").into(),
                    );
                }
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "The entry stream ended before final delivery",
                    )
                    .into());
                }
            }
        }
        projection.discard_live();
        emit(Event::Resync, &projection).await?;
        tokio::time::sleep(RETRY).await;
    }
}

async fn machine(
    client: &OctoiiClient,
    target: ProcRef,
    after: Option<u64>,
    output: &mut impl Write,
) -> Result<()> {
    let proc = watched_proc(client, target).await?;
    follow(client, proc.instance(), after, async |event, _| {
        match event {
            Event::Live(delta) => write_json_line(output, &LiveEntry { live: &delta })?,
            Event::Committed { seq, item } => write_json(output, seq, &item)?,
            Event::Resync => write_json_line(
                output,
                &ResyncEvent {
                    resync_required: true,
                },
            )?,
        }
        output.flush()?;
        Ok(())
    })
    .await
}

async fn interactive(client: &OctoiiClient, target: ProcRef, after: Option<u64>) -> Result<()> {
    let proc = watched_proc(client, target).await?;
    let instance = proc.instance();
    let host_proc = proc.clone();
    let (updates, incoming) = mpsc::channel(32);
    let (commands, outgoing) = mpsc::channel(8);
    send_update(&updates, Update::Procs(Arc::from([proc.clone()]))).await?;
    let host = inline::run(host_proc, incoming, commands);

    let stream = async {
        let result = follow(client, instance, after, async |event, projection| {
            let update = match event {
                Event::Committed { item, .. } => Update::Committed(Box::new(item)),
                Event::Live(_) => {
                    // Only the newest items belong in a small live zone. The
                    // full entries still go to native history after commit.
                    let entries: Vec<_> = projection.provisional_entries().collect();
                    let start = entries.len().saturating_sub(12);
                    Update::Live(
                        entries[start..]
                            .iter()
                            .map(|entry| (*entry).clone())
                            .collect(),
                    )
                }
                Event::Resync => Update::Live(Vec::new()),
            };
            send_update(&updates, update).await
        })
        .await;
        if let Err(error) = &result {
            let _ = send_update(&updates, Update::Status(clean(&error.to_string()))).await;
        }
        let _ = send_update(&updates, Update::End).await;
        result
    };
    let input = handle_commands(client, instance, outgoing, &updates);
    let status = track_procs(client, proc, &updates);
    tokio::pin!(stream, input, status, host);
    // The stream owns its partial reads. Other input and polling futures can
    // run while it is quiet without cancelling a frame read.
    tokio::select! {
        biased;
        result = &mut stream => {
            host.await?;
            result
        }
        result = &mut host => Ok(result?),
        () = &mut input => Ok(host.await?),
        () = &mut status => Ok(host.await?),
    }
}

async fn send_update(channel: &mpsc::Sender<Update>, update: Update) -> Result<()> {
    channel.send(update).await.map_err(|_| {
        io::Error::new(io::ErrorKind::BrokenPipe, "Terminal companion has closed").into()
    })
}

async fn handle_commands(
    client: &OctoiiClient,
    instance: ProcInstance,
    mut commands: mpsc::Receiver<Command>,
    updates: &mpsc::Sender<Update>,
) {
    while let Some(Command::Send(text)) = commands.recv().await {
        let receipt = match client
            .call_syscall(Syscall::Send {
                target: octoii_core::ProcTarget::Exact(instance),
                text,
                artifacts: vec![],
                fresh: false,
                wait: false,
            })
            .await
        {
            Ok(SyscallReply::Sent(SendReceipt::Queued)) => Ok(()),
            Ok(_) => Err("The process did not queue the input".into()),
            Err(error) => Err(clean(&error.to_string())),
        };
        if send_update(updates, Update::Receipt(receipt))
            .await
            .is_err()
        {
            break;
        }
    }
}

async fn track_procs(client: &OctoiiClient, proc: ProcRecord, updates: &mpsc::Sender<Update>) {
    let mut previous = vec![proc.clone()];
    let mut poll = tokio::time::interval(Duration::from_secs(1));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        poll.tick().await;
        let reply = client
            .call_syscall(Syscall::List {
                session: Some(proc.session_id),
            })
            .await;
        let Ok(SyscallReply::Processes(records)) = reply else {
            continue;
        };
        let records: Vec<_> = records
            .into_iter()
            .filter(|record| record.session_id == proc.session_id)
            .collect();
        if records != previous {
            if send_update(updates, Update::Procs(Arc::from(records.clone())))
                .await
                .is_err()
            {
                return;
            }
            previous = records;
        }
    }
}

#[derive(Serialize)]
struct CommittedEntry<'a> {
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
    write_json_line(output, &CommittedEntry { seq, item })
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

fn clean(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{DriverKind, EntryBody, EntryId, EntryKey, MessageRole, RunId};
    #[test]
    fn json_preserves_the_event_without_writing_raw_terminal_controls() {
        let item = ProcEntry {
            key: EntryKey {
                run_id: RunId("run".into()),
                entry_id: EntryId("message".into()),
            },
            dispatch_id: None,
            revision: 1,
            timestamp_ms: None,
            body: EntryBody::Message {
                role: MessageRole::Assistant,
                markdown: "é\n\x1b[?1049h\u{009d}52;clipboard".into(),
                attachments: Vec::new(),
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
    async fn composer_delivers_to_the_watched_generation_and_accepts_only_a_queued_receipt() {
        use octoii_core::ProcId;
        use {
            octoii_client::transport::{read_frame, write_frame},
            octoii_protocol::rpc::{RpcCall, RpcCredential, RpcFrame, RpcRequest},
        };

        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let socket = directory.path().join("p.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let client = OctoiiClient::new(socket, RpcCredential::Host([7; 32]));
        let instance = ProcInstance {
            proc_id: ProcId([9; 16]),
            instance_gen: 8,
        };
        let (commands, incoming) = mpsc::channel(2);
        let (updates, mut outgoing) = mpsc::channel(2);
        let request = "Choice branch: [review]";
        commands.send(Command::Send(request.into())).await.unwrap();
        commands.send(Command::Send(request.into())).await.unwrap();
        drop(commands);
        let daemon = async {
            for receipt in [SendReceipt::Written, SendReceipt::Queued] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let received: RpcRequest = read_frame(&mut stream).await.unwrap();
                assert!(
                    received.call
                        == RpcCall::Syscall(Box::new(Syscall::Send {
                            target: octoii_core::ProcTarget::Exact(instance),
                            text: request.into(),
                            artifacts: vec![],
                            fresh: false,
                            wait: false,
                        }))
                );
                write_frame(
                    &mut stream,
                    &RpcFrame::syscall(Ok(SyscallReply::Sent(receipt))),
                )
                .await
                .unwrap();
            }
        };
        tokio::join!(
            handle_commands(&client, instance, incoming, &updates),
            daemon
        );
        assert!(matches!(
            outgoing.recv().await,
            Some(Update::Receipt(Err(_)))
        ));
        assert!(matches!(
            outgoing.recv().await,
            Some(Update::Receipt(Ok(())))
        ));
    }

    #[tokio::test]
    async fn follows_live_updates_and_replays_committed_items_after_lag() {
        use octoii_core::{
            AccessMode, AccountSource, EntryPatch, HostId, ProcId, ProcKind, ProcRecord, ProcState,
            SessionId, WorkMode,
        };
        use {
            octoii_client::transport::{read_frame, write_frame},
            octoii_protocol::rpc::{RpcCall, RpcCredential, RpcFrame, RpcRequest},
        };

        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let socket = directory.path().join("p.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let client = OctoiiClient::new(socket, RpcCredential::Host([7; 32]));
        let proc = ProcRecord {
            id: ProcId([1; 16]),
            instance_gen: 4,
            display_ref: "p1".into(),
            name: Some("agent".into()),
            depth: 0,
            budget: Default::default(),
            isolation: Default::default(),
            session_id: SessionId([2; 16]),
            kind: ProcKind::Agent,
            spawned_by: None,
            host: HostId([3; 32]),
            driver: DriverKind::Builtin,
            provider_binding: None,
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
            timestamp_ms: None,
            body: EntryBody::Message {
                role: MessageRole::Assistant,
                markdown: id.into(),
                attachments: Vec::new(),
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
                    RpcCall::Syscall(Box::new(Syscall::Get {
                        target: alias.clone(),
                    })),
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
                    write_frame(&mut stream, &RpcFrame::Entry(Box::new(frame)))
                        .await
                        .unwrap();
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            let (_, result) = tokio::join!(
                responses,
                machine(&client, alias.clone(), Some(5), &mut output)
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
