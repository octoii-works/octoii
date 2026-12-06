//! Encrypted cross-device profile preferences. Credentials live in Secrets.

use serde::{Deserialize, Serialize};

use crate::{GateError, ProcBudget};

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Preferences {
    pub default_model: Option<String>,
    pub default_proc_budget: ProcBudget,
    pub security: SecurityPreferences,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityPreferences {
    pub require_biometrics: bool,
}

impl Preferences {
    pub fn validate(&self) -> Result<(), GateError> {
        if self.default_proc_budget.max_depth > ProcBudget::DEPTH_LIMIT
            || self.default_model.as_deref().is_some_and(|model| {
                model.len() > 160
                    || model
                        .chars()
                        .any(|ch| ch.is_control() || ch.is_whitespace())
                    || model
                        .split_once('/')
                        .is_none_or(|(provider, id)| provider.is_empty() || id.is_empty())
            })
        {
            return Err(GateError::InvalidRequest(
                "invalid model reference or default Proc budget".into(),
            ));
        }
        Ok(())
    }
}
