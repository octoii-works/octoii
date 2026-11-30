use std::rc::Rc;

use octoii_core::agent::ToolWait;
use octoii_core::agent::{WatchDirective, WatchRecord, WatchTrigger};
use octoii_core::{
    agent::{ToolEffectInput, ToolEffectOutput},
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Tool},
    permissions::{Effect, ToolAccess},
};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_durable::EffectId;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::tool_schema::{action, integer, native, text, variants};
use crate::{Error, Result, args};
use crate::{effect_resource_id, with_result};

pub(crate) struct WatchTool(pub(crate) Rc<dyn Fn() -> u64>);
impl Tool for WatchTool {
    fn declaration(&self) -> ToolDeclaration {
        native(
            "schedule.watch",
            ToolExposure::Platform,
            ToolInvocation::Both,
            "Suspend for a durable timer, GitHub pull request check, or webhook.",
            variants(vec![
                action(
                    "timer",
                    json!({ "after_seconds": integer(), "until": text(), "reason": text() }),
                    &["reason"],
                ),
                action(
                    "github_pr",
                    json!({ "repository": text(), "pull_request": integer(), "head": text(), "check_run": text() }),
                    &["repository", "pull_request", "head"],
                ),
                action(
                    "webhook",
                    json!({ "filter": { "type": "object" } }),
                    &["filter"],
                ),
                action("cancel", json!({ "id": text() }), &["id"]),
            ]),
        )
    }
    fn access(&self) -> ToolAccess {
        ToolAccess::Root
    }
    fn effect(&self, _: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::Calls)
    }
    fn exec<'a>(
        &'a self,
        id: EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result: Result<Value> = async {
                let directive = directive(
                    effect_resource_id("watch", id),
                    (self.0)(),
                    input.call.arguments,
                )?;
                let result = match &directive {
                    WatchDirective::Register(record) => {
                        output.wait = Some(ToolWait::Dormant);
                        json!({ "id": record.id, "trigger": record.trigger })
                    }
                    WatchDirective::Cancel(id) => json!({ "id": id, "status": "cancelled" }),
                };
                output.watches.push(directive);
                Ok(result)
            }
            .await;
            Ok(with_result(output, result))
        })
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Timer {
        after_seconds: Option<u64>,
        until: Option<String>,
        reason: String,
    },
    GithubPr {
        repository: String,
        pull_request: u64,
        head: String,
        check_run: Option<String>,
    },
    Webhook {
        filter: Value,
    },
    Cancel {
        id: String,
    },
}

pub(crate) fn directive(id: String, now: u64, arguments: Value) -> Result<WatchDirective> {
    let input: Input = args(arguments)?;
    let (trigger, reason) = match input {
        Input::Timer {
            after_seconds,
            until,
            reason,
        } => {
            let at = match (after_seconds, until) {
                (Some(seconds), None) => seconds
                    .checked_mul(1_000)
                    .and_then(|ms| now.checked_add(ms)),
                (None, Some(until)) => {
                    let until = OffsetDateTime::parse(&until, &Rfc3339).map_err(Error::external)?;
                    u64::try_from(until.unix_timestamp_nanos().div_euclid(1_000_000)).ok()
                }
                _ => {
                    return Err(Error::invalid(
                        "timer requires exactly one of after_seconds or until",
                    ));
                }
            }
            .ok_or_else(|| Error::invalid("timer deadline is out of range"))?;
            if at <= now || reason.trim().is_empty() {
                return Err(Error::invalid(
                    "timer requires a future deadline and nonempty reason",
                ));
            }
            (WatchTrigger::Timer { at }, reason)
        }
        Input::GithubPr {
            repository,
            pull_request,
            head,
            check_run,
        } => {
            if !valid_repository(&repository) || pull_request == 0 || head.trim().is_empty() {
                return Err(Error::invalid(
                    "GitHub watch requires owner/repo, a PR number and a head",
                ));
            }
            let reason = format!("GitHub {repository}#{pull_request}");
            let filter = json!({ "type": "github_pr", "repository": repository, "pull_request": pull_request, "head": head, "check_run": check_run });
            (WatchTrigger::External { filter }, reason)
        }
        Input::Webhook { filter } => {
            if !filter.is_object() {
                return Err(Error::invalid("webhook filter requires an object"));
            }
            (
                WatchTrigger::External {
                    filter: json!({ "type": "webhook", "filter": filter }),
                },
                "Webhook".to_owned(),
            )
        }
        Input::Cancel { id } => return Ok(WatchDirective::Cancel(id)),
    };
    Ok(WatchDirective::Register(WatchRecord::new(
        id, trigger, reason,
    )))
}

fn valid_repository(repository: &str) -> bool {
    repository.split_once('/').is_some_and(|(owner, name)| {
        [owner, name].into_iter().all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timers_resolve_to_siphon_milliseconds() {
        let now = 1_000;
        for input in [
            json!({ "action": "timer", "after_seconds": 2, "reason": "wake up" }),
            json!({ "action": "timer", "until": "1970-01-01T00:00:03Z", "reason": "wake up" }),
        ] {
            assert!(matches!(
                directive("timer".into(), now, input),
                Ok(WatchDirective::Register(WatchRecord {
                    trigger: WatchTrigger::Timer { at: 3_000 },
                    ..
                }))
            ));
        }
    }
}
