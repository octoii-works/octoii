use std::collections::BTreeMap;

pub struct StateVerifier;

impl StateVerifier {
    pub fn kernel(kernel: &crate::Kernel) -> Result<(), crate::GateError> {
        kernel.verify()
    }

    /// Check the exact staged rows and indexed dependencies of a mutation.
    pub fn verify_mutation(
        kernel: &crate::Kernel,
        delta: &crate::KernelDelta,
    ) -> Result<(), crate::GateError> {
        kernel.verify_changes(delta)
    }

    pub(crate) fn proc_budgets(kernel: &crate::Kernel) -> Result<(), crate::GateError> {
        let mut active = BTreeMap::<_, u64>::new();
        let mut spent = BTreeMap::<_, u64>::new();
        let mut child_usage = BTreeMap::<_, (u64, u128)>::new();
        for proc in kernel.processes() {
            if let Some(parent) = proc.spawned_by
                && !proc.state.is_terminal()
            {
                *active.entry(parent).or_default() += 1;
            }
            for ancestor in kernel.ancestry(proc.spawned_by) {
                *spent.entry(ancestor.id).or_default() += 1;
            }
            if let Some(parent) = proc.spawned_by {
                let usage = kernel.policy(proc.instance())?.usage;
                let children = child_usage.entry(parent).or_default();
                children.0 += u64::from(usage.turns);
                children.1 += u128::from(usage.cost_micros);
            }
        }
        for proc in kernel.processes() {
            let usage = kernel.policy(proc.instance())?.usage;
            let children = child_usage.get(&proc.id).copied().unwrap_or_default();
            if active.get(&proc.id).copied().unwrap_or_default()
                > u64::from(proc.budget.max_concurrent_children)
                || spent.get(&proc.id).copied().unwrap_or_default()
                    > u64::from(proc.budget.max_total_spawns)
                || children.0 > u64::from(usage.turns)
                || children.1 > u128::from(usage.cost_micros)
            {
                return Err(crate::GateError::InvalidSnapshot(
                    "process lineage exceeds its persisted budget".into(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::secrets::Redacted;

    #[test]
    fn verifies_redacted_output() {
        let secret = "octoii-redaction-fixture";
        let redacted = serde_json::to_vec(&Redacted::from(secret)).unwrap();
        assert_eq!(redacted, br#""[redacted]""#);
        assert!(
            !redacted
                .windows(secret.len())
                .any(|bytes| bytes == secret.as_bytes())
        );
    }
}
