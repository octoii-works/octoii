use std::collections::BTreeSet;

pub struct StateVerifier;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum VerificationError {
    #[error("serialized data contains redacted plaintext")]
    SensitiveOutput,
    #[error("a script has duplicate, zero or out-of-order child identities")]
    ScriptPending,
}

impl StateVerifier {
    pub fn proc_kernel(
        kernel: &crate::proc_kernel::Kernel,
    ) -> Result<(), crate::proc_kernel::GateError> {
        kernel.verify()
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
        let redacted = serde_json::to_vec(&Redacted::new(secret)).unwrap();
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
