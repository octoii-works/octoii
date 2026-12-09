use std::collections::{BTreeMap, BTreeSet};

use octoii_core::{CallerPrincipal, GateError, Operation, WorkspaceRegistration};
use octoii_protocol::syscall::{SessionSearch, SessionSearchReply};

use crate::hub::search::EntryIndex;

use super::{ProcManager, Result};

pub(super) const SEARCH_TOOL: &str = "session.search";

impl ProcManager {
    pub(super) async fn session_search(
        &self,
        caller: &CallerPrincipal,
        request: SessionSearch,
    ) -> Result<SessionSearchReply> {
        let limit = request.limit.unwrap_or(10);
        let query = EntryIndex::query(&request.query)
            .filter(|_| (1..=30).contains(&limit))
            .ok_or_else(|| {
                GateError::InvalidRequest(
                    "session.search requires text and a limit between 1 and 30".into(),
                )
            })?;
        let now = self.now();
        self.kernel
            .authorize(caller, Operation::ListSessions, now)?;
        let session = request
            .session_id
            .or_else(|| caller.proc_claims().map(|claims| claims.session));
        let workspace = if let Some(session) = session {
            self.kernel
                .authorize(caller, Operation::ReadSession(session), now)?;
            let workspace = self.state.policy_workspace(session)?;
            if request.workspace_id.is_some_and(|id| id != workspace.id) {
                return Err(GateError::Unauthorized.into());
            }
            Some(workspace)
        } else {
            request
                .workspace_id
                .map(|id| self.kernel.workspace(id).ok_or(GateError::UnknownWorkspace))
                .transpose()?
        };
        let candidates = self.kernel.inspect(|kernel| {
            kernel
                .processes()
                .filter_map(|record| {
                    let id = record.session_id;
                    if session.is_some_and(|session| id != session) {
                        return None;
                    }
                    let instance = record.instance();
                    kernel
                        .authorize(caller, Operation::ReadSession(id), now)
                        .ok()?;
                    kernel
                        .authorize(caller, Operation::ReadProc(instance), now)
                        .ok()?;
                    let destination = kernel.session(id)?.workspace;
                    workspace
                        .as_ref()
                        .is_none_or(|scope| scope.id == destination)
                        .then_some((instance, id, destination))
                })
                .collect::<Vec<_>>()
        });
        let mut allowed = BTreeMap::new();
        if let Some(workspace) = workspace {
            self.search_policy(&workspace).await?;
            allowed.insert(workspace.id, workspace);
        } else {
            self.state
                .config
                .policies(None)?
                .check_tool(SEARCH_TOOL, &[])?;
            let workspaces: BTreeSet<_> = candidates
                .iter()
                .map(|(_, _, workspace)| *workspace)
                .collect();
            for id in workspaces {
                if let Some(workspace) = self.kernel.workspace(id)
                    && self.search_policy(&workspace).await.is_ok()
                {
                    allowed.insert(id, workspace);
                }
            }
        }
        let candidates = candidates
            .into_iter()
            .filter(|(_, _, id)| allowed.contains_key(id));
        let matching = self.state.index.matching_sessions(
            candidates.clone().map(|(proc, session, _)| (proc, session)),
            &query,
        );
        let mut readable = BTreeSet::new();
        for session in matching {
            if self.store.can_read_session(session).await {
                readable.insert(session);
            }
        }
        let now = self.now();
        self.kernel
            .authorize(caller, Operation::ListSessions, now)?;
        let records = candidates.filter_map(|(instance, session, id)| {
            if !readable.contains(&session) {
                return None;
            }
            self.kernel
                .authorize(caller, Operation::ReadSession(session), now)
                .ok()?;
            self.kernel
                .authorize(caller, Operation::ReadProc(instance), now)
                .ok()?;
            if self.kernel.proc(instance).ok()?.session_id != session {
                return None;
            }
            let workspace = self.state.policy_workspace(session).ok()?;
            if allowed.get(&id) != Some(&workspace) {
                return None;
            }
            self.state
                .workspace_policy(&workspace)
                .ok()?
                .check_tool(SEARCH_TOOL, &[])
                .ok()?;
            Some((instance, session))
        });
        Ok(SessionSearchReply {
            matches: self
                .state
                .index
                .transcript_matches(records, &query, limit as usize),
        })
    }

