use crate::{Error, Result, args};
use octoii_core::extension::LocalFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
