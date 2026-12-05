use std::rc::Rc;

use octoii_core::extension::LocalFuture;
use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    extension::Tool,
    permissions::{Effect, ToolAccess},
    tool_contract::{ToolEffectInput, ToolEffectOutput},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::tool_result;
use crate::tool_schema::{integer, native, object, text};
use crate::{Error, Result, args};

pub(crate) struct WebSearchTool(pub(crate) Option<Rc<dyn WebSearchProvider>>);
impl Tool for WebSearchTool {
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Local
    }

    fn declaration(&self) -> ToolDeclaration {
        native(
            "web.search",
            ToolExposure::NativeDefault,
            ToolInvocation::Both,
            "Search the web through the configured search provider.",
            object(json!({"query":text(),"limit":integer()}), &["query"]),
        )
    }
    fn access(&self) -> ToolAccess {
        ToolAccess::All
    }
    fn effect(&self, _: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::Reads)
    }
    fn exec<'a>(
        &'a self,
        _: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            Ok(tool_result(
                search(self.0.as_deref(), input.call.arguments).await,
            ))
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}
pub trait WebSearchProvider {
    fn search<'a>(&'a self, query: &'a str, limit: usize) -> LocalFuture<'a, Vec<SearchHit>>;
}
pub(crate) async fn search(
    provider: Option<&dyn WebSearchProvider>,
    input: Value,
) -> Result<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Query {
        query: String,
        limit: Option<usize>,
    }
    let query: Query = args(input)?;
    if query.query.trim().is_empty() || query.query.len() > 1024 {
        return Err(Error::invalid("search query must contain 1 to 1024 bytes"));
    }
    let provider = provider.ok_or(Error::Missing("web search provider"))?;
    Ok(json!(
        provider
            .search(&query.query, query.limit.unwrap_or(5).clamp(1, 20))
            .await
            .map_err(Error::External)?
    ))
}
