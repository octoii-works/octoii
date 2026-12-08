//! Apply only a validated, explicitly reviewed extension graph.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Write},
    os::fd::AsFd,
    os::unix::fs::MetadataExt,
    path::Component,
};

use nix::{
    fcntl::{OFlag, open, openat, renameat},
    sys::stat::Mode,
    unistd::{UnlinkatFlags, geteuid, unlinkat},
};
use octoii_protocol::config::CheckedConfig;
use octoii_sandbox::fs::read_regular_bounded_checked;
use serde::{Deserialize, Serialize};

use super::{check_graph, preview_overlay, write_declarations};
use crate::manager::*;

const EDIT_LIMIT: usize = 16 * 1024;

#[derive(Serialize, Deserialize)]
pub(crate) struct ScriptChange {
    relative: String,
    previous: Option<String>,
    contents: Option<String>,
    checked: [u8; 32],
}

impl ScriptChange {
    pub(crate) fn review_text(&self) -> String {
        let previous = self
            .previous
            .as_ref()
            .map(|source| blake3::hash(source.as_bytes()));
        let previous =
            previous.map_or_else(|| "absent".into(), |digest| digest.to_hex().to_string());
        let mut text = format!(
            "Extension edit {}\nCurrent source {}\nChecked graph {}",
            self.relative,
            previous,
            hex::encode(self.checked)
        );
        for (header, prefix, body) in [
            ("--- current", '-', self.previous.as_deref()),
            ("+++ proposed", '+', self.contents.as_deref()),
        ] {
            if let Some(body) = body {
                text.push('\n');
                text.push_str(header);
                for line in body.lines() {
                    text.push('\n');
                    text.push(prefix);
                    text.push_str(line);
                }
            }
        }
        text
    }
}

impl State {
    pub(in crate::manager) async fn request_script_edit(
        &self,
        principal: &CallerPrincipal,
        relative: String,
        contents: Option<String>,
        now: u64,
    ) -> Result<SyscallReply> {
        let actor = principal.proc_claims().ok_or(GateError::Unauthorized)?;
        self.kernel
            .authorize(principal, Operation::RequestScriptChange, now)?;
        self.ensure_session_writer(actor.session)?;
        if contents
            .as_ref()
            .is_some_and(|contents| contents.len() > EDIT_LIMIT || contents.contains('\0'))
        {
            return Err(GateError::InvalidRequest(
                "extension edit exceeds its size limit or contains NUL".into(),
            )
            .into());
        }
        let root = self.profile_root.join("scripts");
        let path = script_file(&root, &relative)?;
        let previous = path.read()?;
        if previous == contents {
            return Err(GateError::InvalidRequest(
                "extension edit does not change the file".into(),
            )
            .into());
        }
        let checked = preview_overlay(&root, Path::new(&relative), contents.as_deref())
            .map_err(host_error)?;
        self.script_schedule_plan(&checked, now).await?;
        let action = ScriptChange {
            relative,
            previous,
            contents,
            checked: checked.digest,
        };
        let generation = self.checkout_generation(actor.session)?;
        let ticket = self
            .store
            .request_operator_approval(
                self.kernel.host(),
                actor,
                generation,
                peer_management::PreparedChange::Script(action),
                now,
            )
            .await?;
        Err(GateError::ProcBlocked {
            ticket_id: Some(format!("{}/{}", ticket.session, hex::encode(ticket.id.0))),
        }
        .into())
    }

    pub(in crate::manager) async fn refresh_script_schedules(&mut self, now: u64) -> Result<()> {
        if now < self.script_retry_ms {
            return Ok(());
        }
        self.script_retry_ms = now.saturating_add(5_000);
        let Some(approved) = self.store.approved_scripts().await? else {
            return Ok(());
        };
        if self.applied_script_graph == Some(approved.config.digest) {
            return Ok(());
        }
        let plan = self
            .script_schedule_plan(&approved.config, approved.approved_at_ms)
            .await?;
        self.apply_script_schedule_plan(plan).await?;
        self.applied_script_graph = Some(approved.config.digest);
        Ok(())
    }
}

impl ProcManager {
    pub(in crate::manager) async fn check_script_config(
        &self,
        principal: &CallerPrincipal,
        generate: bool,
    ) -> Result<CheckedConfig> {
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        let root = self.state.lock().await.profile_root.join("scripts");
        tokio::task::spawn_blocking(move || {
            let checked = check_graph(&root).map_err(host_error)?;
            if generate && root.is_dir() {
                write_declarations(&root).map_err(host_error)?;
            }
            Ok(checked)
        })
        .await
        .map_err(host_error)?
    }

