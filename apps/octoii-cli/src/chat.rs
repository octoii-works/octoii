use std::{
    collections::VecDeque,
    future::Future,
    io::{self, BufRead, IsTerminal, Write},
    path::Path,
};

use clap::Args;
use octoii_client::{DeviceId, ReadProfile, RuntimeHandle, TurnOutcome, ipc::TurnOptions};
use octoii_core::{
    agent::{
        ApprovalDecision, ApprovalIntent, ApprovalKind, InboxItem, MessagePart, ThreadEvent,
        UserMessage,
    },
    stream::{LiveEvent, LiveRecvError, LiveSubscription},
};

use crate::{Result, connect_with_options};

#[derive(Args)]
pub(crate) struct Chat {
    thread_id: String,
    message: Option<String>,
    /// Save inputs for a later execution session.
    #[arg(long)]
    queue: bool,
    /// Coordinate live execution through this sync hub.
    #[arg(long, conflicts_with = "queue", value_name = "URL")]
    hub: Option<String>,
    #[arg(long)]
    reviewer_model: Option<String>,
}

impl Chat {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        let runtime = connect_with_options(
            directory,
            TurnOptions {
                hub: self.hub,
                reviewer_model: self.reviewer_model,
            },
        )
        .await?;
        let mode = if self.queue {
            InteractionMode::Queued
        } else {
            InteractionMode::Live
        };
        interact(directory, &runtime, &self.thread_id, self.message, mode).await
    }
}

enum InteractionMode {
    Queued,
    Live,
}

enum Input {
    Item(InboxItem),
    Approval {
        id: String,
        decision: ApprovalDecision,
        answer: Option<String>,
    },
    Exit,
    Skip,
}

async fn interact(
    directory: &Path,
    runtime: &RuntimeHandle,
    thread: &str,
    message: Option<String>,
    mode: InteractionMode,
) -> Result<()> {
    let device = runtime.device_id();
    if let Some(input) = message {
        return handle_input(runtime, thread, parse_input(&input, device)?, &mode)
            .await
            .map(|_| ());
    }
    for (_, event) in ReadProfile::open(directory).await?.history(thread).await? {
        show_event(&event);
    }
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    loop {
        if stdin.is_terminal() {
            print!("> ");
            io::stdout().flush()?;
        }
        let Some(line) = lines.next().transpose()? else {
            return Ok(());
        };
        let input = parse_input(&line, device)?;
        match handle_input(runtime, thread, input, &mode).await {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) if error.is::<TurnFailed>() => eprintln!("{error}"),
            Err(error) => return Err(error),
        }
    }
}

fn parse_input(text: &str, device: DeviceId) -> Result<Input> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(Input::Skip);
    }
    let (command, args) = text.split_once(' ').unwrap_or((text, ""));
    let message = |value: &str| UserMessage {
        parts: vec![MessagePart::Content(octoii_core::llm::InputContent::text(
            value,
        ))],
        active_view: None,
        sender_device: device,
    };
    let item = match command {
        "/exit" | "/quit" => return Ok(Input::Exit),
        "/cancel" => InboxItem::Cancel,
        "/steer" if !args.is_empty() => InboxItem::Steer(message(args)),
        "/steer" => {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "usage /steer TEXT").into());
        }
        "/approve" | "/always" | "/deny" => {
            let (id, answer) = args.split_once(' ').unwrap_or((args, ""));
            if id.is_empty() {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidInput, "provide the approval ID").into(),
                );
            }
            let decision = match command {
                "/approve" => ApprovalDecision::Approve,
                "/always" => ApprovalDecision::Always,
                _ => ApprovalDecision::Deny,
            };
            return Ok(Input::Approval {
                id: id.into(),
                decision,
                answer: (!answer.is_empty()).then(|| answer.into()),
            });
        }
        _ => InboxItem::SubmitMessage(message(text)),
    };
    Ok(Input::Item(item))
}

async fn handle_input(
    runtime: &RuntimeHandle,
    thread: &str,
    input: Input,
    mode: &InteractionMode,
) -> Result<bool> {
    match input {
        Input::Item(item) => match mode {
            InteractionMode::Queued => {
                runtime.queue(thread, item).await?;
                println!("Queued");
            }
            InteractionMode::Live => {
                stream_turn(runtime, thread, submit_item(runtime, thread, item)).await?;
            }
        },
        Input::Approval {
            id,
            decision,
            answer,
        } => {
            runtime.open_thread(thread).await?;
            let projection = runtime.reactive().snapshot();
            let pending = projection
                .threads
                .get(thread)
                .and_then(|thread| thread.pending_approval.as_ref())
                .filter(|pending| pending.id == id)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "no pending approval")
                })?;
            let intent = ApprovalIntent::respond(pending, decision, answer)?;
            match mode {
                InteractionMode::Queued => {
                    runtime.queue_approval(thread, intent).await?;
                    println!("Queued");
                }
                InteractionMode::Live => {
                    stream_turn(runtime, thread, runtime.resolve_approval(thread, intent)).await?;
                }
            }
        }
        Input::Exit => return Ok(false),
        Input::Skip => return Ok(true),
    }
    Ok(true)
}

