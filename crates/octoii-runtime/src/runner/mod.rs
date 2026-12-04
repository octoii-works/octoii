//! Dispatches durable effects to model, policy and tool capability handlers.
mod catalogue;
mod compact;
mod files;
mod llm;
pub use llm::BuiltinModel;
mod review;
mod tool;

use std::{path::PathBuf, rc::Rc, sync::Arc};

use bytes::Bytes;
use octoii_ai::models::Models;
use octoii_core::{
    agent::{
        GRANT_EFFECT_KIND, LLM_EFFECT_KIND, MANAGED_RECONCILE_EFFECT_KIND, REVIEW_EFFECT_KIND,
    },
    catalog::HostCheckout,
    compaction::{COMPACT_EFFECT_KIND, CONTEXT_OVERFLOW},
    extension::Registrar,
    llm::LlmError,
    schema::{ThreadMeta, decode},
    stream::LiveEventBus,
};
use octoii_ext_std::{BlobStager, ScriptResidency};
use siphon_durable::{EffectId, EffectRunner};
use siphon_store::{DeviceId, ScopeId};

use crate::{Error, ExecutionScope, LocalProfile, managed_tools::ManagedDispatch, spi::StepDriver};

const CONTROL_BUDGET: usize = 48 * 1024;
const EFFECT_RECORD_OVERHEAD: usize = 32;

#[derive(Clone)]
pub(crate) struct ThreadRunner {
    pub(crate) profile: Rc<LocalProfile>,
    pub(crate) scope: Rc<ExecutionScope>,
    pub(crate) metadata: ThreadMeta,
    pub(crate) effective_root: Option<PathBuf>,
    pub(crate) workspace_host: DeviceId,
    pub(crate) workspace_checkout: Option<HostCheckout>,
    pub(crate) remote_host: Option<DeviceId>,
    pub(crate) blobs: Rc<BlobStager>,
    pub(crate) script_residency: Rc<ScriptResidency>,
    pub(crate) registrar: Rc<Registrar>,
    pub(crate) live: LiveEventBus,
    pub(crate) hub: Option<crate::HubClient>,
    pub(crate) models: Option<Arc<Models>>,
    pub(crate) openrouter_catalogue: Rc<tokio::sync::OnceCell<Vec<octoii_ai::catalogue::Model>>>,
    pub(crate) reviewer: Option<String>,
    pub(crate) context_read_mode: crate::ContextReadMode,
    pub(crate) driver: Rc<dyn StepDriver>,
}

impl EffectRunner for ThreadRunner {
    async fn run(
        &self,
        _scope: ScopeId,
        id: EffectId,
        kind: Bytes,
        payload: Bytes,
    ) -> std::result::Result<Bytes, Bytes> {
        let result = match kind.as_ref() {
            LLM_EFFECT_KIND => match decode(&payload) {
                Ok(input) => self.driver.reason(self, input).await,
                Err(error) => Err(error.into()),
            },
            octoii_core::harness::EFFECT_KIND => match decode(&payload) {
                Ok(input) => self.driver.harness(self, id, input).await,
                Err(error) => Err(error.into()),
            },
            COMPACT_EFFECT_KIND => self.compact(&payload).await,
            REVIEW_EFFECT_KIND => self.review(&payload).await,
            GRANT_EFFECT_KIND => self.grant(&payload).await,
            MANAGED_RECONCILE_EFFECT_KIND => {
                self.tool(id, &payload, ManagedDispatch::Reconcile).await
            }
            _ if kind.starts_with(b"tool.") => {
                self.tool(id, &payload, ManagedDispatch::Start).await
            }
            _ => Err(Error::UnsupportedTarget),
        };
        let result = result.map_err(|error| {
            if matches!(error, Error::Provider(LlmError::ContextOverflow)) {
                Bytes::from_static(CONTEXT_OVERFLOW)
            } else {
                Bytes::from(error.to_string())
            }
        });
        // Siphon retains the request and outcome together in the effect record.
        let limit =
            CONTROL_BUDGET.saturating_sub(kind.len() + payload.len() + EFFECT_RECORD_OVERHEAD);
        match result {
            Ok(output) if output.len() <= limit => Ok(output),
            Ok(_) => Err(Bytes::from_static(
                b"effect outcome exceeds the durable record budget",
            )),
            Err(error) if error.len() <= limit => Err(error),
            Err(_) => Err(Bytes::from_static(
                b"effect failed beyond the durable record budget",
            )),
        }
    }
}