    pub(in crate::manager) async fn approve_script_config(
        &self,
        principal: &CallerPrincipal,
        digest: [u8; 32],
    ) -> Result<SyscallReply> {
        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        let mut state = self.state.lock().await;
        state.ensure_writer()?;
        let config = check_graph(&state.profile_root.join("scripts")).map_err(host_error)?;
        if config.digest != digest {
            return Err(
                GateError::InvalidRequest("script graph changed after review".into()).into(),
            );
        }
        let now = self.now();
        let plan = state.script_schedule_plan(&config, now).await?;
        state.store.approve_config(config, now).await?;
        state.apply_script_schedule_plan(plan).await?;
        state.applied_script_graph = Some(digest);
        Ok(SyscallReply::Ack)
    }

    pub(in crate::manager) async fn apply_script_change(
        &self,
        change: ScriptChange,
    ) -> Result<SyscallReply> {
        let mut state = self.state.lock().await;
        let now = self.now();
        state.ensure_writer()?;
        let root = state.profile_root.join("scripts");
        let path = script_file(&root, &change.relative)?;
        if path.read()? != change.previous {
            return Err(GateError::InvalidRequest("script changed after review".into()).into());
        }
        let checked = preview_overlay(
            &root,
            Path::new(&change.relative),
            change.contents.as_deref(),
        )
        .map_err(host_error)?;
        if checked.digest != change.checked {
            return Err(
                GateError::InvalidRequest("script dependency changed after review".into()).into(),
            );
        }
        let plan = state.script_schedule_plan(&checked, now).await?;
        if path.read()? != change.previous {
            return Err(GateError::InvalidRequest("script changed after review".into()).into());
        }
        path.replace(change.contents.as_deref())
            .map_err(host_error)?;
        // Verify the bytes actually on disk before authorizing that snapshot.
        if check_graph(&root).map_err(host_error)?.digest != checked.digest {
            return Err(GateError::InvalidRequest(
                "script graph changed during the approved edit".into(),
            )
            .into());
        }
        state.store.approve_config(checked, now).await?;
        state.apply_script_schedule_plan(plan).await?;
        state.applied_script_graph = Some(change.checked);
        Ok(SyscallReply::Ack)
    }
}

fn script_file<'a>(root: &Path, relative: &'a str) -> Result<ScriptFile<'a>> {
    let relative_path = Path::new(relative);
    if relative.len() > 240
        || !relative.ends_with(".ts")
        || relative.ends_with(".d.ts")
        || !relative
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
    {
        return Err(
            GateError::InvalidRequest("expected a relative extension .ts path".into()).into(),
        );
    }
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mut directory = File::from(open(root, flags, Mode::empty()).map_err(host_error)?);
    check_script_directory(&directory)?;
    let mut components = relative_path.components().peekable();
    while let Some(Component::Normal(name)) = components.next() {
        if components.peek().is_none() {
            return Ok(ScriptFile { directory, name });
        }
        directory = File::from(openat(&directory, name, flags, Mode::empty()).map_err(host_error)?);
        check_script_directory(&directory)?;
    }
    Err(GateError::Unauthorized.into())
}

fn check_script_directory(directory: &File) -> Result<()> {
    let metadata = directory.metadata().map_err(host_error)?;
    if !metadata.is_dir() || metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
        return Err(GateError::Unauthorized.into());
    }
    Ok(())
}

struct ScriptFile<'a> {
    directory: File,
    name: &'a OsStr,
}

