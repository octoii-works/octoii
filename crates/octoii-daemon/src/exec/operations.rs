use crate::error::DaemonError;
use std::fmt::Write as _;

use super::*;
use octoii_core::{DispatchId, ProcWait, PtyRead, TerminalLine, TurnCompletion};

const MAX_WAIT_TARGETS: usize = 64;

impl ProcManager {
    pub(super) async fn terminal_history(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        target: ProcInstance,
        before_line: u64,
        limit: u16,
    ) -> Result<octoii_protocol::terminal::TerminalHistory> {
        if !principal.is_human() {
            return Err(DaemonError::Unauthorized);
        }
        let terminal = || -> Result<HeldTerminal> {
            let state = self.state.clone();
            state
                .kernel
                .authorize(principal, Operation::ReadProc(target), self.now())?;
            if state.kernel.proc(target)?.session_id != session {
                return Err(GateError::Unauthorized.into());
            }
            state.executions.terminal(target).ok_or_else(|| {
                GateError::Driver("this Proc has no live terminal binding".into()).into()
            })
        };
        let held = terminal()?;
        self.state
            .check_proc_policy(
                principal,
                target,
                Operation::ReadProc(target),
                "proc.read",
                &[],
            )
            .await?;
        if terminal()?.binding != held.binding {
            return Err(GateError::StaleInstance.into());
        }
        let page = tokio::task::spawn_blocking(move || {
            held.handle
                .fetch_scrollback(before_line, usize::from(limit.clamp(1, 128)))
        })
        .await
        .map_err(host_error)?;
        if terminal()?.binding != held.binding {
            return Err(GateError::StaleInstance.into());
        }
        Ok(octoii_protocol::terminal::TerminalHistory {
            lines: page.lines.into_iter().map(|row| row.text).collect(),
            next_before: page.next_before,
            truncated: page.truncated,
        })
    }
}

impl ExecContext {
    pub(super) async fn read(
        &mut self,
        principal: &CallerPrincipal,
        instance: ProcInstance,
        since: Option<u64>,
        history_lines: usize,
        now: u64,
    ) -> Result<SyscallReply> {
        self.kernel
            .authorize(principal, Operation::ReadProc(instance), now)?;
        let record = self.kernel.proc(instance)?;
        if record.driver.has_entries() {
            return Ok(SyscallReply::Entries(
                self.store.entries(&record, since).await?,
            ));
        }
        let handle = self.handle(instance)?;
        let screen = terminal::PtyTerminal(&handle).read_screen(history_lines.min(512));
        let (fragments, scrollback_gap) = since.map_or_else(
            || (Vec::new(), false),
            |cursor| {
                let history = handle.fetch_scrollback(u64::MAX, 512);
                let gap = history
                    .lines
                    .first()
                    .is_some_and(|first| first.line > cursor)
                    || handle.replay_gap().is_some();
                let fragments = history
                    .lines
                    .into_iter()
                    .filter_map(|line| {
                        let seq = line.line.checked_add(1)?;
                        (seq > cursor).then_some(TerminalLine {
                            seq,
                            text: line.text,
                        })
                    })
                    .collect();
                (fragments, gap)
            },
        );
        Ok(SyscallReply::Terminal(PtyRead {
            screen,
            metadata: terminal::metadata(&handle),
            fragments,
            scrollback_gap,
        }))
    }

    async fn input_with_artifacts(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        text: &str,
        artifacts: &[String],
        now: u64,
    ) -> Result<String> {
        self.kernel
            .authorize(principal, Operation::ReadArtifact(session), now)?;
        if artifacts.len() > 8 {
            return Err(
                GateError::InvalidRequest("send accepts at most eight artifacts".into()).into(),
            );
        }
        let mut input = text.to_owned();
        for id in artifacts {
            if id.is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
                return Err(GateError::InvalidRequest("invalid artifact ID".into()).into());
            }
            let body = self
                .store
                .artifact_text(session, id)
                .await?
                .ok_or_else(|| {
                    GateError::InvalidRequest(
                        "artifact is unavailable in the target Session".into(),
                    )
                })?;
            if input.len().saturating_add(body.len()) > drivers::MAX_PROMPT_BYTES {
                return Err(GateError::InvalidRequest(
                    "input and artifacts exceed the input budget".into(),
                )
                .into());
            }
            write!(input, "\n\nSession artifact {id:?}\n{body}")
                .expect("writing to a string is infallible");
        }
        Ok(input)
    }
}

