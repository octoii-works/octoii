//! Authenticate Memory access before resolving scope on the host.

use octoii_core::memory::{MemoryContext, MemoryReply, MemoryRequest, MemoryScope, NoteAuthor};

use super::{
    CallerPrincipal, GateError, Operation, Result, State, WorkspaceId, WorkspaceRegistration, pty,
    repo_fingerprint,
};

impl State {
    pub(crate) async fn memory(
        &mut self,
        principal: &CallerPrincipal,
        request: MemoryRequest,
        now_ms: u64,
    ) -> Result<MemoryReply> {
        let operation = match &request {
            MemoryRequest::List { .. }
            | MemoryRequest::Search { .. }
            | MemoryRequest::Get { .. }
            | MemoryRequest::Scopes { .. } => Operation::ReadMemory,
            MemoryRequest::Set { .. }
            | MemoryRequest::Remove { .. }
            | MemoryRequest::Archive { .. } => Operation::WriteMemory,
        };
        self.kernel.authorize(principal, operation, now_ms)?;
        if operation == Operation::WriteMemory {
            self.ensure_writer()?;
        }
        if matches!(&request, MemoryRequest::Archive { .. }) {
            self.kernel
                .authorize(principal, Operation::ReadMemory, now_ms)?;
        }
        let home = principal
            .proc_claims()
            .map(|claims| {
                self.kernel
                    .session(claims.session)
                    .map(|session| session.workspace)
                    .ok_or(GateError::Unauthorized)
            })
            .transpose()?;
        let author = principal.proc_claims().map_or(NoteAuthor::Human, |claims| {
            NoteAuthor::Proc(claims.instance)
        });
        match request {
            MemoryRequest::Scopes { workspace } => {
                let context = MemoryContext {
                    workspace,
                    scope: None,
                };
                Ok(MemoryReply::Scopes(
                    self.resolve_memory_scopes(home, context).await?,
                ))
            }
            MemoryRequest::List {
                context,
                include_archived,
            } => {
                let scopes = self.resolve_memory_scopes(home, context).await?;
                Ok(MemoryReply::Notes(
                    self.store.list_memory(&scopes, include_archived).await?,
                ))
            }
            MemoryRequest::Search {
                context,
                query,
                include_archived,
            } => {
                let scopes = self.resolve_memory_scopes(home, context).await?;
                Ok(MemoryReply::Notes(
                    self.store
                        .search_memory(&scopes, &query, include_archived)
                        .await?,
                ))
            }
            MemoryRequest::Get { context, id } => {
                let scopes = self.resolve_memory_scopes(home, context).await?;
                let hit = self.ensure_writer().is_ok().then_some(now_ms);
                self.store.get_memory(&scopes, &id, hit).await
            }
            MemoryRequest::Set { note } => {
                self.authorize_memory_scope(home, note.scope).await?;
                self.store.set_memory(note, author, now_ms).await
            }
            MemoryRequest::Remove { scope, id } => {
                self.authorize_memory_scope(home, scope).await?;
                self.store.remove_memory(scope, &id).await?;
                Ok(MemoryReply::Ack)
            }
            MemoryRequest::Archive {
                scope,
                id,
                archived,
            } => {
                self.authorize_memory_scope(home, scope).await?;
                self.store
                    .archive_memory(scope, &id, archived, author, now_ms)
                    .await
            }
        }
    }

    pub(super) async fn launch_memory(&mut self, workspace: WorkspaceId) -> Result<Option<String>> {
        let scopes = self.workspace_memory_scopes(workspace).await?;
        self.store.memory_context(&scopes).await
    }

    pub(super) async fn pin_memory_repo(
        &mut self,
        workspace: &WorkspaceRegistration,
    ) -> Result<()> {
        let previous = self.store.memory_repo_binding(workspace).await?;
        if previous.flatten().is_some() {
            return Ok(());
        }
        let fingerprint = repo_fingerprint::fingerprint(&workspace.root).await;
        if pty::workspace_identity(&workspace.root).ok() != Some(workspace.identity) {
            return Err(GateError::StaleWorkspace.into());
        }
        if previous == Some(fingerprint) {
            return Ok(());
        }
        self.store.bind_memory_repo(workspace, fingerprint).await
    }

