use std::time::Duration;

use bytes::Bytes;
use octoii_core::agent::{AgentState, WATCH_TOPIC, WatchTrigger, WatchWake};
use octoii_core::schema::{STATE, decode, encode};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use siphon_durable::{RoutedSignal, SignalId};

use crate::{LocalProfile, Result};
use octoii_runtime::LocalScope;

#[derive(Clone)]
pub(crate) struct GitHubObserver {
    client: Client,
}

#[derive(Deserialize)]
struct GitHubWatch {
    repository: String,
    pull_request: u64,
    head: String,
    check_run: Option<String>,
}

#[derive(Deserialize)]
struct PullRequest {
    state: String,
    merged: bool,
    head: PullRequestHead,
}

#[derive(Deserialize)]
struct PullRequestHead {
    sha: String,
}

#[derive(Deserialize, Serialize)]
struct CheckRun {
    id: u64,
    name: String,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct Checks {
    check_runs: Vec<CheckRun>,
}

#[derive(Deserialize)]
struct CombinedStatus {
    state: String,
}

impl GitHubObserver {
    pub(crate) fn new() -> Result<Self> {
        let client = Client::builder()
            .user_agent("octoii-daemon")
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(std::io::Error::other)?;
        Ok(Self { client })
    }

    pub(crate) async fn poll(
        &self,
        profile: &LocalProfile,
        scope: &LocalScope,
    ) -> Result<Vec<RoutedSignal>> {
        let snapshot = scope.reader().snapshot().await?;
        let Some(value) = scope.reader().get(&snapshot, STATE).await? else {
            return Ok(Vec::new());
        };
        let state: AgentState = decode(value.as_ref())?;
        let token = profile.secret("github").await?;
        let token = token.as_ref().map(|record| &record.value);
        let mut ready = Vec::new();
        for (id, watch) in state.active_watches {
            if !watch.is_armed() {
                continue;
            }
            let WatchTrigger::External { filter } = watch.trigger else {
                continue;
            };
            if filter["type"] != "github_pr" {
                continue;
            }
            let watched: GitHubWatch = serde_json::from_value(filter)?;
            let payload = match self.observe(&watched, token).await {
                Ok(Some(payload)) => payload,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(watch = %id, %error, "GitHub watch poll failed");
                    continue;
                }
            };
            let hash = blake3::derive_key("octoii/v1/watch-observation", id.as_bytes());
            ready.push(RoutedSignal {
                id: SignalId(*hash.first_chunk().expect("signal ID fits in BLAKE3 hash")),
                target: scope.id(),
                topic: Bytes::from_static(WATCH_TOPIC),
                payload: encode(&WatchWake { id, payload })?,
            });
        }
        Ok(ready)
    }

    async fn observe(
        &self,
        watch: &GitHubWatch,
        token: Option<&octoii_core::secrets::Redacted<String>>,
    ) -> reqwest::Result<Option<Value>> {
        let pull = watch.pull_request.to_string();
        let pull_url = github_url(watch, &["pulls", &pull]);
        let pull = self.get::<PullRequest>(pull_url, token).await?;
        if pull.head.sha != watch.head || pull.state == "closed" {
            return Ok(Some(json!({
                "state": pull.state,
                "head": pull.head.sha,
                "previous_head": watch.head,
                "merged": pull.merged,
            })));
        }

        if let Some(name) = &watch.check_run {
            let mut url = github_url(watch, &["commits", &watch.head, "check-runs"]);
            url.query_pairs_mut().append_pair("check_name", name);
            let checks = self.get::<Checks>(url, token).await?;
            return Ok(checks
                .check_runs
                .into_iter()
                .find(|check| {
                    check.head_sha == watch.head
                        && check.name == *name
                        && check.status == "completed"
                })
                .map(|check| json!(check)));
        }
        let url = github_url(watch, &["commits", &watch.head, "status"]);
        let status = self.get::<CombinedStatus>(url, token).await?;
        Ok(
            matches!(status.state.as_str(), "success" | "failure" | "error")
                .then(|| json!({ "head": watch.head, "state": status.state })),
        )
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        url: Url,
        token: Option<&octoii_core::secrets::Redacted<String>>,
    ) -> reqwest::Result<T> {
        let mut request = self
            .client
            .get(url)
            .header("accept", "application/vnd.github+json");
        if let Some(token) = token {
            request = token.with(|value| request.bearer_auth(value));
        }
        request.send().await?.error_for_status()?.json().await
    }
}

fn github_url(watch: &GitHubWatch, tail: &[&str]) -> Url {
    let mut url = Url::parse("https://api.github.com/repos/").expect("fixed GitHub endpoint");
    url.path_segments_mut()
        .expect("GitHub URL supports paths")
        .pop_if_empty()
        .extend(watch.repository.split('/'))
        .extend(tail);
    url
}