pub(super) async fn send(
    state: &ExecContext,
    principal: &CallerPrincipal,
    instance: ProcInstance,
    text: &str,
    artifacts: &[String],
    (fresh, wait): (bool, bool),
    clock: HostClock,
) -> Result<SyscallReply> {
    if text.trim().is_empty() && artifacts.is_empty() {
        return Err(GateError::InvalidRequest("input is empty".into()).into());
    }
    let (handle, completion) = {
        let mut state = ExecContext::clone(state);
        let now = clock.now_ms();
        state
            .kernel
            .authorize(principal, Operation::SendProc(instance), now)?;
        state.ensure_session_writer(state.kernel.proc(instance)?.session_id)?;
        if wait {
            state
                .kernel
                .authorize(principal, Operation::ReadProc(instance), now)?;
        }
        state.refresh(instance, now).await?;
        let record = state.kernel.proc(instance)?;
        if matches!(record.state, ProcState::Waiting { .. }) {
            return Err(GateError::InvalidTransition.into());
        }
        if matches!(record.state, ProcState::Blocked { .. }) {
            return Err(GateError::ProcBlocked {
                ticket_id: record.state.blocked_ticket().map(str::to_owned),
            }
            .into());
        }
        if record.driver.has_entries() {
            let text = if artifacts.is_empty() {
                std::borrow::Cow::Borrowed(text)
            } else {
                std::borrow::Cow::Owned(
                    state
                        .input_with_artifacts(principal, record.session_id, text, artifacts, now)
                        .await?,
                )
            };
            state
                .start_structured_run(instance, &text, now, fresh)
                .await?;
            if !wait {
                return Ok(SyscallReply::Sent(SendReceipt::Queued));
            }
            let dispatch = state
                .executions
                .driver(instance, |driver| match driver {
                    Some(StructuredProc::Running { dispatch, .. }) => Some(dispatch.id),
                    _ => None,
                })
                .ok_or(GateError::InvalidTransition)?;
            let mut wait = Wait::new(&state, vec![instance], WaitMode::All)?;
            wait.dispatch = Some(dispatch);
            (None, Some(wait))
        } else {
            if fresh || !artifacts.is_empty() {
                return Err(GateError::Unsupported(
                    "fresh input and artifacts require a structured agent".into(),
                )
                .into());
            }
            let handle = state.handle(instance)?;
            let completion = wait
                .then(|| Wait::new(&state, vec![instance], WaitMode::All))
                .transpose()?;
            (Some(handle), completion)
        }
    };
    if let Some(handle) = handle {
        let receipt = deliver(&handle, text).await?;
        if receipt != SendReceipt::Written || !wait {
            return Ok(SyscallReply::Sent(receipt));
        }
    }
    finish_wait(
        state,
        principal,
        completion.expect("wait requested"),
        None,
        clock,
    )
    .await
}

pub(super) async fn wait(
    state: &ExecContext,
    principal: &CallerPrincipal,
    refs: &[ProcRef],
    mode: WaitMode,
    timeout_ms: Option<u64>,
    clock: HostClock,
) -> Result<SyscallReply> {
    if refs.is_empty() || refs.len() > MAX_WAIT_TARGETS {
        return Err(
            GateError::InvalidRequest("wait requires 1 to 64 Proc references".into()).into(),
        );
    }
    let wait = {
        let state = state.clone();
        let mut targets = Vec::with_capacity(refs.len());
        for target in refs {
            let instance = state
                .check_ref_tool(principal, target, Operation::ReadProc, "proc.wait")
                .await?;
            if !targets.contains(&instance) {
                targets.push(instance);
            }
        }
        Wait::new(&state, targets, mode)?
    };
    finish_wait(state, principal, wait, timeout_ms, clock).await
}

