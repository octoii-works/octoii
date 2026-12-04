use std::collections::BTreeMap;
use std::path::Path;

use agent_client_protocol::{schema::MaybeUndefined, v1::schema as v1, v2::schema as v2};
use octoii_core::proc_kernel::{
    DispatchId, Exploration, FileEdit, FilePatch, ItemId, LiveDelta, MessageRole, NoticeKind,
    PlanStep, RunId, StepState, TextKind, TranscriptContent, TranscriptItem, TranscriptRun,
    TranscriptStatus, WorkStep,
};

use super::{AcpPromptOutcome, AcpSession, AcpSessionProtocol, AcpUpdate};

/// Finished normalized run. The owner may persist these items in the Proc log.
pub struct AcpTranscript {
    pub items: Vec<TranscriptItem>,
    pub status: NoticeKind,
}

impl AcpSession {
    /// Run a single prompt and emit normalized hot updates while it is active.
    /// Acceptance in ACP v2 is distinct from completion of foreground work.
    pub async fn run_transcript(
        &mut self,
        run_id: RunId,
        dispatch_id: Option<DispatchId>,
        text: String,
        mut live: impl FnMut(LiveDelta),
    ) -> AcpTranscript {
        for _ in 0..super::UPDATE_CAPACITY {
            if self.updates.try_recv().is_err() {
                break;
            }
        }
        let protocol = &self.protocol;
        let mut projection = RunProjection::new(run_id, dispatch_id);
        let prompt = protocol.prompt(text);
        tokio::pin!(prompt);

        let mut accepted = None;
        let mut echoed_message = None;
        let mut active = false;
        let mut idle = None;
        let status = loop {
            tokio::select! {
                biased;
                update = self.updates.recv() => {
                    match (protocol, update) {
                        (AcpSessionProtocol::V1 { id, .. }, Some(AcpUpdate::V1(update)))
                            if update.session_id == *id => {
                            if let Some(delta) = projection.v1(update.update) {
                                live(delta);
                            }
                        }
                        (AcpSessionProtocol::V2 { id, .. }, Some(AcpUpdate::V2(update)))
                            if update.session_id == *id => {
                            match update.update {
                                v2::SessionUpdate::UserMessage(ref message) => {
                                    echoed_message = Some(message.message_id.clone());
                                    if let Some(delta) = projection.v2(update.update) {
                                        live(delta);
                                    }
                                }
                                v2::SessionUpdate::UserMessageChunk(ref chunk) => {
                                    echoed_message = Some(chunk.message_id.clone());
                                    if let Some(delta) = projection.v2(update.update) {
                                        live(delta);
                                    }
                                }
                                v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(_))
                                | v2::SessionUpdate::StateUpdate(v2::StateUpdate::RequiresAction(_)) => {
                                    active = true;
                                    idle = None;
                                }
                                v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(state)) if active => {
                                    idle = echoed_message.clone().map(|id| (id, v2_status(state.stop_reason.as_ref())));
                                }
                                update => {
                                    if let Some(delta) = projection.v2(update) {
                                        live(delta);
                                    }
                                }
                            }
                        }
                        (_, None) => break NoticeKind::Unknown,
                        _ => {}
                    }
                }
                result = &mut prompt, if accepted.is_none() => {
                    match result {
                        Ok(AcpPromptOutcome::Completed(reason)) => break v1_status(reason),
                        Ok(AcpPromptOutcome::Accepted(id)) => accepted = Some(id),
                        Err(_) => break NoticeKind::Unknown,
                    }
                }
            }
            if let Some((id, status)) = &idle
                && accepted.as_ref() == Some(id)
            {
                break *status;
            }
        };
        if let Some(delta) = projection.notice(status, status_summary(&status).into()) {
            live(delta);
        }
        AcpTranscript {
            items: projection.run.finish(),
            status,
        }
    }
}

struct RunProjection {
    run: TranscriptRun,
    tools: BTreeMap<String, Tool>,
    next_notice: usize,
}

