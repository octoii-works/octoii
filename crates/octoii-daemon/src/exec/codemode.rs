//! Replay an invocation through the same bounded script worker and tool registry.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
};

use octoii_core::{
    CallerPrincipal, DispatchId, GateError, Operation, ProcId, ProcInstance, ProcRecord, SessionId,
};
use octoii_protocol::approval::ApprovalChoice;
use octoii_script::{Host, Limits, Progress, Script};
use serde_json::{Value, json};

use crate::{
    automation::worker_pool::{ScriptSession, ScriptUpdate},
    error::DaemonError,
    kernel_auth::config_policy::ApprovedTool,
    store::codemode::{
        CodeModeJournal, CodeOutcome, IntentState, MAX_MAILBOX_ARGUMENTS, MAX_SETTLEMENT,
        MAX_SOURCE, RecordedCall, SettlementBatch, ToolApproval,
    },
};

use super::{ProcManager, Result, host_error, tool_registry::Catalog};

#[derive(Default)]
pub(super) struct CodeModeRuns {
    active: RefCell<BTreeSet<ProcId>>,
    cursor: Cell<Option<SessionId>>,
}

struct Running<'a> {
    active: &'a RefCell<BTreeSet<ProcId>>,
    proc: ProcId,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.active.borrow_mut().remove(&self.proc);
    }
}

impl CodeModeRuns {
    fn enter(&self, proc: ProcId) -> Option<Running<'_>> {
        self.active.borrow_mut().insert(proc).then(|| Running {
            active: &self.active,
            proc,
        })
    }
}

impl ProcManager {
    pub(super) async fn execute_code(
        &self,
        caller: &CallerPrincipal,
        source: String,
    ) -> Result<Value> {
        self.execute_bounded_code(caller, source, MAX_SOURCE).await
    }

    pub(super) async fn execute_tool_call_code(
        &self,
        caller: &CallerPrincipal,
        source: String,
    ) -> Result<Value> {
        // The only caller builds a fixed invocation around checked JSON.
        self.execute_bounded_code(caller, source, 2 * MAX_MAILBOX_ARGUMENTS + 1024)
            .await
    }

    async fn execute_bounded_code(
        &self,
        caller: &CallerPrincipal,
        source: String,
        source_limit: usize,
    ) -> Result<Value> {
        if source.is_empty() || source.len() > source_limit {
            return Err(GateError::InvalidRequest(
                "script is empty or exceeds its input budget".into(),
            )
            .into());
        }
        let claims = caller.proc_claims().ok_or(GateError::Unauthorized)?.clone();
        let _run = self
            .code_mode
            .enter(claims.instance.proc_id)
            .ok_or(GateError::AlreadyExists)?;
        self.kernel
            .authorize(caller, Operation::ReadProc(claims.instance), self.now())?;
        self.state.ensure_session_writer(claims.session)?;
        let catalog = self.tool_catalog(caller, Some(claims.session)).await?;
        let journal = CodeModeJournal {
            checkout_generation: self.state.checkout_generation(claims.session)?,
            run: DispatchId(rand::random()),
            claims,
            source,
            seed: rand::random(),
            start_time_ms: self.code_time(),
            search_catalog_digest: catalog.digest()?,
            batches: Vec::new(),
            waiting: Vec::new(),
        };
        self.code_principal(&journal)?;
        self.store.put_code_mode(None, journal.clone()).await?;
        self.drive_code(journal, Some(catalog)).await
    }

    pub(crate) async fn code_mode_decided(
        &self,
        session: SessionId,
        target: ProcInstance,
    ) -> Result<()> {
        let Some(_run) = self.code_mode.enter(target.proc_id) else {
            return Ok(());
        };
        if let Some(journal) = self
            .store
            .code_mode_journal(session, target.proc_id)
            .await?
            && journal.claims.instance == target
        {
            Box::pin(self.drive_code(journal, None)).await?;
        }
        Ok(())
    }

    pub(crate) async fn check_code_mode_ticket(
        &self,
        ticket: &octoii_protocol::approval::ApprovalTicket,
        approval: &ToolApproval,
    ) -> Result<()> {
        let journal = self
            .store
            .code_mode_journal(ticket.session, ticket.target.proc_id)
            .await?
            .ok_or(GateError::Expired)?;
        if journal.run != approval.run
            || journal.claims.instance != ticket.target
            || journal.search_catalog_digest != approval.catalog_digest
            || !journal.waiting.iter().any(|intent| {
                intent.call == approval.call
                    && matches!(&intent.state,
                    IntentState::Approval { ticket: expected, policy_digest, target_digest }
                    if expected.as_ref() == ticket && *policy_digest == approval.policy_digest
                        && *target_digest == approval.target_digest)
            })
        {
            return Err(GateError::Expired.into());
        }
        Ok(())
    }