    async fn search_policy(&self, workspace: &WorkspaceRegistration) -> Result<()> {
        self.state.ensure_policy_workspace(workspace).await?;
        self.state
            .workspace_policy(workspace)?
            .check_tool(SEARCH_TOOL, &[])
    }
}

#[cfg(test)]
mod tests {
    use octoii_core::{
        AccessMode, DriverAdmission, DriverKind, EntryBody, EntryId, EntryKey, MessageRole,
        NoticeKind, ProcEntry, ProcKind, ProcRecord, RunId, SessionId, SpawnRequest, WorkspaceId,
    };
    use octoii_protocol::{
        config_rpc::ConfigRequest,
        syscall::{Syscall, SyscallReply},
        tools::ToolRequest,
    };
    use serde_json::json;

    use super::*;

    async fn session(runtime: &ProcManager, workspace: WorkspaceId) -> SessionId {
        let reply = runtime
            .call(
                &CallerPrincipal::human_root(),
                Syscall::SessionCreate {
                    workspace,
                    title: "Search fixture".into(),
                },
            )
            .await
            .unwrap();
        let SyscallReply::Session(session) = reply else {
            panic!("expected Session")
        };
        session.id
    }

    async fn transcript(runtime: &ProcManager, session: SessionId, label: &str) -> ProcRecord {
        let human = CallerPrincipal::human_root();
        let reply = runtime
            .call(
                &human,
                Syscall::Spawn {
                    session,
                    spec: SpawnRequest {
                        kind: ProcKind::Agent,
                        driver: DriverKind::Builtin,
                        access_mode: AccessMode::Full,
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap();
        let SyscallReply::Spawned(record) = reply else {
            panic!("expected Proc")
        };
        let (_, delta) = runtime
            .kernel
            .stage(|tx| {
                tx.complete_start(
                    record.instance(),
                    DriverAdmission {
                        account_authorized: true,
                        ..Default::default()
                    },
                    runtime.now(),
                )
            })
            .unwrap();
        runtime.state.clone().publish(delta).await.unwrap();
        let record = runtime.kernel.proc(record.instance()).unwrap();
        let generation = runtime.state.policy_workspace(session).unwrap().generation;
        let dispatch = runtime
            .store
            .reserve_dispatch(
                &record,
                &format!("User Décision {label}"),
                None,
                generation,
                &[],
            )
            .await
            .unwrap();
        runtime
            .store
            .finish_dispatch(
                &record,
                &dispatch,
                NoticeKind::Completed,
                &[ProcEntry {
                    key: EntryKey {
                        run_id: RunId("response".into()),
                        entry_id: EntryId("message".into()),
                    },
                    dispatch_id: Some(dispatch.id),
                    revision: 1,
                    timestamp_ms: None,
                    body: EntryBody::Message {
                        role: MessageRole::Assistant,
                        markdown: format!("Assistant Décision {label}"),
                        attachments: Vec::new(),
                    },
                }],
            )
            .await
            .unwrap();
        record
    }

    #[test]
    fn registry_searches_both_roles_with_scope_policy_and_limits() {
        crate::test_support::hub::run_native_fixture(|| async {
            let profile_dir = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(profile_dir.path()).await.unwrap();
            let runtime = ProcManager::open(&profile, profile_dir.path().join("search.sock"), None)
                .await
                .unwrap();
            let human = CallerPrincipal::human_root();
            let first = tempfile::tempdir().unwrap();
            let second = tempfile::tempdir().unwrap();
            let mut workspace_ids = Vec::new();
            for dir in [&first, &second] {
                let reply = runtime
                    .call(
                        &human,
                        Syscall::WorkspaceRegister {
                            path: dir.path().into(),
                            id: None,
                        },
                    )
                    .await
                    .unwrap();
                let SyscallReply::Workspace(row) = reply else {
                    panic!("expected Workspace")
                };
                workspace_ids.push(row.id);
            }
            let [home, outside] = workspace_ids[..] else {
                unreachable!()
            };
            let own_session = session(&runtime, home).await;
            let same_workspace = session(&runtime, home).await;
            let other_workspace = session(&runtime, outside).await;
            let owner = transcript(&runtime, own_session, "owner").await;
            let sibling = transcript(&runtime, own_session, "sibling").await;
            transcript(&runtime, same_workspace, "neighbor").await;
            transcript(&runtime, other_workspace, "outside").await;
            let mut state = runtime.state.clone();
            for _ in 0..4 {
                state.refresh_index().await.unwrap();
            }

            let search = |session_id, workspace_id, limit| SessionSearch {
                query: "décision".into(),
                session_id,
                workspace_id,
                limit,
            };
            let run = ToolRequest::Run {
                session: None,
                tool: SEARCH_TOOL.parse().unwrap(),
                arguments_json: json!({"query":"décision"}).to_string(),
            };
            let SyscallReply::Tool(result) =
                runtime.call(&human, Syscall::Tool(run)).await.unwrap()
            else {
                panic!("expected tool result")
            };
            let result: SessionSearchReply = serde_json::from_str(&result.json).unwrap();
            assert_eq!(result.matches.len(), 8);
            assert_eq!(
                result
                    .matches
                    .iter()
                    .filter(|hit| hit.role == MessageRole::User)
                    .count(),
                4
            );
            assert_eq!(
                result
                    .matches
                    .iter()
                    .filter(|hit| hit.role == MessageRole::Assistant)
                    .count(),
                4
            );
            assert!(
                result
                    .matches
                    .iter()
                    .all(|hit| hit.timestamp_ms.is_some() && hit.snippet.contains("Décision"))
            );
            assert_eq!(
                runtime
                    .session_search(&human, search(None, Some(home), None))
                    .await
                    .unwrap()
                    .matches
                    .len(),
                6
            );
            assert_eq!(
                runtime
                    .session_search(&human, search(None, None, Some(1)))
                    .await
                    .unwrap()
                    .matches
                    .len(),
                1
            );
            for limit in [0, 31] {
                assert!(matches!(
                    runtime
                        .session_search(&human, search(None, None, Some(limit)))
                        .await,
                    Err(crate::error::DaemonError::Gate(GateError::InvalidRequest(
                        _
                    )))
                ));
            }

            let agent = CallerPrincipal::from_proc_claims(
                runtime
                    .kernel
                    .proc_claims(owner.instance(), runtime.now() + 60_000)
                    .unwrap(),
            );
            let hits = runtime
                .session_search(&agent, search(None, None, None))
                .await
                .unwrap()
                .matches;
            assert_eq!(hits.len(), 2);
            assert!(
                hits.iter()
                    .all(|hit| hit.session_id == own_session && hit.proc_id != sibling.id)
            );
            for denied in [
                search(Some(same_workspace), None, None),
                search(None, Some(outside), None),
            ] {
                assert!(matches!(
                    runtime.session_search(&agent, denied).await,
                    Err(crate::error::DaemonError::Gate(GateError::Unauthorized))
                ));
            }
            let catalog = runtime
                .tool_catalog(&agent, Some(own_session))
                .await
                .unwrap();
            assert!(catalog.functions().windows(2).all(|pair| pair[0] < pair[1]));

            let settings = second.path().join(".octoii");
            std::fs::create_dir(&settings).unwrap();
            std::fs::write(
                settings.join("octoii.jsonc"),
                r#"{"version":1,"policy":{"deny_tools":[{"tool":"session.search"}]}}"#,
            )
            .unwrap();
            runtime
                .call(
                    &human,
                    Syscall::Config(ConfigRequest::Reload {
                        workspace: Some(outside),
                    }),
                )
                .await
                .unwrap();
            assert!(matches!(
                runtime
                    .session_search(&human, search(None, Some(outside), None))
                    .await,
                Err(crate::error::DaemonError::Gate(GateError::Unauthorized))
            ));
            let hits = runtime
                .session_search(&human, search(None, None, None))
                .await
                .unwrap()
                .matches;
            assert!(hits.iter().all(|hit| hit.session_id != other_workspace));
            assert_eq!(hits.len(), 6);
            runtime.shutdown_store().await.unwrap();
        });
    }
}
