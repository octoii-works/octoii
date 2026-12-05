use std::{num::NonZeroU64, rc::Rc};

use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::{LocalFuture, Registrar, Tool},
    permissions::{Effect, ToolAccess},
    tool_contract::{ToolEffectInput, ToolEffectOutput, WatchDirective, WatchRecord, WatchTrigger},
};
use octoii_e2ee::ScopeId;
use serde::Deserialize;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    Error, Result, args, effect_resource_id,
    storage::ToolStorage,
    tool_schema::{integer, native, object, tagged, text, variants},
    with_result,
};

#[derive(Clone, Copy)]
enum Operation {
    List,
    Read,
    Create,
    Update,
    Delete,
}

struct ScheduleTool {
    operation: Operation,
    clock: Rc<dyn Fn() -> u64>,
    storage: Rc<dyn ToolStorage>,
    thread_host: Option<Rc<dyn crate::ThreadHost>>,
}

impl Tool for ScheduleTool {
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Local
    }

    fn declaration(&self) -> ToolDeclaration {
        let (name, description, schema) = match self.operation {
            Operation::List => (
                "schedule.list",
                "List schedules registered to this thread.",
                object(json!({}), &[]),
            ),
            Operation::Read => (
                "schedule.read",
                "Read a schedule in this thread.",
                object(json!({"id":text()}), &["id"]),
            ),
            Operation::Create => (
                "schedule.create",
                "Register a durable trigger that wakes this thread when it fires.",
                object(
                    json!({"name":text(),"reason":text(),"trigger":trigger_schema(),"notify_on_settle":{"type":"boolean","default":true}}),
                    &["name", "reason", "trigger"],
                ),
            ),
            Operation::Update => (
                "schedule.update",
                "Change a schedule's name, purpose, or trigger.",
                object(
                    json!({"id":text(),"name":text(),"reason":text(),"trigger":trigger_schema(),"notify_on_settle":{"type":"boolean","default":true}}),
                    &["id"],
                ),
            ),
            Operation::Delete => (
                "schedule.delete",
                "Remove a schedule and cancel its pending alarm.",
                object(json!({"id":text()}), &["id"]),
            ),
        };
        native(
            name,
            ToolExposure::Platform,
            ToolInvocation::Script,
            description,
            schema,
        )
    }

    fn access(&self) -> ToolAccess {
        match self.operation {
            Operation::List | Operation::Read => ToolAccess::All,
            _ => ToolAccess::Working,
        }
    }

    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        match self.operation {
            Operation::List => args::<Empty>(arguments.clone()).map(|_| Effect::Reads),
            Operation::Read => args::<Id>(arguments.clone()).map(|_| Effect::Reads),
            Operation::Create => args::<Create>(arguments.clone()).map(|_| Effect::Calls),
            Operation::Update => args::<Update>(arguments.clone()).map(|_| Effect::Calls),
            Operation::Delete => args::<Id>(arguments.clone()).map(|_| Effect::Calls),
        }
        .map_err(|error| error.to_string())
    }

    fn exec<'a>(
        &'a self,
        id: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result = self.run(id, input.call.arguments, &mut output).await;
            Ok(with_result(output, result))
        })
    }
}

impl ScheduleTool {
    async fn resolve_trigger(&self, trigger: Trigger, now: u64) -> Result<WatchTrigger> {
        let trigger = trigger.resolve(now)?;
        if let WatchTrigger::ThreadSettled { target, .. } = trigger {
            self.thread_host
                .as_ref()
                .ok_or(Error::Missing("thread host"))?
                .authorize_wait(target)
                .await?;
        }
        Ok(trigger)
    }

    async fn run(
        &self,
        id: DispatchId,
        arguments: Value,
        output: &mut ToolEffectOutput,
    ) -> Result<Value> {
        let snapshot = self.storage.snapshot().await?;
        let watches: std::collections::BTreeMap<String, WatchRecord> =
            snapshot.record(b"watches/index").await?.unwrap_or_default();
        let find = |id: &str| watches.get(id).cloned().ok_or(Error::Missing("schedule"));
        let now = (self.clock)();
        let result = match self.operation {
            Operation::List => {
                args::<Empty>(arguments)?;
                return Ok(json!(watches.into_values().collect::<Vec<_>>()));
            }
            Operation::Read => {
                let Id { id } = args(arguments)?;
                return Ok(json!(find(&id)?));
            }
            Operation::Create => {
                let Create {
                    name,
                    reason,
                    trigger,
                    notify_on_settle,
                } = args(arguments)?;
                validate_label(&name)?;
                validate_label(&reason)?;
                let mut record = WatchRecord::automation(
                    effect_resource_id("schedule", id),
                    self.resolve_trigger(trigger, now).await?,
                    name,
                    reason,
                );
                record.notify_on_settle = notify_on_settle.unwrap_or(true);
                let result = json!(record);
                output.watches.push(WatchDirective::Register(record));
                result
            }
            Operation::Update => {
                let Update {
                    id,
                    name,
                    reason,
                    trigger,
                    notify_on_settle,
                } = args(arguments)?;
                let mut record = find(&id)?;
                if let Some(name) = name {
                    validate_label(&name)?;
                    if let Some(automation) = record.automation.as_mut() {
                        automation.name = name;
                    } else {
                        record.automation = Some(octoii_core::tool_contract::Automation {
                            name,
                            last_run: None,
                        });
                    }
                }
                if let Some(reason) = reason {
                    validate_label(&reason)?;
                    record.reason = reason;
                }
                if let Some(trigger) = trigger {
                    record.trigger = self.resolve_trigger(trigger, now).await?;
                    if record.state == octoii_core::tool_contract::AutomationState::Completed {
                        record.state = octoii_core::tool_contract::AutomationState::Scheduled;
                    }
                }
                if let Some(notify) = notify_on_settle {
                    record.notify_on_settle = notify;
                }
                let result = json!(record);
                output.watches.push(WatchDirective::Replace(record));
                result
            }
            Operation::Delete => {
                let Id { id } = args(arguments)?;
                find(&id)?;
                let result = json!({"id":id,"status":"deleted"});
                output.watches.push(WatchDirective::Cancel(id));
                result
            }
        };
        Ok(result)
    }
}

