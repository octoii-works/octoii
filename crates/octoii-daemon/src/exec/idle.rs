//! Idle child expiry driven by the daemon's authoritative driver state.

use std::collections::BTreeMap;

use super::{
    CallerPrincipal, Cascade, ExecContext, GateError, ProcInstance, ProcState, Result,
    StructuredProc,
};

impl ExecContext {
    pub(super) async fn reap_idle_children(&mut self, now_ms: u64) {
        let idle = self
            .executions
            .driver_ids(|driver| matches!(driver, StructuredProc::Idle(_)))
            .into_iter()
            .filter_map(|instance| {
                if self.kernel.is_stopping(instance) {
                    return None;
                }
                let record = self.kernel.proc(instance).ok()?;
                if record.state != ProcState::Idle
                    || record.host != self.kernel.host()
                    || self.ensure_session_writer(record.session_id).is_err()
                {
                    return None;
                }
                record.spawned_by?;
                Some((instance, record.budget.idle_ttl_secs?))
            })
            .collect();
        for instance in self.idle_since.update(|rows| expired(rows, idle, now_ms)) {
            if let Err(error) = self.expire_idle_child(instance, now_ms).await {
                tracing::warn!(proc = %instance.proc_id, %error, "could not retire idle child Proc");
            }
        }
    }

    async fn expire_idle_child(&mut self, instance: ProcInstance, now_ms: u64) -> Result<()> {
        let record = self.kernel.proc(instance)?;
        if record.spawned_by.is_none()
            || record.state != ProcState::Idle
            || !self.executions.driver(instance, |driver| {
                matches!(driver, Some(StructuredProc::Idle(_)))
            })
        {
            return Err(GateError::InvalidTransition.into());
        }
        // Complete the existing dispatch journal before publishing a stop fence.
        self.store.reconcile_dispatch(&record).await?;
        let (_, delta) = self.kernel.stage(|tx| {
            let accepted = tx.begin_stop(
                &CallerPrincipal::human_root(),
                instance,
                Cascade::No,
                now_ms,
            )?;
            if accepted != [instance] {
                return Err(GateError::InvalidTransition);
            }
            Ok(accepted)
        })?;
        self.publish(delta).await?;
        drop(self.executions.take_driver(instance));
        self.bearers.retain(|_, claims| claims.instance != instance);
        self.transition(instance, ProcState::Exited { code: None }, now_ms)
            .await
    }
}

fn expired(
    since: &mut BTreeMap<ProcInstance, u64>,
    idle: BTreeMap<ProcInstance, u64>,
    now_ms: u64,
) -> Vec<ProcInstance> {
    since.retain(|instance, _| idle.contains_key(instance));
    idle.into_iter()
        .filter_map(|(instance, ttl)| {
            let since = *since.entry(instance).or_insert(now_ms);
            (now_ms.saturating_sub(since) >= ttl.saturating_mul(1_000)).then_some(instance)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use octoii_core::ProcId;

    use super::*;

    #[test]
    fn idle_expiry_requires_a_continuously_idle_exact_instance() {
        let original = ProcInstance {
            proc_id: ProcId([1; 16]),
            instance_gen: 1,
        };
        let replacement = ProcInstance {
            instance_gen: 2,
            ..original
        };
        let mut since = BTreeMap::new();
        assert!(expired(&mut since, BTreeMap::from([(original, 2)]), 10).is_empty());
        assert!(expired(&mut since, BTreeMap::from([(original, 2)]), 2_009).is_empty());
        assert!(expired(&mut since, BTreeMap::new(), 2_010).is_empty());
        assert!(expired(&mut since, BTreeMap::from([(original, 2)]), 3_000).is_empty());
        assert_eq!(
            expired(&mut since, BTreeMap::from([(original, 2)]), 5_000),
            [original]
        );
        assert!(expired(&mut since, BTreeMap::from([(replacement, 2)]), 5_001).is_empty());
        assert_eq!(
            expired(&mut since, BTreeMap::from([(replacement, 2)]), 7_001),
            [replacement]
        );
    }
}
