use std::collections::{BTreeMap, BTreeSet};

pub struct StateVerifier;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum VerificationError {
    #[error("serialized data contains redacted plaintext")]
    SensitiveOutput,
    #[error("a script has duplicate, zero or out-of-order child identities")]
    ScriptPending,
}

impl StateVerifier {
    pub fn kernel(kernel: &crate::Kernel) -> Result<(), crate::GateError> {
        kernel.verify()
    }

    pub(crate) fn proc_budgets(kernel: &crate::Kernel) -> Result<(), crate::GateError> {
        let mut active = BTreeMap::<_, u64>::new();
        let mut spent = BTreeMap::<_, u64>::new();
        for proc in kernel.processes() {
            if let Some(parent) = proc.spawned_by
                && !proc.state.is_terminal()
            {
                *active.entry(parent).or_default() += 1;
            }
            for ancestor in kernel.ancestry(proc.spawned_by) {
                *spent.entry(ancestor.id).or_default() += 1;
            }
        }
        for proc in kernel.processes() {
            if active.get(&proc.id).copied().unwrap_or_default()
                > u64::from(proc.budget.max_concurrent_children)
                || spent.get(&proc.id).copied().unwrap_or_default()
                    > u64::from(proc.budget.max_total_spawns)
            {
                return Err(crate::GateError::InvalidSnapshot(
                    "process lineage exceeds its persisted budget".into(),
                ));
            }
        }
        Ok(())
    }

    pub fn script_pending(
        pending: impl IntoIterator<Item = u32>,
        settled: impl IntoIterator<Item = u32>,
        last_call_id: Option<u32>,
    ) -> Result<(), VerificationError> {
        let mut seen = BTreeSet::new();
        for id in pending.into_iter().chain(settled) {
            if id == 0 || last_call_id.is_none_or(|last| id > last) || !seen.insert(id) {
                return Err(VerificationError::ScriptPending);
            }
        }
        Ok(())
    }

    pub fn redacted_output(serialized: &[u8], sentinel: &[u8]) -> Result<(), VerificationError> {
        if !sentinel.is_empty()
            && serialized
                .windows(sentinel.len())
                .any(|part| part == sentinel)
        {
            return Err(VerificationError::SensitiveOutput);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::Redacted;

    #[test]
    fn verifies_redacted_output() {
        let secret = "octoii-redaction-fixture";
        let redacted = serde_json::to_vec(&Redacted::from(secret)).unwrap();
        assert_eq!(
            StateVerifier::redacted_output(&redacted, secret.as_bytes()),
            Ok(())
        );
        assert_eq!(
            StateVerifier::redacted_output(secret.as_bytes(), secret.as_bytes()),
            Err(VerificationError::SensitiveOutput),
        );
    }
}