#[derive(Default)]
struct StreamingOutput {
    current: String,
    completed: VecDeque<String>,
    reasoning: ReasoningLine,
}

#[derive(Default)]
enum ReasoningLine {
    #[default]
    Closed,
    Open,
}

impl StreamingOutput {
    fn close_reasoning(&mut self, diagnostics: &mut impl Write) -> io::Result<()> {
        if matches!(self.reasoning, ReasoningLine::Open) {
            writeln!(diagnostics)?;
            self.reasoning = ReasoningLine::Closed;
        }
        Ok(())
    }

    fn finish_line(
        &mut self,
        answer: &mut impl Write,
        diagnostics: &mut impl Write,
    ) -> io::Result<String> {
        self.close_reasoning(diagnostics)?;
        if !self.current.is_empty() {
            writeln!(answer)?;
        }
        Ok(std::mem::take(&mut self.current))
    }

    fn event(
        &mut self,
        event: LiveEvent,
        answer: &mut impl Write,
        diagnostics: &mut impl Write,
    ) -> io::Result<()> {
        match event {
            LiveEvent::TokenDelta(delta) => {
                self.close_reasoning(diagnostics)?;
                write!(answer, "{delta}")?;
                answer.flush()?;
                self.current.push_str(&delta);
            }
            LiveEvent::ReasoningDelta(delta) => {
                if matches!(self.reasoning, ReasoningLine::Closed) {
                    write!(diagnostics, "Reasoning · ")?;
                    self.reasoning = ReasoningLine::Open;
                }
                write!(diagnostics, "{delta}")?;
                diagnostics.flush()?;
            }
            LiveEvent::TokenReplacement(text) => {
                self.close_reasoning(diagnostics)?;
                writeln!(answer, "\nUpdated answer")?;
                write!(answer, "{text}")?;
                answer.flush()?;
                self.current = text;
            }
            LiveEvent::ReasoningReplacement(text) => {
                self.close_reasoning(diagnostics)?;
                if !text.is_empty() {
                    write!(diagnostics, "Reasoning · {text}")?;
                    self.reasoning = ReasoningLine::Open;
                    diagnostics.flush()?;
                }
            }
            LiveEvent::TurnStateChanged { phase } if phase == "llm_finished" => {
                let completed = self.finish_line(answer, diagnostics)?;
                self.completed.push_back(completed);
            }
            LiveEvent::TurnStateChanged { phase } if phase == "llm_failed" => {
                self.finish_line(answer, diagnostics)?;
            }
            LiveEvent::ToolProgress { message, .. } => writeln!(diagnostics, "Running {message}")?,
            _ => {}
        }
        Ok(())
    }

    fn already_displayed(&mut self, text: &str) -> bool {
        self.completed
            .pop_front()
            .is_some_and(|streamed| streamed == text)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct TurnFailed(String);

async fn submit_item(
    runtime: &RuntimeHandle,
    thread: &str,
    item: InboxItem,
) -> octoii_client::Result<TurnOutcome> {
    match item {
        InboxItem::SubmitMessage(message) => runtime.submit(thread, message).await,
        InboxItem::Steer(message) => runtime.steer(thread, message).await,
        InboxItem::Cancel => runtime.cancel(thread).await,
        InboxItem::CompactContext => runtime.compact(thread).await,
        InboxItem::SetViewVisibility { id, visibility } => {
            runtime.set_view_visibility(thread, id, visibility).await
        }
        InboxItem::Watch(control) => runtime.control_watch(thread, control).await,
        InboxItem::ResolveApproval(_)
        | InboxItem::CodeMode(_)
        | InboxItem::Signal(_)
        | InboxItem::KeepAdvisory { .. }
        | InboxItem::QueuedMessage(_)
        | InboxItem::DiscardThread => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this control is not accepted by chat",
        )
        .into()),
    }
}