impl RunProjection {
    fn new(run_id: RunId, dispatch_id: Option<DispatchId>) -> Self {
        Self {
            run: TranscriptRun::new(run_id, dispatch_id),
            tools: BTreeMap::new(),
            next_notice: 0,
        }
    }

    fn v1(&mut self, update: v1::SessionUpdate) -> Option<LiveDelta> {
        use v1::SessionUpdate as U;
        match update {
            U::UserMessageChunk(chunk) => {
                self.append_v1(TextKind::Message(MessageRole::User), chunk)
            }
            U::AgentMessageChunk(chunk) => {
                self.append_v1(TextKind::Message(MessageRole::Assistant), chunk)
            }
            U::AgentThoughtChunk(chunk) => self.append_v1(TextKind::Reasoning, chunk),
            U::ToolCall(call) => {
                let id = call.tool_call_id.to_string();
                let tool = Tool {
                    title: Some(call.title),
                    name: call.name,
                    kind: v1_tool_kind(call.kind),
                    state: v1_tool_status(call.status),
                    locations: call
                        .locations
                        .iter()
                        .map(|entry| path(&entry.path))
                        .collect(),
                    files: v1_files(call.content),
                    unified_patch: None,
                };
                let content = tool.content();
                self.tools.insert(id.clone(), tool);
                self.run.replace(ItemId(format!("tool/{id}")), content)
            }
            U::ToolCallUpdate(update) => {
                let id = update.tool_call_id.to_string();
                let tool = self.tools.entry(id.clone()).or_default();
                let fields = update.fields;
                if let Some(kind) = fields.kind {
                    tool.kind = v1_tool_kind(kind);
                }
                if let Some(status) = fields.status {
                    tool.state = v1_tool_status(status);
                }
                if let Some(title) = fields.title {
                    tool.title = Some(title);
                }
                if let Some(name) = fields.name {
                    tool.name = Some(name);
                }
                if let Some(locations) = fields.locations {
                    tool.locations = locations.iter().map(|entry| path(&entry.path)).collect();
                }
                if let Some(content) = fields.content {
                    tool.files = v1_files(content);
                }
                self.run
                    .replace(ItemId(format!("tool/{id}")), tool.content())
            }
            U::Plan(plan) => self.v1_plan("default", plan.entries),
            U::PlanUpdate(plan) => match plan.plan {
                v1::PlanUpdateContent::Items(plan) => {
                    self.v1_plan(&plan.plan_id.to_string(), plan.entries)
                }
                v1::PlanUpdateContent::Markdown(plan) => {
                    self.markdown_plan(&plan.plan_id.to_string(), plan.content)
                }
                _ => None,
            },
            U::PlanRemoved(plan) => self.plan(&plan.plan_id.to_string(), Vec::new()),
            U::Notice(notice) => self.notice(NoticeKind::Information, notice.title),
            // Raw inputs, opaque attachments and session configuration never enter the feed.
            _ => None,
        }
    }