pub(crate) fn register(
    registrar: &mut Registrar,
    clock: Rc<dyn Fn() -> u64>,
    storage: Rc<dyn ToolStorage>,
    thread_host: Option<Rc<dyn crate::ThreadHost>>,
) -> std::result::Result<(), String> {
    for operation in [
        Operation::List,
        Operation::Read,
        Operation::Create,
        Operation::Update,
        Operation::Delete,
    ] {
        registrar.system_tool(Rc::new(ScheduleTool {
            operation,
            clock: clock.clone(),
            storage: storage.clone(),
            thread_host: thread_host.clone(),
        }))?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Id {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: String,
    reason: String,
    trigger: Trigger,
    notify_on_settle: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    id: String,
    name: Option<String>,
    reason: Option<String>,
    trigger: Option<Trigger>,
    notify_on_settle: Option<bool>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Trigger {
    Once {
        after_seconds: Option<u64>,
        until: Option<String>,
    },
    Interval {
        every_seconds: NonZeroU64,
    },
    Cron {
        time: String,
        time_zone: String,
    },
    Webhook {
        filter: Value,
    },
    Thread {
        #[serde(with = "octoii_core::schema::scope_id")]
        id: ScopeId,
        after_turn: Option<u64>,
    },
    External {
        filter: Value,
    },
}

impl Trigger {
    fn resolve(self, now: u64) -> Result<WatchTrigger> {
        match self {
            Self::Once {
                after_seconds,
                until,
            } => {
                let at = match (after_seconds, until) {
                    (Some(seconds), None) => seconds
                        .checked_mul(1_000)
                        .and_then(|ms| now.checked_add(ms)),
                    (None, Some(until)) => {
                        let until =
                            OffsetDateTime::parse(&until, &Rfc3339).map_err(Error::external)?;
                        u64::try_from(until.unix_timestamp_nanos().div_euclid(1_000_000)).ok()
                    }
                    _ => {
                        return Err(Error::invalid(
                            "once requires exactly one of after_seconds or until",
                        ));
                    }
                }
                .filter(|at| *at > now)
                .ok_or_else(|| Error::invalid("schedule requires a future deadline"))?;
                Ok(WatchTrigger::Timer { at })
            }
            Self::Interval { every_seconds } => {
                let every_ms = every_seconds
                    .checked_mul(NonZeroU64::new(1_000).unwrap())
                    .ok_or_else(|| Error::invalid("interval period is out of range"))?;
                let at = now
                    .checked_add(every_ms.get())
                    .ok_or_else(|| Error::invalid("interval deadline is out of range"))?;
                Ok(WatchTrigger::Interval { at, every_ms })
            }
            Self::Cron { time, time_zone } => {
                let time = time.parse().map_err(Error::external)?;
                WatchTrigger::daily(time, time_zone, now)
                    .ok_or_else(|| Error::invalid("invalid daily schedule or time zone"))
            }
            Self::Webhook { filter } => WatchTrigger::webhook(filter)
                .ok_or_else(|| Error::invalid("webhook filter requires an object")),
            Self::Thread { id, after_turn } => Ok(WatchTrigger::ThreadSettled {
                target: id,
                after_turn,
            }),
            Self::External { filter } => {
                if !filter.is_object() {
                    return Err(Error::invalid("external trigger filter requires an object"));
                }
                Ok(WatchTrigger::External { filter })
            }
        }
    }
}

fn trigger_schema() -> Value {
    let thread_id = json!({"type":"string","pattern":"^[a-fA-F0-9]{32}$"});
    variants(vec![
        tagged(
            "kind",
            "once",
            json!({"after_seconds":integer(),"until":text()}),
            &[],
        ),
        tagged(
            "kind",
            "interval",
            json!({"every_seconds":{"type":"integer","minimum":1}}),
            &["every_seconds"],
        ),
        tagged(
            "kind",
            "cron",
            json!({"time":text(),"time_zone":text()}),
            &["time", "time_zone"],
        ),
        tagged(
            "kind",
            "webhook",
            json!({"filter":{"type":"object"}}),
            &["filter"],
        ),
        tagged(
            "kind",
            "thread",
            json!({"id":thread_id,"after_turn":integer()}),
            &["id"],
        ),
        tagged(
            "kind",
            "external",
            json!({"filter":{"type":"object"}}),
            &["filter"],
        ),
    ])
}

fn validate_label(value: &str) -> Result<()> {
    if value.trim().is_empty() || value.len() > 512 {
        return Err(Error::invalid(
            "schedule names and reasons must be nonempty and at most 512 bytes",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_time_triggers_resolve_to_siphon_milliseconds() {
        for input in [
            json!({ "kind": "once", "after_seconds": 2 }),
            json!({ "kind": "once", "until": "1970-01-01T00:00:03Z" }),
        ] {
            assert_eq!(
                args::<Trigger>(input).unwrap().resolve(1_000).unwrap(),
                WatchTrigger::Timer { at: 3_000 }
            );
        }
    }
}