    async fn resolve_memory_scopes(
        &mut self,
        home: Option<WorkspaceId>,
        context: MemoryContext,
    ) -> Result<Vec<MemoryScope>> {
        if let Some(home) = home
            && context.workspace.is_some_and(|workspace| workspace != home)
        {
            return Err(GateError::Unauthorized.into());
        }
        if let Some(scope) = context.scope {
            self.authorize_memory_scope(home, scope).await?;
            return Ok(vec![scope]);
        }
        match home.or(context.workspace) {
            Some(workspace) => self.workspace_memory_scopes(workspace).await,
            None => Ok(vec![MemoryScope::Global]),
        }
    }

    async fn authorize_memory_scope(
        &mut self,
        home: Option<WorkspaceId>,
        scope: MemoryScope,
    ) -> Result<()> {
        let Some(home) = home else {
            // Humans can manage an exact scope even away from its original checkout.
            return Ok(());
        };
        let allowed = match scope {
            MemoryScope::Global => true,
            MemoryScope::Workspace(workspace) => workspace == home,
            MemoryScope::Repo(_) => self.workspace_memory_scopes(home).await?.contains(&scope),
        };
        if !allowed {
            return Err(GateError::Unauthorized.into());
        }
        Ok(())
    }

    async fn workspace_memory_scopes(
        &mut self,
        workspace: WorkspaceId,
    ) -> Result<Vec<MemoryScope>> {
        let registered = self
            .kernel
            .workspace(workspace)
            .ok_or(GateError::UnknownWorkspace)?;
        if pty::workspace_identity(&registered.root).ok() != Some(registered.identity) {
            return Err(GateError::StaleWorkspace.into());
        }
        let mut scopes = vec![MemoryScope::Workspace(workspace)];
        if let Some(repo) = self.store.memory_repo_binding(registered).await?.flatten() {
            scopes.push(MemoryScope::Repo(repo));
        }
        scopes.push(MemoryScope::Global);
        Ok(scopes)
    }
}

#[cfg(test)]
mod tests {
    use crate::error::DaemonError;
    use std::{collections::BTreeSet, path::Path};

    use {
        octoii_core::memory::{MemoryDraft, RepoFingerprint},
        octoii_core::{
            AccessMode, Capability, DriverAdmission, DriverKind, ProcId, ProcKind, ProcState,
            SessionId, SpawnRequest,
        },
        octoii_protocol::syscall::{Syscall, SyscallReply},
    };

    use super::super::{ProcManager, test_hub::run_native_fixture, worktrees::git};
    use super::*;

    const OLD_MS: u64 = 1_000;
    const DAY_MS: u64 = 24 * 60 * 60 * 1_000;

    #[test]
    fn memory_respects_repo_binding_and_proc_authority_on_the_native_store() {
        run_native_fixture(exercise);
    }