    pub(super) async fn recover_one_code_mode_session(&self) {
        let cursor = self.code_mode.cursor.get();
        let next = self
            .kernel
            .sessions()
            .filter(|session| cursor.is_none_or(|id| session.id > id))
            .min_by_key(|session| session.id)
            .or_else(|| self.kernel.sessions().min_by_key(|session| session.id));
        let Some(session) = next else {
            return;
        };
        self.code_mode.cursor.set(Some(session.id));
        if self.state.ensure_session_writer(session.id).is_err() {
            return;
        }
        let Ok(journals) = self.store.code_mode_journals(session.id).await else {
            return;
        };
        for journal in journals {
            let Some(_run) = self.code_mode.enter(journal.claims.instance.proc_id) else {
                continue;
            };
            match self.drive_code(journal, None).await {
                Ok(_) => {}
                Err(error) => tracing::debug!(%error, "CodeMode recovery did not finalize"),
            }
        }
    }

    async fn drive_code(
        &self,
        mut journal: CodeModeJournal,
        catalog: Option<Catalog>,
    ) -> Result<Value> {
        let result = self.run_code(&mut journal, catalog).await;
        match result {
            Ok(RunState::Waiting(tickets)) => Ok(json!({
                "status": "suspended",
                "run_id": hex::encode(journal.run.0),
                "tickets": tickets,
            })),
            Ok(RunState::Finished(result)) => {
                self.finish_code(&journal, result.to_string(), true).await?;
                Ok(result)
            }
            Err(error @ DaemonError::Store(_)) => Err(error),
            Err(error) => {
                let report = json!({"status":"failed","error":error.to_string()}).to_string();
                self.finish_code(&journal, report, false).await?;
                Err(error)
            }
        }
    }

    async fn finish_code(
        &self,
        journal: &CodeModeJournal,
        report: String,
        succeeded: bool,
    ) -> Result<()> {
        let proc = self.code_record(journal)?;
        self.state.ensure_session_writer(journal.claims.session)?;
        self.store
            .finish_code_mode(journal.clone(), proc, report, succeeded)
            .await
    }

    fn code_record(&self, journal: &CodeModeJournal) -> Result<ProcRecord> {
        self.kernel
            .proc(journal.claims.instance)
            .or_else(|_| {
                self.kernel
                    .processes()
                    .find(|proc| proc.id == journal.claims.instance.proc_id)
                    .ok_or(GateError::UnknownProc)
            })
            .map_err(Into::into)
    }

    fn code_principal(&self, journal: &CodeModeJournal) -> Result<CallerPrincipal> {
        let caller = self.code_scope(journal)?;
        self.kernel.authorize(
            &caller,
            Operation::ReadProc(journal.claims.instance),
            self.now(),
        )?;
        Ok(caller)
    }

    fn code_scope(&self, journal: &CodeModeJournal) -> Result<CallerPrincipal> {
        let claims = &journal.claims;
        let mut current = self
            .kernel
            .proc_claims(claims.instance, claims.expires_ms)?;
        current.capabilities = current
            .capabilities
            .intersection(&claims.capabilities)
            .copied()
            .collect();
        let caller = CallerPrincipal::from_proc_claims(current);
        if self.state.checkout_generation(claims.session)? != journal.checkout_generation {
            return Err(GateError::StaleWorkspace.into());
        }
        self.state.ensure_session_writer(claims.session)?;
        Ok(caller)
    }

