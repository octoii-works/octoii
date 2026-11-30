mod dock;
mod surface;

pub(crate) use surface::{mount_security_surface, review_request};

use octara::prelude::*;
use octoii_client::Error;
use octoii_core::agent::{
    ApprovalDecision, ApprovalIntent, ApprovalKind, ApprovalRequest, ToolEffectInput,
};
use octoii_ui_core::security::SecurityRequest;

use crate::App;

#[derive(Clone, Eq, PartialEq)]
struct RequestKey {
    thread: String,
    request: String,
}

impl RequestKey {
    fn is_presented(&self, r: &mut ReadCx<'_>, app: App) -> bool {
        r.with(app.security, |surface| {
            matches!(surface, Some(SecurityRequest::Approval { thread, request })
                if *thread == self.thread && *request == self.request)
        })
    }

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
        intent: ApprovalIntent,
        on_failure: impl FnOnce(&mut WriteCx<'_>, Error) + 'static,
    ) {
        let runtime = app.runtime(w);
        let thread = self.thread.clone();
        let owner = if runtime.uses_resident_daemon()
            && intent.decision().approves()
            && w.read(|r| {
                self.with_current(r, app, |request| {
                    matches!(request.kind, ApprovalKind::ToolCalls(_))
                })
                .unwrap_or(false)
            }) {
            w.scope()
        } else {
            app.scope
        };
        w.set(app.activity.resolved_approval, Some(thread.clone()));
        w.spawn_in(owner, "Resolve approval", move |task| async move {
            if let Err(error) = runtime.resolve_approval(&thread, intent).await {
                task.write(move |w| {
                    if w.with(app.activity.resolved_approval, |id| {
                        id.as_ref() == Some(&thread)
                    }) {
                        w.set(app.activity.resolved_approval, None);
                    }
                    on_failure(w, error);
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