pub(super) async fn send_remote(
    runtime: &ProcManager,
    principal: &CallerPrincipal,
    instance: ProcInstance,
    text: &str,
    wait: bool,
) -> Result<SyscallReply> {
    let completion = {
        let state = runtime.state.clone();
        state
            .kernel
            .authorize(principal, Operation::SendProc(instance), runtime.now())?;
        let status = &state.kernel.proc(instance)?.state;
        if matches!(status, ProcState::Waiting { .. }) {
            return Err(GateError::InvalidTransition.into());
        }
        if matches!(status, ProcState::Blocked { .. }) {
            return Err(GateError::ProcBlocked {
                ticket_id: status.blocked_ticket().map(str::to_owned),
            }
            .into());
        }
        if wait {
            state
                .kernel
                .authorize(principal, Operation::ReadProc(instance), runtime.now())?;
            Some(Wait::new(&state, vec![instance], WaitMode::All)?)
        } else {
            None
        }
    };
    let receipt = runtime
        .send_remote_terminal_line(principal, instance, text)
        .await?;
    if let Some(completion) = completion
        && receipt == SendReceipt::Written
    {
        return finish_wait(
            &runtime.state,
            principal,
            completion,
            None,
            runtime.clock.clone(),
        )
        .await;
    }
    Ok(SyscallReply::Sent(receipt))
}

struct Wait {
    records: Vec<ProcRecord>,
    mode: WaitMode,
    events: broadcast::Receiver<ProcRecord>,
    dispatch: Option<DispatchId>,
}

impl Wait {
    fn new(state: &ExecContext, targets: Vec<ProcInstance>, mode: WaitMode) -> Result<Self> {
        let records = targets
            .into_iter()
            .map(|instance| state.kernel.proc(instance))
            .collect::<std::result::Result<_, _>>()?;
        Ok(Self {
            records,
            mode,
            events: state.changes.subscribe(),
            dispatch: None,
        })
    }

    fn settled(&self) -> bool {
        let outcomes = self.records.iter().map(|record| record.state.is_settled());
        match self.mode {
            WaitMode::Any => outcomes.into_iter().any(|settled| settled),
            WaitMode::All => outcomes.into_iter().all(|settled| settled),
        }
    }

    async fn next(&mut self) -> Result<()> {
        loop {
            match self.events.recv().await {
                Ok(event) => {
                    if let Some(record) =
                        self.records.iter_mut().find(|record| record.id == event.id)
                    {
                        if event.instance() != record.instance() {
                            return Err(GateError::StaleInstance.into());
                        }
                        if !record.state.is_settled() {
                            *record = event;
                        }
                        return Ok(());
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return Err(GateError::Stopping.into()),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    return Err(GateError::Driver("Proc wait lost state events".into()).into());
                }
            }
        }
    }
}

async fn finish_wait(
    state: &ExecContext,
    principal: &CallerPrincipal,
    mut wait: Wait,
    timeout_ms: Option<u64>,
    clock: HostClock,
) -> Result<SyscallReply> {
    let admit = || async {
        let state = state.clone();
        for row in &wait.records {
            state.kernel.authorize(
                principal,
                Operation::ReadProc(row.instance()),
                clock.now_ms(),
            )?;
        }
        Ok::<_, DaemonError>(())
    };
    admit().await?;
    let timeout_ms = match (timeout_ms, principal.proc_claims()) {
        (None, None) => None,
        (timeout, Some(claims)) => {
            let remaining = claims.expires_ms.saturating_sub(clock.now_ms());
            Some(timeout.unwrap_or(remaining).min(remaining))
        }
        (timeout, None) => timeout,
    };
    let complete = async {
        while !wait.settled() {
            wait.next().await?;
        }
        let state = state.clone();
        for row in &wait.records {
            state.kernel.authorize(
                principal,
                Operation::ReadProc(row.instance()),
                clock.now_ms(),
            )?;
        }
        wait.records.retain(|record| record.state.is_settled());
        let turn = if let Some(dispatch) = wait.dispatch {
            Some(TurnCompletion {
                dispatch,
                outcome: state
                    .store
                    .dispatch_outcome(&wait.records[0], dispatch)
                    .await?
                    .unwrap_or(NoticeKind::Unknown),
            })
        } else {
            None
        };
        Ok(SyscallReply::Waited(ProcWait {
            processes: wait.records,
            turn,
        }))
    };
    match timeout_ms {
        Some(ms) => tokio::time::timeout(Duration::from_millis(ms), complete)
            .await
            .map_err(|_| GateError::WaitTimedOut)?,
        None => complete.await,
    }
}