    fn v2(&mut self, update: v2::SessionUpdate) -> Option<LiveDelta> {
        use v2::SessionUpdate as U;
        match update {
            U::UserMessageChunk(chunk) => {
                self.append_v2(TextKind::Message(MessageRole::User), chunk)
            }
            U::AgentMessageChunk(chunk) => {
                self.append_v2(TextKind::Message(MessageRole::Assistant), chunk)
            }
            U::AgentThoughtChunk(chunk) => self.append_v2(TextKind::Reasoning, chunk),
            U::UserMessage(message) => self.replace_v2(
                TextKind::Message(MessageRole::User),
                &message.message_id.to_string(),
                message.content,
            ),
            U::AgentMessage(message) => self.replace_v2(
                TextKind::Message(MessageRole::Assistant),
                &message.message_id.to_string(),
                message.content,
            ),
            U::AgentThought(message) => self.replace_v2(
                TextKind::Reasoning,
                &message.message_id.to_string(),
                message.content,
            ),
            U::ToolCallUpdate(update) => {
                let id = update.tool_call_id.to_string();
                let tool = self.tools.entry(id.clone()).or_default();
                patch(&mut tool.name, update.name);
                patch(&mut tool.title, update.title);
                match update.kind {
                    MaybeUndefined::Value(kind) => tool.kind = v2_tool_kind(kind),
                    MaybeUndefined::Null => tool.kind = ToolKind::Other,
                    MaybeUndefined::Undefined => {}
                }
                match update.status {
                    MaybeUndefined::Value(status) => tool.state = v2_tool_status(status),
                    MaybeUndefined::Null => tool.state = StepState::Pending,
                    MaybeUndefined::Undefined => {}
                }
                match update.locations {
                    MaybeUndefined::Value(locations) => {
                        tool.locations = locations
                            .iter()
                            .map(|entry| path(entry.path.as_ref()))
                            .collect();
                    }
                    MaybeUndefined::Null => tool.locations.clear(),
                    MaybeUndefined::Undefined => {}
                }
                match update.content {
                    MaybeUndefined::Value(content) => {
                        (tool.files, tool.unified_patch) = v2_files(content)
                    }
                    MaybeUndefined::Null => {
                        tool.files.clear();
                        tool.unified_patch = None;
                    }
                    MaybeUndefined::Undefined => {}
                }
                self.run
                    .replace(ItemId(format!("tool/{id}")), tool.content())
            }
            U::PlanUpdate(plan) => match plan.plan {
                v2::PlanUpdateContent::Items(plan) => {
                    let steps = plan
                        .entries
                        .into_iter()
                        .map(|entry| PlanStep {
                            label: entry.content,
                            state: match entry.status {
                                v2::PlanEntryStatus::Pending => StepState::Pending,
                                v2::PlanEntryStatus::InProgress => StepState::Running,
                                v2::PlanEntryStatus::Completed => StepState::Completed,
                                v2::PlanEntryStatus::Cancelled => StepState::Cancelled,
                                _ => StepState::Unknown,
                            },
                        })
                        .collect();
                    self.plan(&plan.plan_id.to_string(), steps)
                }
                v2::PlanUpdateContent::Markdown(plan) => {
                    self.markdown_plan(&plan.plan_id.to_string(), plan.content)
                }
                _ => None,
            },
            U::PlanRemoved(plan) => self.plan(&plan.plan_id.to_string(), Vec::new()),
            U::Notice(notice) => self.notice(NoticeKind::Information, notice.title),
            // An ACP child session isn't an authorized Octoii Proc.
            _ => None,
        }
    }

    fn append_v1(&mut self, kind: TextKind, chunk: v1::ContentChunk) -> Option<LiveDelta> {
        let v1::ContentBlock::Text(text) = chunk.content else {
            return None;
        };
        let id = chunk.message_id.map(|id| id.to_string());
        self.run
            .append(text_key(kind, id.as_deref()), kind, text.text)
    }

    fn append_v2(&mut self, kind: TextKind, chunk: v2::ContentChunk) -> Option<LiveDelta> {
        let v2::ContentBlock::Text(text) = chunk.content else {
            return None;
        };
        self.run.append(
            text_key(kind, Some(&chunk.message_id.to_string())),
            kind,
            text.text,
        )
    }

    fn replace_v2(
        &mut self,
        kind: TextKind,
        id: &str,
        content: MaybeUndefined<Vec<v2::ContentBlock>>,
    ) -> Option<LiveDelta> {
        let text = match content {
            MaybeUndefined::Value(content) => content
                .into_iter()
                .filter_map(|part| match part {
                    v2::ContentBlock::Text(text) => Some(text.text),
                    _ => None,
                })
                .collect(),
            MaybeUndefined::Null => String::new(),
            MaybeUndefined::Undefined => return None,
        };
        self.run.replace(
            text_key(kind, Some(id)),
            match kind {
                TextKind::Message(role) => TranscriptContent::Message {
                    role,
                    markdown: text,
                },
                TextKind::Reasoning => TranscriptContent::Reasoning {
                    summary: None,
                    detail: text,
                },
            },
        )
    }