    async fn exercise() {
        let root = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(&root.path().join("profile"))
            .await
            .unwrap();
        let first = root.path().join("first");
        let same = root.path().join("same");
        let other = root.path().join("other");
        for (path, origin) in [
            (&first, "https://git.example/team/one.git"),
            (&same, "git@git.example:team/one"),
            (&other, "https://git.example/team/two.git"),
        ] {
            std::fs::create_dir(path).unwrap();
            assert!(
                git(path, &["init", "--quiet"])
                    .status()
                    .await
                    .unwrap()
                    .success()
            );
            set_origin(path, origin).await;
        }
        let runtime = ProcManager::open(&profile, root.path().join("proc.sock"), None)
            .await
            .unwrap();
        let human = CallerPrincipal::human_root();
        let first_id = register(&runtime, &first).await;
        let same_id = register(&runtime, &same).await;
        let other_id = register(&runtime, &other).await;
        let repo = repo_fingerprint::fingerprint(&first.canonicalize().unwrap())
            .await
            .unwrap();
        let foreign = repo_fingerprint::fingerprint(&other.canonicalize().unwrap())
            .await
            .unwrap();
        let session = create_session(&runtime, first_id).await;
        let writer = test_proc(
            &runtime,
            session,
            AccessMode::Ask,
            [Capability::ReadMemory, Capability::WriteMemory],
        )
        .await;
        let reader = test_proc(
            &runtime,
            session,
            AccessMode::ReadOnly,
            [Capability::ReadMemory, Capability::WriteMemory],
        )
        .await;
        let unqualified = test_proc(&runtime, session, AccessMode::Ask, []).await;

        assert_eq!(
            request(&runtime, &reader, MemoryRequest::Scopes { workspace: None })
                .await
                .unwrap(),
            MemoryReply::Scopes(vec![
                MemoryScope::Workspace(first_id),
                MemoryScope::Repo(repo),
                MemoryScope::Global,
            ])
        );

        for (id, scope, pinned) in [
            ("global", MemoryScope::Global, false),
            ("shared", MemoryScope::Repo(repo), true),
            ("private", MemoryScope::Workspace(first_id), false),
            ("foreign", MemoryScope::Repo(foreign), true),
        ] {
            let note = draft(id, scope, pinned);
            assert!(matches!(
                request(&runtime, &human, MemoryRequest::Set { note })
                    .await
                    .unwrap(),
                MemoryReply::Note { .. }
            ));
        }
        let MemoryReply::Notes(seen) = request(&runtime, &reader, list(None)).await.unwrap() else {
            panic!("missing Memory list");
        };
        assert_eq!(
            seen.iter()
                .map(|row| row.id.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["global", "private", "shared"])
        );
        let MemoryReply::Notes(seen) = request(&runtime, &human, list(Some(same_id)))
            .await
            .unwrap()
        else {
            panic!("missing clone Memory list");
        };
        assert_eq!(
            seen.iter()
                .map(|row| row.id.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["global", "shared"])
        );

        for (principal, request_) in [
            (&unqualified, list(None)),
            (&reader, list(Some(other_id))),
            (&reader, exact_repo(foreign)),
            (
                &reader,
                MemoryRequest::Set {
                    note: draft("write-denied", MemoryScope::Global, false),
                },
            ),
            (
                &writer,
                MemoryRequest::Remove {
                    scope: MemoryScope::Workspace(other_id),
                    id: "foreign".into(),
                },
            ),
        ] {
            assert!(matches!(
                request(&runtime, principal, request_).await,
                Err(DaemonError::Gate(GateError::Unauthorized))
            ));
        }
        set_origin(&first, "https://git.example/team/two.git").await;
        assert_eq!(register(&runtime, &first).await, first_id);
        let git_config = first.join(".git/config");
        let before = std::fs::read(&git_config).unwrap();
        assert!(matches!(
            request(&runtime, &reader, exact_repo(foreign)).await,
            Err(DaemonError::Gate(GateError::Unauthorized))
        ));

        let MemoryReply::Note { note, .. } = request(
            &runtime,
            &writer,
            MemoryRequest::Set {
                note: draft("agent", MemoryScope::Repo(repo), false),
            },
        )
        .await
        .unwrap() else {
            panic!("write did not return the accepted note")
        };
        assert_eq!(
            note.updated_by,
            NoteAuthor::Proc(writer.proc_claims().unwrap().instance)
        );
        let MemoryReply::Notes(matches) = request(
            &runtime,
            &reader,
            MemoryRequest::Search {
                context: MemoryContext::default(),
                query: "body-needle".into(),
                include_archived: false,
            },
        )
        .await
        .unwrap() else {
            panic!("missing keyword search results")
        };
        assert_eq!(matches.len(), 4);
        let MemoryReply::Note { note, .. } = request(
            &runtime,
            &reader,
            MemoryRequest::Get {
                id: "shared".into(),
                context: MemoryContext::default(),
            },
        )
        .await
        .unwrap() else {
            panic!("missing the scoped note")
        };
        assert!(note.last_hit_at_ms >= note.updated_at_ms);

        let mut state = runtime.state.lock().await;
        let prelude = state.launch_memory(first_id).await.unwrap().unwrap();
        assert!(prelude.contains("body-needle shared"));
        assert!(prelude.contains("- [private]"));
        assert!(!prelude.contains("body-needle private"));
        assert!(!prelude.contains("foreign"));
        assert_eq!(before, std::fs::read(git_config).unwrap());

        // Probe the sweep with an old note. Its body remains available by exact id.
        state
            .store
            .set_memory(
                draft("old", MemoryScope::Global, false),
                NoteAuthor::Human,
                OLD_MS,
            )
            .await
            .unwrap();
        state.store.maintain_memory(OLD_MS + 91 * DAY_MS).await;
        let listed = state
            .store
            .list_memory(&[MemoryScope::Global], false)
            .await
            .unwrap();
        assert!(!listed.iter().any(|row| row.id == "old"));
        let archived = state
            .store
            .get_memory(&[MemoryScope::Global], "old", None)
            .await
            .unwrap();
        assert!(matches!(
            archived,
            MemoryReply::Note {
                archived_at_ms: Some(_),
                ..
            }
        ));
        let edited = state
            .store
            .set_memory(
                draft("old", MemoryScope::Global, false),
                NoteAuthor::Human,
                OLD_MS + 92 * DAY_MS,
            )
            .await
            .unwrap();
        assert!(matches!(
            edited,
            MemoryReply::Note {
                archived_at_ms: Some(_),
                ..
            }
        ));
    }

