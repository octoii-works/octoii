mod dock;
mod triage;

pub(crate) use dock::ask_dock;
pub(crate) use triage::triage;

use std::fmt;

use octara::prelude::*;
use octoii_core::agent::{ApprovalDecision, ApprovalRequest, ApprovalResolution, ToolEffectInput};
use octoii_runtime::workspace::{DiffLineKind, WorkspaceDiff};

use crate::App;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct RequestKey {
    thread: String,
    request: String,
}

impl fmt::Display for RequestKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.thread, self.request)
    }
}

impl RequestKey {
    fn with_current<T>(
        &self,
        r: &mut ReadCx<'_>,
        app: App,
        read: impl FnOnce(&ApprovalRequest) -> T,
    ) -> Option<T> {
        app.data
            .thread(r, &self.thread)?
            .pending_approval
            .as_ref()
            .filter(|request| request.id == self.request)
            .map(read)
    }

    fn is_current(&self, r: &mut ReadCx<'_>, app: App) -> bool {
        self.with_current(r, app, |_| ()).is_some()
    }

    fn dispatch(
        &self,
        w: &mut WriteCx<'_>,
        app: App,
        decision: ApprovalDecision,
        answer: Option<String>,
        on_failure: impl FnOnce(&mut WriteCx<'_>) + 'static,
    ) {
        let runtime = app.runtime(w);
        let resolution = ApprovalResolution {
            id: self.request.clone(),
            decision,
            answer,
        };
        let thread = self.thread.clone();
        w.spawn_in(app.scope, "Resolve approval", move |task| async move {
            if let Err(error) = runtime.resolve_approval(&thread, resolution).await {
                task.write(move |w| {
                    on_failure(w);
                    app.report(w, error);
                });
            }
        });
    }
}

fn answer_text(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn shortcut_decision(event: &KeyEvent) -> Option<ApprovalDecision> {
    if event.repeat || !event.modifiers.difference(Modifiers::SHIFT).is_empty() {
        return None;
    }
    match event.key {
        Key::Char('y' | 'Y') => Some(ApprovalDecision::Approve),
        Key::Char('n' | 'N') => Some(ApprovalDecision::Deny),
        Key::Char('a' | 'A') => Some(ApprovalDecision::ForThread),
        _ => None,
    }
}

fn can_always(calls: &[ToolEffectInput]) -> bool {
    !calls.is_empty() && calls.iter().all(|call| call.workspace_id.is_some())
}

fn argument<'a>(input: &'a ToolEffectInput, key: &str) -> Option<&'a str> {
    input.call.arguments.get(key)?.as_str()
}

fn nonblank_argument<'a>(input: &'a ToolEffectInput, key: &str) -> Option<&'a str> {
    argument(input, key).filter(|value| !value.trim().is_empty())
}

fn tool_action(input: &ToolEffectInput) -> (&str, Option<&str>) {
    (input.call.name.as_str(), nonblank_argument(input, "action"))
}

fn arguments_json(input: &ToolEffectInput) -> String {
    serde_json::to_string_pretty(&input.call.arguments).expect("tool arguments are JSON")
}

const DIFF_PREVIEW_LINES: usize = 24;

fn workspace_preview(diff: &WorkspaceDiff, target: Option<&str>) -> Option<String> {
    let available = || diff.files.iter().filter(|file| !file.lines.is_empty());
    let file = target
        .and_then(|path| available().find(|file| file.path == path))
        .or_else(|| available().next())?;
    let lines = file
        .lines
        .iter()
        .take(DIFF_PREVIEW_LINES)
        .enumerate()
        .take_while(|(index, line)| *index == 0 || line.kind != DiffLineKind::Header);
    let mut preview = file.path.clone();
    for (_, line) in lines {
        let marker = match line.kind {
            DiffLineKind::Added => "+",
            DiffLineKind::Removed => "-",
            DiffLineKind::Context => " ",
            DiffLineKind::Header => "",
        };
        preview.push('\n');
        preview.push_str(marker);
        preview.push_str(&line.text);
    }
    Some(preview)
}

fn first_hunk(diff: &str) -> Option<String> {
    let mut lines = diff.lines();
    let mut file = None;
    while let Some(line) = lines.next() {
        if let Some(name) = line.strip_prefix("+++ ") {
            file = Some(name);
        }
        if line.starts_with("@@ ") {
            let mut hunk = Vec::new();
            hunk.extend(file);
            hunk.push(line);
            hunk.extend(
                lines
                    .take_while(|line| !line.starts_with("@@ ") && !line.starts_with("diff --git "))
                    .take(DIFF_PREVIEW_LINES),
            );
            return Some(hunk.join("\n"));
        }
    }
    None
}

fn proposed_diff(old: &str, new: &str) -> String {
    [("-", old), ("+", new)]
        .into_iter()
        .flat_map(|(mark, value)| {
            value
                .lines()
                .take(15)
                .map(move |line| format!("{mark} {line}\n"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_preview_stops_before_the_next_hunk() {
        let patch = "diff --git a/test b/test\n--- a/test\n+++ b/test\n@@ -1 +1 @@\n-before\n+after\n@@ -30 +30 @@\n-elsewhere";
        assert_eq!(
            first_hunk(patch).as_deref(),
            Some("b/test\n@@ -1 +1 @@\n-before\n+after")
        );
        assert_eq!(first_hunk("diff --git a/test b/test"), None);
    }
}
