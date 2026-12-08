//! Authenticate Memory access before resolving scope on the host.

use octoii_core::memory::{MemoryContext, MemoryReply, MemoryRequest, MemoryScope, NoteAuthor};

use crate::worktree::repo_fingerprint;

use super::{
    CallerPrincipal, ExecContext, GateError, Operation, Result, WorkspaceId, WorkspaceRegistration,
    artifacts::verify_workspace_identity,
};

impl ExecContext {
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
        let archive = matches!(&request, MemoryRequest::Archive { .. });
        let home = self.memory_home(principal, operation, archive)?;
        let author = principal.proc_claims().map_or(NoteAuthor::Human, |claims| {
            NoteAuthor::Proc(claims.instance)
        });
        let context = match &request {
            MemoryRequest::Scopes { workspace } => Some(MemoryContext {
                workspace: *workspace,
                scope: None,
            }),
            MemoryRequest::List { context, .. }
            | MemoryRequest::Search { context, .. }
            | MemoryRequest::Get { context, .. } => Some(*context),
            _ => None,
        };
        let exact_scope = match &request {
            MemoryRequest::Set { note } => Some(note.scope),
            MemoryRequest::Remove { scope, .. } | MemoryRequest::Archive { scope, .. } => {
                Some(*scope)
            }
            _ => context.as_ref().and_then(|context| context.scope),
        };
        let resolve_checkout = match (context.as_ref(), exact_scope) {
            (Some(context), None) => home.or(context.workspace),
            (_, Some(MemoryScope::Repo(_))) => home,
            _ => None,
        };
        let scope_workspace = resolve_checkout.or(match exact_scope {
            Some(MemoryScope::Workspace(workspace)) => Some(workspace),
            _ => None,
        });
        let checkout = scope_workspace.and_then(|workspace| self.kernel.workspace(workspace));
        let scopes = match context {
            Some(context) => self.resolve_memory_scopes(home, context).await?,
            None => {
                self.authorize_memory_scope(
                    home,
                    exact_scope.expect("Memory writes have an exact scope"),
                )
                .await?;
                Vec::new()
            }
        };

        if self.memory_home(principal, operation, archive)? != home {
            return Err(GateError::Unauthorized.into());
        }
        self.check_memory_checkout(scope_workspace, checkout.as_ref())?;
        let store = self.store.clone();
        let reply = match request {
            MemoryRequest::Scopes { .. } => return Ok(MemoryReply::Scopes(scopes)),
            MemoryRequest::List {
                include_archived, ..
            } => MemoryReply::Notes(store.list_memory(&scopes, include_archived).await?),
            MemoryRequest::Search {
                query,
                include_archived,
                ..
            } => MemoryReply::Notes(
                store
                    .search_memory(&scopes, &query, include_archived)
                    .await?,
            ),
            MemoryRequest::Get { id, .. } => {
                let hit = self.ensure_writer().is_ok().then_some(now_ms);
                store.get_memory(&scopes, &id, hit).await?
            }
            MemoryRequest::Set { note } => store.set_memory(note, author, now_ms).await?,
            MemoryRequest::Remove { scope, id } => {
                store.remove_memory(scope, &id).await?;
                MemoryReply::Ack
            }
            MemoryRequest::Archive {
                scope,
                id,
                archived,
            } => {
                store
                    .archive_memory(scope, &id, archived, author, now_ms)
                    .await?
            }
        };
        if resolve_checkout.is_some()
            && let Some(checkout) = &checkout
        {
            verify_workspace_identity(checkout).await?;
        }
        if self.memory_home(principal, operation, archive)? != home {
            return Err(GateError::Unauthorized.into());
        }
        self.check_memory_checkout(scope_workspace, checkout.as_ref())?;
        Ok(reply)
    }

    pub(super) async fn launch_memory(&mut self, workspace: WorkspaceId) -> Result<Option<String>> {
        let checkout = self
            .kernel
            .workspace(workspace)
            .ok_or(GateError::UnknownWorkspace)?;
        let scopes = self.workspace_memory_scopes(workspace).await?;
        let store = self.store.clone();
        let context = store.memory_context(&scopes).await?;
        verify_workspace_identity(&checkout).await?;
        self.check_memory_checkout(Some(workspace), Some(&checkout))?;
        Ok(context)
    }

    pub(super) async fn pin_memory_repo(
        &mut self,
        workspace: &WorkspaceRegistration,
    ) -> Result<()> {
        let registered = self.kernel.workspace(workspace.id);
        let store = self.store.clone();
        let previous = store.memory_repo_binding(workspace).await?;
        if previous.flatten().is_some() {
            verify_workspace_identity(workspace).await?;
            self.check_memory_checkout(Some(workspace.id), registered.as_ref())?;
            return Ok(());
        }
        let fingerprint = repo_fingerprint::fingerprint(&workspace.root).await;
        let current = store.memory_repo_binding(workspace).await?;
        verify_workspace_identity(workspace).await?;
        self.check_memory_checkout(Some(workspace.id), registered.as_ref())?;
        if current.flatten().is_some() || current == Some(fingerprint) {
            return Ok(());
        }
        store.bind_memory_repo(workspace, fingerprint).await?;
        verify_workspace_identity(workspace).await?;
        self.check_memory_checkout(Some(workspace.id), registered.as_ref())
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
        let store = self.store.clone();
        verify_workspace_identity(&registered).await?;
        let repo = store.memory_repo_binding(&registered).await?.flatten();
        verify_workspace_identity(&registered).await?;
        self.check_memory_checkout(Some(workspace), Some(&registered))?;
        let mut scopes = vec![MemoryScope::Workspace(workspace)];
        scopes.extend(repo.map(MemoryScope::Repo));
        scopes.push(MemoryScope::Global);
        Ok(scopes)
    }
}

