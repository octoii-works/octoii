mod dock;
mod surface;

pub(crate) use surface::{mount_security_surface, provide_fold, question_open, review_request};

use octara::prelude::*;
use octoii_client::Error;
use octoii_core::{
    agent::{ApprovalDecision, ApprovalIntent, ApprovalKind, ApprovalRequest, ToolEffectInput},
    permissions::{self, Bounds, Effect, Grants, Mode, Verdict, Writes},
};
use octoii_ui_core::security::SecurityRequest;

use crate::App;

#[derive(Clone, Eq, PartialEq)]
struct RequestKey {
    thread: String,
    request: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApprovalPresentation {
    Command,
    Question,
    Card,
}

impl ApprovalPresentation {
    fn for_request(request: &ApprovalRequest) -> Self {
        match &request.kind {
            ApprovalKind::Question { .. } => Self::Question,
            ApprovalKind::ToolCalls(calls) => match calls.as_slice() {
                [call]
                    if call.mode != Mode::Plan
                        && request.review_reason.is_none()
                        && routine(call) =>
                {
                    Self::Command
                }
                _ => Self::Card,
            },
            ApprovalKind::Harness(_) | ApprovalKind::SecretRequest { .. } => Self::Card,
        }
    }
}

fn routine(call: &ToolEffectInput) -> bool {
    match tool_action(call) {
        ("fs.read" | "fs.glob" | "fs.grep", _) | ("shell.process", Some("status")) => true,
        ("shell.process", Some("run")) => {
            let Some(command) = nonblank_argument(call, "command") else {
                return false;
            };
            call.call
                .arguments
                .get("cwd")
                .is_none_or(serde_json::Value::is_null)
                && matches!(
                    permissions::weigh(
                        &Effect::Runs {
                            line: command.to_owned(),
                            cwd: None
                        },
                        Mode::Auto,
                        call.audience,
                        &Grants::default(),
                        &Bounds::default(),
                    ),
                    Ok(Verdict::Go(Writes::Workspace))
                )
        }
        _ => false,
    }
}

impl RequestKey {
    fn is_presented(&self, r: &mut ReadCx<'_>, app: App) -> bool {
        r.with(app.security, |surface| {
            matches!(surface, Some(SecurityRequest::Approval { thread, request, .. })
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
        collected: Option<octoii_core::secrets::Redacted<String>>,
        on_failure: impl FnOnce(&mut WriteCx<'_>, Error) + 'static,
    ) {
        let runtime = app.runtime(w);
        let thread = self.thread.clone();
        let protected = intent.approves()
            && w.read(|r| {
                self.with_current(r, app, |request| request.kind.requires_presence())
                    .unwrap_or(false)
            });
        let owner = if collected.is_some() || (runtime.uses_resident_daemon() && protected) {
            w.scope()
        } else {
            app.scope
        };
        w.set(app.activity.resolved_approval, Some(thread.clone()));
        w.spawn_in(owner, "Resolve approval", move |task| async move {
            let result = match collected {
                Some(value) => runtime.collect_secret(&thread, intent, value).await,
                None => runtime.resolve_approval(&thread, intent).await,
            };
            task.write(move |w| match result {
                Ok(_) => {
                    if protected {
                        w.notify_module(HapticToken::ImpactLight);
                    }
                }
                Err(error) => {
                    if w.with(app.activity.resolved_approval, |id| {
                        id.as_ref() == Some(&thread)
                    }) {
                        w.set(app.activity.resolved_approval, None);
                    }
                    on_failure(w, error);
                }
            });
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

fn can_grant(calls: &[ToolEffectInput], decision: ApprovalDecision) -> bool {
    !calls.is_empty() && calls.iter().all(|call| call.grant().permits(decision))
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