    fn v1_plan(&mut self, id: &str, entries: Vec<v1::PlanEntry>) -> Option<LiveDelta> {
        self.plan(
            id,
            entries
                .into_iter()
                .map(|entry| PlanStep {
                    label: entry.content,
                    state: match entry.status {
                        v1::PlanEntryStatus::Pending => StepState::Pending,
                        v1::PlanEntryStatus::InProgress => StepState::Running,
                        v1::PlanEntryStatus::Completed => StepState::Completed,
                        _ => StepState::Unknown,
                    },
                })
                .collect(),
        )
    }

    fn markdown_plan(&mut self, id: &str, label: String) -> Option<LiveDelta> {
        self.plan(
            id,
            vec![PlanStep {
                label,
                state: StepState::Unknown,
            }],
        )
    }

    fn plan(&mut self, id: &str, steps: Vec<PlanStep>) -> Option<LiveDelta> {
        self.run
            .replace(ItemId(format!("plan/{id}")), TranscriptContent::Plan(steps))
    }

    fn notice(&mut self, kind: NoticeKind, summary: String) -> Option<LiveDelta> {
        let id = self.next_notice;
        self.next_notice = id.checked_add(1)?;
        self.run.replace(
            ItemId(format!("notice/{id}")),
            TranscriptContent::Status(TranscriptStatus::Notice { kind, summary }),
        )
    }
}

fn text_key(kind: TextKind, id: Option<&str>) -> ItemId {
    let prefix = match kind {
        TextKind::Message(MessageRole::User) => "user",
        TextKind::Message(MessageRole::Assistant) => "assistant",
        TextKind::Reasoning => "reasoning",
    };
    // v1 peers can omit the native message ID. Use one item per channel for
    // those chunks, separately from any explicitly identified message.
    ItemId(match id {
        Some(id) => format!("{prefix}/id/{id}"),
        None => format!("{prefix}/unidentified"),
    })
}

fn patch<T>(field: &mut Option<T>, update: MaybeUndefined<T>) {
    match update {
        MaybeUndefined::Value(value) => *field = Some(value),
        MaybeUndefined::Null => *field = None,
        MaybeUndefined::Undefined => {}
    }
}

#[derive(Default)]
enum ToolKind {
    Read,
    Search,
    Command,
    Edit,
    #[default]
    Other,
}

struct Tool {
    name: Option<String>,
    title: Option<String>,
    kind: ToolKind,
    state: StepState,
    locations: Vec<String>,
    files: Vec<FileEdit>,
    unified_patch: Option<String>,
}

impl Default for Tool {
    fn default() -> Self {
        Self {
            name: None,
            title: None,
            kind: ToolKind::Other,
            state: StepState::Pending,
            locations: Vec::new(),
            files: Vec::new(),
            unified_patch: None,
        }
    }
}

impl Tool {
    fn content(&self) -> TranscriptContent {
        let label = self
            .title
            .clone()
            .or_else(|| self.name.clone())
            .unwrap_or_else(|| "Tool call".into());
        let kind = if self.files.is_empty() {
            &self.kind
        } else {
            &ToolKind::Edit
        };
        TranscriptContent::WorkStep(match kind {
            ToolKind::Read => WorkStep::Explore {
                operations: self
                    .locations
                    .iter()
                    .map(|path| Exploration::Read { path: path.clone() })
                    .collect(),
                state: self.state,
            },
            ToolKind::Search => WorkStep::Explore {
                operations: vec![Exploration::Search {
                    query: None,
                    label: Some(label),
                }],
                state: self.state,
            },
            ToolKind::Command => WorkStep::Command {
                label,
                command: None,
                state: self.state,
                exit_code: None,
            },
            ToolKind::Edit => WorkStep::FileEdit {
                files: if self.files.is_empty() {
                    self.locations
                        .iter()
                        .map(|path| file_edit(path.clone()))
                        .collect()
                } else {
                    self.files.clone()
                },
                state: self.state,
                unified_patch: self.unified_patch.clone(),
            },
            ToolKind::Other => WorkStep::ToolCall {
                name: self.name.clone().unwrap_or(label),
                state: self.state,
                summary: self.title.clone(),
            },
        })
    }
}