    async fn run_code(
        &self,
        journal: &mut CodeModeJournal,
        catalog: Option<Catalog>,
    ) -> Result<RunState> {
        let caller = self.code_scope(journal)?;
        let may_invoke = match self.code_principal(journal) {
            Ok(_) => true,
            Err(DaemonError::Gate(GateError::Unauthorized))
                if catalog.is_none()
                    && self.kernel.proc(journal.claims.instance)?.state
                        == octoii_core::ProcState::Unknown =>
            {
                false
            }
            Err(error) => return Err(error),
        };
        let session = journal.claims.session;
        let catalog = match catalog {
            Some(catalog) => catalog,
            None if may_invoke => self.tool_catalog(&caller, Some(session)).await?,
            None => Catalog::builtins(&caller),
        };
        if catalog.digest()? != journal.search_catalog_digest {
            return Err(drift());
        }
        let (mut script, mut update) = self.start_script(journal, &catalog).await?;
        for batch in &journal.batches {
            verify_calls(&update.progress, &batch.calls)?;
            (script, update) = resume_script(script, batch).await?;
        }
        loop {
            match update.progress {
                Progress::Waiting(calls) if !calls.is_empty() => {
                    let calls: Vec<_> = calls.into_iter().map(RecordedCall::from).collect();
                    if journal.waiting.is_empty() {
                        self.revise_code(journal, |next| next.start_batch(calls))
                            .await?;
                    } else if !journal
                        .waiting
                        .iter()
                        .map(|intent| &intent.call)
                        .eq(calls.iter())
                    {
                        return Err(drift());
                    }
                    let tickets = if may_invoke {
                        let caller = self.code_principal(journal)?;
                        self.settle_waiting(journal, &caller, &catalog).await?
                    } else {
                        self.revise_code(journal, settle_without_owner).await?;
                        Vec::new()
                    };
                    if !tickets.is_empty() {
                        return Ok(RunState::Waiting(tickets));
                    }
                    let resume_time = self.code_time();
                    self.revise_code(journal, |next| next.settle_batch(resume_time))
                        .await?;
                    let batch = journal.batches.last().ok_or_else(drift)?;
                    (script, update) = resume_script(script, batch).await?;
                }
                Progress::Returned(result) if journal.waiting.is_empty() => {
                    drop(script);
                    self.code_scope(journal)?;
                    if may_invoke {
                        self.code_principal(journal)?;
                    }
                    let value: Value = serde_json::from_str(result.as_deref().unwrap_or("null"))
                        .map_err(host_error)?;
                    let result = json!({"value":value,"console":update.console});
                    let text = result.to_string();
                    if text.len() <= MAX_SETTLEMENT {
                        return Ok(RunState::Finished(result));
                    }
                    let artifact = self.store_code_result(journal, text).await?;
                    let value: Value = serde_json::from_str(&artifact).map_err(host_error)?;
                    return Ok(RunState::Finished(json!({"value":value,"console":[]})));
                }
                Progress::Threw(error) => return Err(GateError::Driver(error.message).into()),
                _ => {
                    return Err(GateError::InvalidRequest(
                        "script did not finish within its budget".into(),
                    )
                    .into());
                }
            }
        }
    }

    async fn start_script(
        &self,
        journal: &CodeModeJournal,
        catalog: &Catalog,
    ) -> Result<(ScriptSession, ScriptUpdate)> {
        let source = journal.source.clone();
        let catalog = catalog.clone();
        let seed = journal.seed;
        let started = journal.start_time_ms;
        self.state
            .automation
            .workers
            .start_script(move || {
                let functions = catalog.functions();
                Script::start_with_search(
                    &source,
                    &Host {
                        namespace: "tools",
                        functions: &functions,
                        limits: Limits {
                            memory_max: 16 << 20,
                            steps_max: 100_000,
                        },
                        seed,
                        search: None,
                    },
                    Box::new(catalog.clone()),
                    started,
                )
            })
            .await
            .map_err(host_error)
    }