async fn stream_turn(
    runtime: &RuntimeHandle,
    thread: &str,
    work: impl Future<Output = octoii_client::Result<TurnOutcome>>,
) -> Result<()> {
    let LiveSubscription {
        receiver: mut live, ..
    } = runtime.subscribe_live(thread).await?;
    let mut work = std::pin::pin!(work);
    let mut output = StreamingOutput::default();
    let outcome = loop {
        tokio::select! {
            outcome = &mut work => break outcome?,
            event = live.recv() => match event {
                Ok(event) => output.event(event, &mut io::stdout(), &mut io::stderr())?,
                Err(LiveRecvError::Empty | LiveRecvError::Lagged(_)) => {},
                Err(LiveRecvError::Closed) => break work.await?,
            },
        }
    };
    loop {
        match live.try_recv() {
            Ok(event) => output.event(event, &mut io::stdout(), &mut io::stderr())?,
            Err(LiveRecvError::Lagged(_)) => {}
            Err(LiveRecvError::Empty | LiveRecvError::Closed) => break,
        }
    }
    output.finish_line(&mut io::stdout(), &mut io::stderr())?;
    display_turn(outcome, &mut output)
}

fn display_turn(outcome: TurnOutcome, output: &mut StreamingOutput) -> Result<()> {
    match outcome {
        TurnOutcome::Queued => println!("Queued"),
        TurnOutcome::Complete(events) => {
            for (_, event) in events {
                match event {
                    ThreadEvent::TurnFailed { summary } => return Err(TurnFailed(summary).into()),
                    ThreadEvent::AssistantTurn(ref answer)
                        if output.already_displayed(&answer.text) => {}
                    _ => show_event(&event),
                }
            }
        }
    }
    Ok(())
}

fn show_event(event: &ThreadEvent) {
    match event {
        ThreadEvent::UserMessage { parts, .. } => {
            for part in parts {
                if let MessagePart::Content(octoii_core::llm::InputContent::InputText { text }) =
                    part
                {
                    println!("> {text}");
                }
            }
        }
        ThreadEvent::AssistantTurn(answer) if !answer.text.is_empty() => {
            println!("{}", answer.text)
        }
        ThreadEvent::ToolResult {
            tool_name,
            output,
            interrupted,
            ..
        } => {
            if *interrupted {
                println!("{tool_name} was interrupted");
            } else {
                println!("{tool_name} {output}");
            }
        }
        ThreadEvent::ViewUpdated { view_id, title, .. } => println!("{title} · {view_id}"),
        ThreadEvent::ApprovalRequested(request) => {
            match &request.kind {
                ApprovalKind::Question { prompt, .. } => println!("{prompt}"),
                ApprovalKind::Harness(interaction) => println!("{}", interaction.description()),
                ApprovalKind::ToolCalls(calls) => {
                    let tools = calls
                        .iter()
                        .map(|call| call.call.name.as_str())
                        .collect::<Vec<_>>();
                    println!("Approve {}", tools.join(", "));
                }
            }
            println!("/approve {} [answer] or /deny {}", request.id, request.id);
        }
        ThreadEvent::TurnFailed { summary } | ThreadEvent::InterruptNotice { summary, .. } => {
            eprintln!("{summary}");
        }
        ThreadEvent::HarnessActivity(activity) => println!("{}", activity.summary()),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_prints_reasoning_and_only_once_matches_the_persisted_answer() {
        let mut stream = StreamingOutput::default();
        let mut answer = Vec::new();
        let mut diagnostics = Vec::new();
        for event in [
            LiveEvent::ReasoningDelta("one ".into()),
            LiveEvent::ReasoningDelta("two".into()),
            LiveEvent::TokenDelta("exact ".into()),
            LiveEvent::TokenDelta("answer".into()),
            LiveEvent::TurnStateChanged {
                phase: "llm_finished".into(),
            },
        ] {
            stream.event(event, &mut answer, &mut diagnostics).unwrap();
        }
        assert_eq!(answer, b"exact answer\n");
        assert_eq!(
            String::from_utf8(diagnostics).unwrap(),
            "Reasoning · one two\n"
        );
        assert!(stream.already_displayed("exact answer"));
        assert!(!stream.already_displayed("exact answer"));
    }

    #[test]
    fn failed_durable_turn_is_reported_to_the_command_caller() {
        let failure = display_turn(
            TurnOutcome::Complete(vec![(
                0,
                ThreadEvent::TurnFailed {
                    summary: "provider disconnected".into(),
                },
            )]),
            &mut StreamingOutput::default(),
        )
        .unwrap_err();
        assert!(failure.is::<TurnFailed>());
        assert_eq!(failure.to_string(), "provider disconnected");
    }
}