fn path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn file_edit(path: String) -> FileEdit {
    FileEdit {
        path,
        previous_path: None,
        diff: None,
        patch: None,
        lines: Vec::new(),
    }
}

fn v1_files(content: Vec<v1::ToolCallContent>) -> Vec<FileEdit> {
    content
        .into_iter()
        .filter_map(|content| {
            let v1::ToolCallContent::Diff(diff) = content else {
                return None;
            };
            Some(FileEdit {
                patch: Some(FilePatch {
                    before: diff.old_text,
                    after: diff.new_text,
                }),
                ..file_edit(path(&diff.path))
            })
        })
        .collect()
}

fn v2_files(content: Vec<v2::ToolCallContent>) -> (Vec<FileEdit>, Option<String>) {
    let mut files = Vec::new();
    let mut patches = Vec::new();
    for content in content {
        let v2::ToolCallContent::Diff(diff) = content else {
            continue;
        };
        for change in diff.changes {
            use v2::DiffChangeOperation::*;
            let file = match change.operation {
                Add(entry) | Delete(entry) | Modify(entry) => file_edit(path(entry.path.as_ref())),
                Move(entry) | Copy(entry) => FileEdit {
                    previous_path: Some(path(entry.old_path.as_ref())),
                    ..file_edit(path(entry.path.as_ref()))
                },
                _ => continue,
            };
            files.push(file);
        }
        if let Some(patch) = diff.patch
            && patch.format == v2::DiffPatchFormat::GitPatch
        {
            patches.push(patch.text);
        }
    }
    let unified = (!patches.is_empty()).then(|| patches.join("\n"));
    (files, unified)
}

fn v1_tool_kind(kind: v1::ToolKind) -> ToolKind {
    match kind {
        v1::ToolKind::Read => ToolKind::Read,
        v1::ToolKind::Search => ToolKind::Search,
        v1::ToolKind::Edit | v1::ToolKind::Move | v1::ToolKind::Delete => ToolKind::Edit,
        v1::ToolKind::Execute => ToolKind::Command,
        _ => ToolKind::Other,
    }
}

fn v2_tool_kind(kind: v2::ToolKind) -> ToolKind {
    match kind {
        v2::ToolKind::Read => ToolKind::Read,
        v2::ToolKind::Search => ToolKind::Search,
        v2::ToolKind::Edit | v2::ToolKind::Move | v2::ToolKind::Delete => ToolKind::Edit,
        v2::ToolKind::Execute => ToolKind::Command,
        _ => ToolKind::Other,
    }
}

fn v1_tool_status(status: v1::ToolCallStatus) -> StepState {
    use v1::ToolCallStatus::*;
    match status {
        Pending => StepState::Pending,
        InProgress => StepState::Running,
        Completed => StepState::Completed,
        Failed => StepState::Failed,
        _ => StepState::Unknown,
    }
}

fn v2_tool_status(status: v2::ToolCallStatus) -> StepState {
    use v2::ToolCallStatus::*;
    match status {
        Pending => StepState::Pending,
        InProgress => StepState::Running,
        Completed => StepState::Completed,
        Failed => StepState::Failed,
        Cancelled => StepState::Cancelled,
        _ => StepState::Unknown,
    }
}

fn v1_status(reason: v1::StopReason) -> NoticeKind {
    match reason {
        v1::StopReason::EndTurn => NoticeKind::Completed,
        v1::StopReason::Cancelled => NoticeKind::Cancelled,
        v1::StopReason::MaxTokens | v1::StopReason::MaxTurnRequests => NoticeKind::Quota,
        _ => NoticeKind::Failed,
    }
}