    async fn settle_waiting(
        &self,
        journal: &mut CodeModeJournal,
        caller: &CallerPrincipal,
        catalog: &Catalog,
    ) -> Result<Vec<String>> {
        let mut dispatch = Vec::new();
        let mut staged = journal.clone();
        let mut tickets = Vec::new();
        for (index, intent) in journal.waiting.iter().enumerate() {
            let ready = match &intent.state {
                IntentState::Ready => Some(None),
                IntentState::InFlight => {
                    let effect = journal.effect_id(intent.call.id);
                    staged.waiting[index].state = IntentState::Settled(unknown(effect));
                    None
                }
                IntentState::Settled(_) => None,
                IntentState::Approval {
                    ticket,
                    policy_digest,
                    target_digest,
                } => {
                    let choice = self
                        .store
                        .code_mode_choice(
                            self.kernel.host(),
                            *ticket.clone(),
                            journal.approval(index, *policy_digest, *target_digest),
                            self.now(),
                        )
                        .await;
                    match choice {
                        Ok(None) => {
                            tickets.push(format!(
                                "{}/{}",
                                ticket.session,
                                hex::encode(ticket.id.0)
                            ));
                            None
                        }
                        Ok(Some(ApprovalChoice::Approve)) => {
                            Some(Some((*policy_digest, *target_digest)))
                        }
                        Ok(Some(ApprovalChoice::Deny))
                        | Err(DaemonError::Gate(GateError::Expired)) => {
                            staged.waiting[index].state =
                                IntentState::Settled(CodeOutcome::Rejected(
                                    "operator did not approve this tool call".into(),
                                ));
                            None
                        }
                        Err(error) => return Err(error),
                    }
                }
            };
            if let Some(approval) = ready {
                dispatch.push((index, intent.call.clone(), approval));
                staged.waiting[index].state = IntentState::InFlight;
            }
        }
        if staged != *journal {
            self.store
                .put_code_mode(Some(journal.clone()), staged.clone())
                .await?;
            *journal = staged;
        }
        let results =
            futures_util::future::join_all(dispatch.into_iter().map(|(index, call, approval)| {
                let journal = &*journal;
                async move {
                    let (target, result) =
                        match self.tool_target_digest(caller, journal.claims.session, &call) {
                            Ok(target) => {
                                let result = self
                                    .run_recorded_call(
                                        journal, caller, catalog, &call, approval, target,
                                    )
                                    .await;
                                let confirmed = self
                                    .tool_target_digest(caller, journal.claims.session, &call)
                                    .is_ok_and(|current| current == target);
                                (confirmed.then_some(target), result)
                            }
                            Err(error) => (None, Err(error)),
                        };
                    (index, call, approval, target, result)
                }
            }))
            .await;
        for (index, call, approved, target, result) in results {
            if let Err(DaemonError::Gate(GateError::PolicyApprovalRequired { tool })) = &result
                && approved.is_none()
                && tool == &call.function
                && let Some(target) = target
            {
                let (_, policy) = self
                    .tool_policy_fence(caller, journal.claims.session, &call)
                    .await?;
                *journal = self
                    .store
                    .request_code_mode_approval(
                        self.kernel.host(),
                        journal.clone(),
                        index,
                        policy,
                        target,
                        self.now(),
                    )
                    .await?;
                let IntentState::Approval { ticket, .. } = &journal.waiting[index].state else {
                    return Err(drift());
                };
                tickets.push(format!("{}/{}", ticket.session, hex::encode(ticket.id.0)));
            } else {
                let outcome = match result {
                    Ok(value) => CodeOutcome::Fulfilled(value),
                    Err(
                        DaemonError::Host { .. }
                        | DaemonError::Store(_)
                        | DaemonError::Gate(
                            GateError::StaleInstance
                            | GateError::StaleWorkspace
                            | GateError::Expired
                            | GateError::Stopping,
                        ),
                    ) => unknown(journal.effect_id(call.id)),
                    Err(error) => {
                        CodeOutcome::Rejected(error.to_string().chars().take(4096).collect())
                    }
                };
                self.revise_code(journal, |next| {
                    next.waiting[index].state = IntentState::Settled(outcome);
                    Ok(())
                })
                .await?;
            }
        }
        Ok(tickets)
    }

    async fn run_recorded_call(
        &self,
        journal: &CodeModeJournal,
        caller: &CallerPrincipal,
        catalog: &Catalog,
        call: &RecordedCall,
        approval: Option<([u8; 32], [u8; 32])>,
        target: [u8; 32],
    ) -> Result<String> {
        self.code_principal(journal)?;
        let approval = if let Some((expected_policy, expected_target)) = approval {
            let (policies, policy) = self
                .tool_policy_fence(caller, journal.claims.session, call)
                .await?;
            if expected_target != target
                || expected_policy != policy
                || self.tool_target_digest(caller, journal.claims.session, call)? != expected_target
            {
                return Err(GateError::StaleWorkspace.into());
            }
            Some(ApprovedTool {
                name: call.function.clone(),
                policies,
            })
        } else {
            None
        };
        let tool = Self::parse_tool_call(call)?;
        let input = self
            .invoke_registered(
                caller,
                Some(journal.claims.session),
                catalog,
                &tool,
                &call.arguments,
                approval,
            )
            .await?
            .into_json()?
            .to_string();
        self.bound_code_result(journal, input).await
    }

