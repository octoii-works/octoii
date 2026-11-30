//! Host composition for the native driver, observations and process lifetime.

use std::{cell::Cell, future::Future, pin::Pin};

use bytes::Bytes;
use octoii_core::{
    agent::{ActDecision, LlmTurnInput, TurnInterceptor},
    harness::HarnessDispatch,
    permissions::{Effect, Mode},
    schema::Audience,
};
use siphon::kernel::{Metric, MetricsSink};
use tokio::sync::mpsc;

use crate::{Result, runner::ThreadRunner};

pub(crate) trait StepDriver {
    fn reason<'a>(&'a self, runner: &'a ThreadRunner, input: LlmTurnInput) -> ReasonFuture<'a>;

    fn harness<'a>(
        &'a self,
        _: &'a ThreadRunner,
        _: siphon_durable::EffectId,
        _: HarnessDispatch,
    ) -> ReasonFuture<'a> {
        Box::pin(async { Err(crate::Error::UnsupportedTarget) })
    }
}

pub(crate) type ReasonFuture<'a> = Pin<Box<dyn Future<Output = Result<Bytes>> + 'a>>;

pub(crate) struct RemoteCommandPolicy(pub(crate) Option<Box<dyn TurnInterceptor>>);

impl TurnInterceptor for RemoteCommandPolicy {
    fn before_act(&self, effect: &Effect, mode: Mode, audience: Audience) -> ActDecision {
        let prior = self.0.as_ref().map_or(ActDecision::Allow, |policy| {
            policy.before_act(effect, mode, audience)
        });
        if prior == ActDecision::Allow && matches!(effect, Effect::Runs { .. }) {
            ActDecision::Ask
        } else {
            prior
        }
    }
}

pub(crate) struct OctoiiNative;

impl StepDriver for OctoiiNative {
    fn reason<'a>(&'a self, runner: &'a ThreadRunner, input: LlmTurnInput) -> ReasonFuture<'a> {
        Box::pin(runner.native_reason(input))
    }
}

/// Consumers process metrics off the execution path. The runtime takes only a
/// bounded sender and neither waits for observers nor exposes tool payloads.
pub trait RuntimeObserver {
    fn metrics(&self) -> mpsc::Sender<Metric>;
}

pub(crate) struct ObservedMetrics(pub(crate) mpsc::Sender<Metric>);

impl MetricsSink for ObservedMetrics {
    fn record(&self, metric: Metric) {
        let _ = self.0.try_send(metric);
    }
}

/// Admission and drain policy for locally supervised thread processes.
pub trait ProcessSupervisor {
    fn accepts_new_work(&self) -> bool;
    fn begin_drain(&self);
}

#[derive(Default)]
pub(crate) struct GracefulDrain(Cell<bool>);

impl ProcessSupervisor for GracefulDrain {
    fn accepts_new_work(&self) -> bool {
        !self.0.get()
    }

    fn begin_drain(&self) {
        self.0.set(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observer_backpressure_does_not_delay_the_runtime() {
        let (tx, mut rx) = mpsc::channel(1);
        let sink = ObservedMetrics(tx);
        sink.record(Metric::CacheHit);
        sink.record(Metric::CacheMiss);
        assert_eq!(rx.try_recv(), Ok(Metric::CacheHit));
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}