fn v2_status(reason: Option<&v2::StopReason>) -> NoticeKind {
    match reason {
        Some(v2::StopReason::EndTurn) => NoticeKind::Completed,
        Some(v2::StopReason::Cancelled) => NoticeKind::Cancelled,
        Some(v2::StopReason::MaxTokens | v2::StopReason::MaxTurnRequests) => NoticeKind::Quota,
        Some(v2::StopReason::Refusal) => NoticeKind::Failed,
        _ => NoticeKind::Unknown,
    }
}

fn status_summary(status: &NoticeKind) -> &'static str {
    match status {
        NoticeKind::Completed => "Agent turn completed",
        NoticeKind::Cancelled => "Agent turn cancelled",
        NoticeKind::Quota => "Agent stopped at a turn limit",
        NoticeKind::Failed => "Agent could not complete the turn",
        _ => "Agent turn outcome was not confirmed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::proc_kernel::{TranscriptDelta, TranscriptPosition, TranscriptProjection};
    use serde_json::json;

    #[test]
    fn v2_tool_patch_preserves_exact_diff_without_exposing_raw_payload() {
        let mut adapter = RunProjection::new(RunId("run".into()), None);
        let patch = "@@ -1 +1 @@\n-old\n+new";
        let initial: v2::ToolCallUpdate = serde_json::from_value(json!({
            "toolCallId": "edit-1",
            "title": "Modify source",
            "rawInput": {"credential": "payload excluded"},
            "content": [{
                "type": "diff",
                "changes": [{"operation": "modify", "path": "/work/file.rs"}],
                "patch": {"format": "git_patch", "text": patch}
            }]
        }))
        .unwrap();
        let first = adapter
            .v2(v2::SessionUpdate::ToolCallUpdate(initial))
            .unwrap();
        let update = v2::ToolCallUpdate::new("edit-1").status(v2::ToolCallStatus::Completed);
        let second = adapter
            .v2(v2::SessionUpdate::ToolCallUpdate(update))
            .unwrap();
        assert_eq!(first.key, second.key);
        let TranscriptDelta::Replace(TranscriptContent::WorkStep(WorkStep::FileEdit {
            files,
            unified_patch,
            state,
        })) = &second.update
        else {
            panic!("the file diff must survive a status-only patch");
        };
        assert_eq!(files[0].path, "/work/file.rs");
        assert_eq!(*state, StepState::Completed);
        assert_eq!(unified_patch.as_deref(), Some(patch));
        assert!(
            !serde_json::to_string(&first)
                .unwrap()
                .contains("payload excluded")
        );

        let mut model = TranscriptProjection::default();
        model.apply_live(first);
        model.apply_live(second);
        for item in adapter.run.finish() {
            model.apply_committed(
                TranscriptPosition {
                    source_seq: 1,
                    item_offset: 0,
                },
                item,
            );
        }
        assert_eq!(model.items().count(), 1);
    }

    #[test]
    fn v1_and_v2_emit_the_same_plan_semantics() {
        let mut first = RunProjection::new(RunId("v1".into()), None);
        let mut second = RunProjection::new(RunId("v2".into()), None);
        let v1_plan = v1::Plan::new(vec![v1::PlanEntry::new(
            "Check diff",
            v1::PlanEntryPriority::High,
            v1::PlanEntryStatus::InProgress,
        )]);
        let v2_plan: v2::PlanUpdate = serde_json::from_value(json!({
            "plan": {"type":"items", "planId":"plan-1", "entries":[{
                "content":"Check diff", "priority":"high", "status":"in_progress"
            }]}
        }))
        .unwrap();
        let one = first.v1(v1::SessionUpdate::Plan(v1_plan)).unwrap();
        let two = second.v2(v2::SessionUpdate::PlanUpdate(v2_plan)).unwrap();
        assert_eq!(one.update, two.update);
    }
}