    async fn bound_code_result(&self, journal: &CodeModeJournal, output: String) -> Result<String> {
        if output.len() <= MAX_SETTLEMENT {
            return Ok(output);
        }
        self.code_principal(journal)?;
        self.store_code_result(journal, output).await
    }

    async fn store_code_result(&self, journal: &CodeModeJournal, output: String) -> Result<String> {
        let record = self.kernel.proc(journal.claims.instance)?;
        let artifact = self.store.save_tool_artifact(&record, &output).await?;
        Ok(json!({"artifact":artifact}).to_string())
    }

    async fn revise_code(
        &self,
        journal: &mut CodeModeJournal,
        edit: impl FnOnce(&mut CodeModeJournal) -> Result<()>,
    ) -> Result<()> {
        let mut next = journal.clone();
        edit(&mut next)?;
        self.store
            .put_code_mode(Some(journal.clone()), next.clone())
            .await?;
        *journal = next;
        Ok(())
    }

    fn code_time(&self) -> i64 {
        self.now().try_into().unwrap_or(i64::MAX)
    }
}

fn settle_without_owner(journal: &mut CodeModeJournal) -> Result<()> {
    for index in 0..journal.waiting.len() {
        let call = &journal.waiting[index];
        let outcome = match call.state {
            IntentState::InFlight => unknown(journal.effect_id(call.call.id)),
            IntentState::Ready | IntentState::Approval { .. } => {
                CodeOutcome::Rejected("the original Proc is unavailable for tool invocation".into())
            }
            IntentState::Settled(_) => continue,
        };
        journal.waiting[index].state = IntentState::Settled(outcome);
    }
    Ok(())
}

enum RunState {
    Waiting(Vec<String>),
    Finished(Value),
}

fn unknown(effect: DispatchId) -> CodeOutcome {
    CodeOutcome::RejectedDetails(
        json!({
            "error": "The tool effect could not be verified",
            "status": "unknown",
            "effect_id": hex::encode(effect.0),
        })
        .to_string(),
    )
}

fn verify_calls(progress: &Progress, calls: &[RecordedCall]) -> Result<()> {
    if let Progress::Waiting(waiting) = progress
        && waiting
            .iter()
            .map(|call| (call.id, &call.function, &call.arguments))
            .eq(calls
                .iter()
                .map(|call| (call.id, &call.function, &call.arguments)))
    {
        return Ok(());
    }
    Err(drift())
}

async fn resume_script(
    script: ScriptSession,
    batch: &SettlementBatch,
) -> Result<(ScriptSession, ScriptUpdate)> {
    if batch.calls.len() != batch.results.len() {
        return Err(drift());
    }
    let outcomes = batch
        .calls
        .iter()
        .zip(&batch.results)
        .map(|(call, result)| (call.id, result.clone()))
        .collect();
    script
        .settle_outcomes(outcomes, batch.resume_time_ms)
        .await
        .map_err(host_error)
}

fn drift() -> DaemonError {
    GateError::InvalidRequest("CodeMode replay diverged from its recorded tool calls".into()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_requires_the_exact_call_order_and_arguments() {
        let first = octoii_script::Call {
            id: 1,
            function: "proc.read".into(),
            arguments: r#"{"target":"before"}"#.into(),
        };
        let mut second = first.clone();
        second.id = 2;
        let recorded = [first.clone().into(), second.clone().into()];
        assert!(
            verify_calls(
                &Progress::Waiting(vec![first.clone(), second.clone()]),
                &recorded
            )
            .is_ok()
        );
        assert!(
            verify_calls(
                &Progress::Waiting(vec![second.clone(), first.clone()]),
                &recorded
            )
            .is_err()
        );
        let changed = octoii_script::Call {
            arguments: r#"{"target":"after"}"#.into(),
            ..first
        };
        assert!(verify_calls(&Progress::Waiting(vec![changed, second]), &recorded).is_err());
    }

    #[test]
    fn concurrent_recovery_cannot_release_an_active_invocation() {
        let runs = CodeModeRuns::default();
        let proc = ProcId([1; 16]);
        let active = runs.enter(proc).unwrap();
        assert!(runs.enter(proc).is_none());
        assert!(runs.enter(proc).is_none());
        drop(active);
        assert!(runs.enter(proc).is_some());
    }
}