impl ScriptFile<'_> {
    fn read(&self) -> Result<Option<String>> {
        let bytes = read_regular_bounded_checked(
            self.directory.as_fd(),
            Path::new(self.name),
            EDIT_LIMIT,
            |metadata| {
                if metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            },
        );
        match bytes {
            Ok(bytes) => Ok(Some(String::from_utf8(bytes).map_err(host_error)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                Err(GateError::Unauthorized.into())
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidData => Err(
                GateError::InvalidRequest("script exceeds the approved editing bound".into())
                    .into(),
            ),
            Err(error) => Err(host_error(error)),
        }
    }

    fn replace(&self, contents: Option<&str>) -> io::Result<()> {
        let Some(contents) = contents else {
            unlinkat(&self.directory, self.name, UnlinkatFlags::NoRemoveDir)?;
            return self.directory.sync_all();
        };
        let temporary = format!(".edit-{}", hex::encode(rand::random::<[u8; 16]>()));
        let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC;
        let mut file = File::from(openat(
            &self.directory,
            temporary.as_str(),
            flags,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )?);
        let result = (|| {
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            renameat(
                &self.directory,
                temporary.as_str(),
                &self.directory,
                self.name,
            )?;
            self.directory.sync_all()
        })();
        if result.is_err() {
            let _ = unlinkat(
                &self.directory,
                temporary.as_str(),
                UnlinkatFlags::NoRemoveDir,
            );
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use crate::error::DaemonError;
    use std::fs;

    use octoii_core::{AccessMode, Capability};

    use super::*;

    #[test]
    fn config_check_requires_the_operator_and_explicit_declaration_generation() {
        crate::manager::test_hub::run_native_fixture(|| async {
            let directory = tempfile::tempdir().unwrap();
            let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
            let runtime = ProcManager::open(&profile, directory.path().join("fixture.sock"), None)
                .await
                .unwrap();
            let root = directory.path().join("scripts");
            fs::write(root.join("init.ts"),
                "await octoii.config.shortcut({chord:'mod+alt+n', action:'chrome.show_navigation'});",
            ).unwrap();
            let declarations = root.join("octoii.d.ts");
            let request = |write_declarations| Syscall::CheckConfig { write_declarations };
            for write_declarations in [false, true] {
                assert!(matches!(
                    runtime
                        .call(
                            &CallerPrincipal::host_schedule(),
                            request(write_declarations)
                        )
                        .await,
                    Err(DaemonError::Gate(GateError::Unauthorized)),
                ));
            }
            assert!(!declarations.exists());
            let human = CallerPrincipal::human_root();
            let checked = runtime.call(&human, request(false)).await.unwrap();
            assert!(!declarations.exists());
            let generated = runtime.call(&human, request(true)).await.unwrap();
            assert_eq!(checked, generated);
            assert!(
                runtime
                    .state
                    .lock()
                    .await
                    .store
                    .approved_config()
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                fs::read_to_string(declarations).unwrap(),
                octoii_protocol::config::declarations(),
            );
        });
    }

    #[test]
    fn editor_paths_reject_escape_symlink_and_declaration() {
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(root.path(), root.path().join("linked")).unwrap();
        assert!(script_file(root.path(), "/init.ts").is_err());
        assert!(script_file(root.path(), "a/../init.ts").is_err());
        assert!(script_file(root.path(), "linked/init.ts").is_err());
        assert!(script_file(root.path(), "octoii.d.ts").is_err());
        let original = root.path().join("parts");
        let moved = root.path().join("moved");
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(&original).unwrap();
        let anchored = script_file(root.path(), "parts/init.ts").unwrap();
        fs::rename(&original, &moved).unwrap();
        std::os::unix::fs::symlink(outside.path(), &original).unwrap();
        anchored.replace(Some("export {};")).unwrap();
        assert_eq!(
            fs::read_to_string(moved.join("init.ts")).unwrap(),
            "export {};"
        );
        assert!(!outside.path().join("init.ts").exists());
    }

    #[tokio::test]
    async fn script_edits_require_exact_human_review_and_keep_the_approved_graph_on_drift() {
        Box::pin(async {
            let directory = tempfile::tempdir().unwrap();
            let checkout = tempfile::tempdir().unwrap();
            let profile = crate::LocalProfile::init(directory.path()).await.unwrap();
            let runtime = ProcManager::open(&profile, directory.path().join("sock"), None)
                .await.unwrap();
            let host = octoii_runtime::profile::load_credential(
                directory.path(), octoii_runtime::profile::CredentialKey::Host,
            ).unwrap();
            let human = runtime.principal(RpcCredential::Host(host)).await.unwrap();
            let SyscallReply::Workspace(workspace) = runtime.call(&human, Syscall::WorkspaceRegister {
                path: checkout.path().into(), id: None,
            }).await.unwrap() else { panic!("missing Workspace") };
            let SyscallReply::Session(session) = runtime.call(&human, Syscall::SessionCreate {
                workspace: workspace.id, title: "Review extension".into(),
            }).await.unwrap() else { panic!("missing Session") };
            let root = directory.path().join("scripts");
            let source_path = root.join("init.ts");
            let mut previous = "export const revision = 1;\n";
            fs::write(&source_path, previous).unwrap();
            let digest = check_graph(&root).unwrap().digest;
            runtime.call(&human, Syscall::ApproveConfig { digest }).await.unwrap();
            fs::write(&source_path, concat!(
                "await octoii.config.schedule({id: 'invalid', session: '00000000000000000000000000000000', ",
                "title: 'Reminder', trigger: {Once: {at_ms: 1000}}, target: {Notify: {title: 'Time', body: ''}}});"
            )).unwrap();
            let invalid = check_graph(&root).unwrap().digest;
            assert!(runtime.call(&human, Syscall::ApproveConfig { digest: invalid }).await.is_err());
            assert_eq!(runtime.state.lock().await.store.approved_config().await.unwrap().unwrap().digest, digest);
            fs::write(&source_path, previous).unwrap();

            for (access_mode, contents) in [
                (AccessMode::Auto, "export const revision = 2;\n"),
                (AccessMode::Full, "export const revision = 3;\n"),
            ] {
                let agent = {
                    let mut state = runtime.state.lock().await;
                    let old = state.kernel.snapshot();
                    let mut next = state.kernel.clone();
                    let now = runtime.now();
                    let admission = DriverAdmission::native_pty();
                    let actor = next.begin_execution(
                        &human,
                        ExecutorEntrance::Spawn(session.id),
                        SpawnRequest {
                            driver: DriverKind::Builtin,
                            kind: ProcKind::Agent,
                            access_mode,
                            granted_caps: [Capability::RequestScriptChange].into_iter().collect(),
                            ..Default::default()
                        },
                        admission,
                        ProcId(rand::random()),
                        now,
                    ).unwrap().instance;
                    next.complete_start(actor, admission, now).unwrap();
                    next.transition(actor, ProcState::Idle, now).unwrap();
                    state.publish(&old, next).await.unwrap();
                    let token = ProcToken::from_bytes(rand::random());
                    let claims = state.kernel.proc_claims(actor, now + 60_000).unwrap();
                    state.bearers.insert(crate::manager::digest(&token), claims);
                    drop(state);
                    runtime.principal(RpcCredential::Proc(token)).await.unwrap()
                };
                let Err(DaemonError::Gate(GateError::ProcBlocked { ticket_id: Some(ticket) })) = runtime.call(
                    &agent, Syscall::ScriptEdit { path: "init.ts".into(), contents: Some(contents.into()) },
                ).await else { panic!("extension edit escaped review") };
                assert_eq!(fs::read_to_string(&source_path).unwrap(), previous);
                let SyscallReply::ScriptApprovalReview(review) = runtime.call(&human, Syscall::ReviewApproval {
                    ticket: ticket.clone(),
                }).await.unwrap() else { panic!("missing script review") };
                assert!(review.text.contains(&format!("-{}", previous.trim_end())));
                assert!(review.text.contains(&format!("+{}", contents.trim_end())));
                let decide = |review_digest| Syscall::DecideApproval { ticket: ticket.clone(), approved: true, review_digest };
                let digest = review.ticket.review_digest();
                assert!(matches!(runtime.call(&agent, decide(digest)).await, Err(DaemonError::Gate(GateError::Unauthorized))));
                let mut tampered = digest;
                tampered[0] ^= 1;
                assert!(matches!(runtime.call(&human, decide(tampered)).await, Err(DaemonError::Gate(GateError::Unauthorized))));
                if access_mode == AccessMode::Auto {
                    assert_eq!(runtime.call(&human, decide(digest)).await.unwrap(), SyscallReply::Ack);
                    previous = contents;
                } else {
                    let expected = check_graph(&root).unwrap().digest;
                    fs::write(root.join("unrelated.ts"), "export const drift = true;\n").unwrap();
                    assert!(matches!(runtime.call(&human, decide(digest)).await, Err(DaemonError::Gate(GateError::InvalidRequest(_)))));
                    assert_eq!(runtime.state.lock().await.store.approved_config().await.unwrap().unwrap().digest, expected);
                }
                assert_eq!(fs::read_to_string(&source_path).unwrap(), previous);
                assert!(matches!(runtime.call(&human, decide(digest)).await, Err(DaemonError::Gate(GateError::AlreadyExists))));
            }
        }).await;
    }
}