    fn draft(id: &str, scope: MemoryScope, pinned: bool) -> MemoryDraft {
        MemoryDraft {
            id: id.into(),
            scope,
            pinned,
            title: format!("Note for {id}"),
            body: format!("body-needle {id}"),
            tags: vec!["fixture".into()],
        }
    }

    fn exact_repo(repo: RepoFingerprint) -> MemoryRequest {
        MemoryRequest::List {
            context: MemoryContext {
                scope: Some(MemoryScope::Repo(repo)),
                workspace: None,
            },
            include_archived: false,
        }
    }

    fn list(workspace: Option<WorkspaceId>) -> MemoryRequest {
        MemoryRequest::List {
            context: MemoryContext {
                workspace,
                scope: None,
            },
            include_archived: false,
        }
    }

    async fn request(
        runtime: &ProcManager,
        principal: &CallerPrincipal,
        request: MemoryRequest,
    ) -> Result<MemoryReply> {
        match runtime.call(principal, Syscall::Memory { request }).await? {
            SyscallReply::Memory(reply) => Ok(reply),
            _ => panic!("unexpected Memory reply"),
        }
    }

    async fn set_origin(path: &Path, origin: &str) {
        assert!(
            git(path, &["config", "--local", "remote.origin.url", origin])
                .status()
                .await
                .unwrap()
                .success()
        );
    }

    async fn register(runtime: &ProcManager, root: &Path) -> WorkspaceId {
        let SyscallReply::Workspace(workspace) = runtime
            .call(
                &CallerPrincipal::human_root(),
                Syscall::WorkspaceRegister {
                    path: root.to_owned(),
                    id: None,
                },
            )
            .await
            .unwrap()
        else {
            panic!("Workspace registration failed")
        };
        workspace.id
    }

    async fn create_session(runtime: &ProcManager, workspace: WorkspaceId) -> SessionId {
        let SyscallReply::Session(session) = runtime
            .call(
                &CallerPrincipal::human_root(),
                Syscall::SessionCreate {
                    workspace,
                    title: "Memory test".into(),
                },
            )
            .await
            .unwrap()
        else {
            panic!("Session creation failed")
        };
        session.id
    }

    async fn test_proc(
        runtime: &ProcManager,
        session: SessionId,
        access_mode: AccessMode,
        caps: impl IntoIterator<Item = Capability>,
    ) -> CallerPrincipal {
        let now_ms = runtime.now();
        let mut state = runtime.state.lock().await;
        let admission = DriverAdmission {
            account_authorized: true,
            ..DriverAdmission::default()
        };
        let instance = state
            .kernel
            .begin_spawn(
                &CallerPrincipal::human_root(),
                session,
                SpawnRequest {
                    driver: DriverKind::Builtin,
                    kind: ProcKind::Agent,
                    access_mode,
                    granted_caps: caps.into_iter().collect(),
                    ..SpawnRequest::default()
                },
                admission,
                ProcId(rand::random()),
                now_ms,
            )
            .unwrap()
            .instance;
        state
            .kernel
            .complete_start(instance, admission, now_ms)
            .unwrap();
        state
            .kernel
            .transition(instance, ProcState::Idle, now_ms)
            .unwrap();
        CallerPrincipal::from_proc_claims(
            state.kernel.proc_claims(instance, now_ms + 60_000).unwrap(),
        )
    }
}
