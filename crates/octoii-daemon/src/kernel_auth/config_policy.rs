//! Declarative policy applied after the caller's capability Gate.

use octoii_core::{AccessMode, CallerPrincipal, GateError, Kernel, ProcId, SpawnRequest};
use octoii_protocol::{config::PolicyRules, tools::ToolId};

use crate::{exec::Result, store::host_error};

pub(crate) struct ConfigPolicy {
    profile: PolicyRules,
    workspace: Option<PolicyRules>,
}

#[derive(Clone)]
pub(crate) struct ApprovedTool {
    pub(crate) name: String,
    pub(crate) policies: [[u8; 32]; 2],
}

tokio::task_local! {
    static APPROVED_TOOL: Option<ApprovedTool>;
}

pub(crate) fn approved_tool() -> Option<ApprovedTool> {
    APPROVED_TOOL.try_with(Clone::clone).ok().flatten()
}

pub(crate) async fn with_approved_tool<T>(
    approval: Option<ApprovedTool>,
    operation: impl Future<Output = T>,
) -> T {
    APPROVED_TOOL.scope(approval, operation).await
}

impl ConfigPolicy {
    pub(crate) fn digest(&self) -> Result<[u8; 32]> {
        let policy = serde_json::to_vec(&(&self.profile, &self.workspace)).map_err(host_error)?;
        Ok(blake3::derive_key("octoii/v1/tool-policy", &policy))
    }
    pub(crate) fn new(profile: PolicyRules, workspace: Option<PolicyRules>) -> Self {
        Self { profile, workspace }
    }

    pub(crate) fn cap_budget(&self, request: &mut SpawnRequest) {
        if let Some(limit) = self.child_limit() {
            let budget = request.budget.get_or_insert_with(Default::default);
            budget.max_concurrent_children = budget.max_concurrent_children.min(limit);
        }
    }

    pub(crate) fn check_access(&self, access: AccessMode) -> Result<()> {
        if self
            .rules()
            .filter_map(|policy| policy.max_access_mode)
            .any(|limit| access > limit)
        {
            return Err(GateError::AccessEscalation.into());
        }
        Ok(())
    }

    pub(crate) fn check_children(
        &self,
        kernel: &Kernel,
        principal: &CallerPrincipal,
        reserved: Option<ProcId>,
    ) -> std::result::Result<(), GateError> {
        let Some(limit) = self.child_limit() else {
            return Ok(());
        };
        let Some(claims) = principal.proc_claims() else {
            return Ok(());
        };
        kernel.check_concurrent_children(claims.instance, limit, reserved)
    }

    pub(crate) fn check_tool(&self, name: &str, paths: &[&str]) -> Result<()> {
        use octoii_protocol::config::PolicyDecision;

        let tool: ToolId = name.parse().map_err(host_error)?;
        let mut approval = false;
        for rule in self.rules() {
            match rule.decision(&tool, paths) {
                PolicyDecision::Deny => return Err(GateError::Unauthorized.into()),
                PolicyDecision::RequireApproval => approval = true,
                PolicyDecision::Allow => {}
            }
        }
        if approval {
            if let Some(capability) = approved_tool()
                && capability.name == name
                && capability.policies.contains(&self.digest()?)
            {
                return Ok(());
            }
            return Err(GateError::PolicyApprovalRequired { tool: name.into() }.into());
        }
        Ok(())
    }

    fn child_limit(&self) -> Option<u16> {
        self.rules()
            .filter_map(|policy| policy.max_concurrent_children)
            .min()
    }

    fn rules(&self) -> impl Iterator<Item = &PolicyRules> {
        std::iter::once(&self.profile).chain(self.workspace.iter())
    }
}