impl ExecContext {
    fn memory_home(
        &self,
        principal: &CallerPrincipal,
        operation: Operation,
        archive: bool,
    ) -> Result<Option<WorkspaceId>> {
        let now = self.clock.now_ms();
        self.kernel.authorize(principal, operation, now)?;
        if operation == Operation::WriteMemory {
            self.ensure_writer()?;
        }
        if archive {
            self.kernel
                .authorize(principal, Operation::ReadMemory, now)?;
        }
        Ok(principal
            .proc_claims()
            .map(|claims| {
                self.kernel
                    .session(claims.session)
                    .map(|session| session.workspace)
                    .ok_or(GateError::Unauthorized)
            })
            .transpose()?)
    }

    fn check_memory_checkout(
        &self,
        workspace: Option<WorkspaceId>,
        expected: Option<&WorkspaceRegistration>,
    ) -> Result<()> {
        if workspace.and_then(|id| self.kernel.workspace(id)).as_ref() != expected {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(())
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

    use super::super::{ProcManager, test_hub::run_native_fixture};
    use super::*;
    use crate::worktree::git;

    const OLD_MS: u64 = 1_000;
    const DAY_MS: u64 = 24 * 60 * 60 * 1_000;

    #[test]
    fn memory_read_releases_state_while_the_store_owner_is_busy() {
        super::super::test_hub::run_native_fixture(|| async {
            let directory = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(directory.path()).await.unwrap();
            let runtime = ProcManager::open(&profile, directory.path().join("proc.sock"), None)
                .await
                .unwrap();
            let store = runtime.store.clone();
            let (entered, ready) = tokio::sync::oneshot::channel();
            let (release, blocked) = tokio::sync::oneshot::channel();
            let owner = tokio::task::spawn_local(async move {
                store
                    .call(|_| {
                        Box::pin(async move {
                            entered.send(()).unwrap();
                            blocked.await.unwrap();
                            Ok(())
                        })
                    })
                    .await
                    .unwrap();
            });
            ready.await.unwrap();
            let principal = CallerPrincipal::human_root();
            let mut read = Box::pin(runtime.call(
                &principal,
                Syscall::Memory {
                    request: MemoryRequest::List {
                        context: MemoryContext {
                            workspace: None,
                            scope: Some(MemoryScope::Global),
                        },
                        include_archived: false,
                    },
                },
            ));
            tokio::select! {
                biased;
                result = &mut read => panic!("Memory completed before its Store operation: {result:?}"),
                _ = tokio::task::yield_now() => {}
            }
            assert!(matches!(
                runtime
                    .call(
                        &CallerPrincipal::human_root(),
                        Syscall::List { session: None }
                    )
                    .await
                    .unwrap(),
                SyscallReply::Processes(_),
            ));
            release.send(()).unwrap();
            assert!(matches!(
                read.await.unwrap(),
                SyscallReply::Memory(MemoryReply::Notes(_))
            ));
            owner.await.unwrap();
        });
    }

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

        let mut state = ExecContext::clone(&runtime.state);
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
        state
            .store
            .maintain_memory(OLD_MS + 91 * DAY_MS)
            .await
            .unwrap();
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
        let state = runtime.state.clone();
        let admission = DriverAdmission {
            account_authorized: true,
            ..DriverAdmission::default()
        };
        let instance = state
            .kernel
            .mutate(|tx| {
                let instance = tx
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
                tx.complete_start(instance, admission, now_ms).unwrap();
                tx.transition(instance, ProcState::Idle, now_ms).unwrap();
                Ok(instance)
            })
            .unwrap();
        CallerPrincipal::from_proc_claims(
            state.kernel.proc_claims(instance, now_ms + 60_000).unwrap(),
        )
    }
}
