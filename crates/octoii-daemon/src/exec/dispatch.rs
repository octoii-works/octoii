//! Canonical authenticated command routing to resident services.
use super::*;

impl ProcManager {
    pub(crate) async fn call(
        &self,
        principal: &CallerPrincipal,
        syscall: Syscall,
    ) -> Result<SyscallReply> {
        self.state
            .check_dispatch_policy(principal, &syscall)
            .await?;
        Box::pin(self.dispatch_syscall(principal, syscall)).await
    }

    async fn dispatch_syscall(
        &self,
        principal: &CallerPrincipal,
        syscall: Syscall,
    ) -> Result<SyscallReply> {
        match syscall {
            Syscall::SyncedHome(request) => self
                .synced_home(principal, request)
                .await
                .map(SyscallReply::SyncedHome),
            Syscall::RespondInteraction {
                request_id,
                response,
            } => {
                self.respond_interaction(principal, &request_id, response)
                    .await
            }
            Syscall::WorkspaceList => self.workspace_list(principal).map(SyscallReply::Workspaces),
            Syscall::Config(request) => self
                .config_request(principal, request)
                .await
                .map(Box::new)
                .map(SyscallReply::Config),
            Syscall::Tool(request) => self
                .tool_request(principal, request)
                .await
                .map(SyscallReply::Tool),
            Syscall::MailboxSend(request) => {
                let now = self.now();
                let mut state = self.state.clone();
                let target = state.resolve_mailbox_target(principal, &request.target, now)?;
                let receipt = state
                    .post_mailbox(principal, request, None, None, now)
                    .await?;
                if let Err(error) = state.admit_mailbox(target, now, Some(receipt.seq)).await {
                    tracing::debug!(%error, "accepted mailbox message is pending");
                }
                Ok(SyscallReply::MailboxSent(receipt))
            }
            Syscall::MailboxRead(request) => self
                .read_mailbox_proc(principal, request)
                .await
                .map(Box::new)
                .map(SyscallReply::MailboxRead),
            Syscall::OrchestrationSpawn { session, request } => self
                .spawn_orchestration(principal, session, *request)
                .await
                .map(SyscallReply::OrchestrationSpawned),
            Syscall::OrchestrationStop(request) => self
                .stop_orchestration(principal, request)
                .await
                .map(SyscallReply::OrchestrationStopped),
            Syscall::List { session } => self
                .kernel
                .list(principal, session, self.now())
                .map(SyscallReply::Processes)
                .map_err(DaemonError::from),
            Syscall::Preferences => {
                self.kernel
                    .authorize(principal, Operation::ListSessions, self.now())?;
                let preferences = self.store.preferences().await?;
                self.kernel
                    .authorize(principal, Operation::ListSessions, self.now())?;
                Ok(SyscallReply::Preferences(preferences))
            }
            Syscall::SetPreferences(preferences) => {
                if !principal.is_human() {
                    return Err(GateError::Unauthorized.into());
                }
                self.state.clone().ensure_writer()?;
                self.store.set_preferences(&preferences).await?;
                Ok(SyscallReply::Preferences(preferences))
            }
            Syscall::SessionList => self.session_list(principal).map(SyscallReply::Sessions),
            Syscall::SessionRead { session } => self.kernel.inspect(|core| {
                core.authorize(principal, Operation::ReadSession(session), self.now())?;
                Ok(SyscallReply::Session(
                    core.session(session)
                        .ok_or(GateError::UnknownSession)?
                        .clone(),
                ))
            }),
            Syscall::SessionSearch(request) => self
                .session_search(principal, request)
                .await
                .map(SyscallReply::SessionSearch),
            Syscall::Settings { request } => self.settings(principal, request).await,
            Syscall::HostStatus => {
                let (working, local) = {
                    let state = self.state.clone();
                    state
                        .kernel
                        .authorize(principal, Operation::ReadPeers, self.now())?;
                    (state.working_count(), state.kernel.host())
                };
                let peers = self
                    .host_profiles()
                    .await?
                    .into_iter()
                    .filter(|profile| profile.host_id != local)
                    .collect();
                Ok(SyscallReply::HostStatus(
                    octoii_protocol::syscall::HostStatus { working, peers },
                ))
            }
            Syscall::Peer { request } => self.peer(principal, request).await,
            Syscall::ReviewApproval { ticket } => {
                self.review_operator_approval(principal, &ticket).await
            }
            Syscall::DecideApproval {
                ticket,
                approved,
                review_digest,
            } => {
                self.decide_operator_approval(principal, &ticket, approved, review_digest)
                    .await
            }
            Syscall::SpawnRemote(spec) => self.spawn_remote_command(principal, spec).await,
            Syscall::ReadWorktreeDiff { target } => {
                self.read_remote_worktree_diff(principal, &target).await
            }
            Syscall::ExecuteProc { code } => {
                let gateway = self.tool_gateway(principal.clone()).await;
                let json = gateway.execute(&code).await?.to_string();
                Ok(SyscallReply::ToolValue { json })
            }
            Syscall::Wait {
                targets,
                mode,
                timeout_ms,
            } => {
                operations::wait(
                    &self.state,
                    principal,
                    &targets,
                    mode,
                    timeout_ms,
                    self.clock.clone(),
                )
                .await
            }
            Syscall::Stop { target, cascade } => {
                let instance = self
                    .state
                    .check_ref_tool(principal, &target, Operation::KillProc, "proc.stop")
                    .await?;
                self.stop_proc(principal, instance, cascade).await
            }
            Syscall::ReadArtifact {
                session,
                host,
                digest,
            } => self.read_artifact(principal, session, host, digest).await,
            Syscall::Read {
                target,
                since,
                history_lines,
            } => {
                let mut state = self.state.clone();
                let instance = state
                    .check_ref_tool(principal, &target, Operation::ReadProc, "proc.read")
                    .await?;
                let proc = state.kernel.proc(instance)?;
                if proc.driver == DriverKind::RemoteTerminal {
                    drop(state);
                    self.read_remote_terminal(principal, instance, since, history_lines)
                        .await
                } else if proc.host != state.kernel.host() {
                    drop(state);
                    self.read_remote_command(principal, instance, since).await
                } else {
                    state
                        .read(principal, instance, since, history_lines, self.now())
                        .await
                }
            }
            Syscall::Send {
                target,
                text,
                artifacts,
                fresh,
                wait,
            } => {
                let message_target =
                    self.state
                        .resolve_mailbox_target(principal, &target, self.now())?;
                let record = self.kernel.proc(message_target)?;
                if record.host == self.kernel.host() && record.driver.has_entries() {
                    return self
                        .send_to_mailbox(principal, message_target, &text, &artifacts, fresh, wait)
                        .await;
                }
                let state = self.state.clone();
                let mut paths: Vec<_> = artifacts.iter().map(String::as_str).collect();
                let instance = match &target {
                    ProcTarget::Ref(reference) => {
                        paths.push(&reference.handle);
                        let now = self.now();
                        match state
                            .resolve(principal, reference, Operation::ReadProc, now)
                            .ok()
                            .filter(|&instance| {
                                state
                                    .kernel
                                    .proc(instance)
                                    .is_ok_and(|record| record.host != state.kernel.host())
                            }) {
                            Some(remote) => remote,
                            None => {
                                state.resolve(principal, reference, Operation::SendProc, now)?
                            }
                        }
                    }
                    ProcTarget::Exact(target) => {
                        state.authorize_composer(
                            principal,
                            *target,
                            Operation::SendProc,
                            self.now(),
                        )?;
                        *target
                    }
                };
                state
                    .check_proc_policy(
                        principal,
                        instance,
                        Operation::SendProc(instance),
                        "proc.send",
                        &paths,
                    )
                    .await?;
                if matches!(target, ProcTarget::Ref(_))
                    && state.kernel.proc(instance)?.host != state.kernel.host()
                {
                    if fresh || !artifacts.is_empty() {
                        return Err(GateError::Unsupported(
                            "remote terminal input does not support fresh context or artifacts"
                                .into(),
                        )
                        .into());
                    }
                    return operations::send_remote(self, principal, instance, &text, wait).await;
                }
                operations::send(
                    &self.state,
                    principal,
                    instance,
                    &text,
                    &artifacts,
                    (fresh, wait),
                    self.clock.clone(),
                )
                .await
            }
            Syscall::Interrupt { target } => {
                let state = self.state.clone();
                let instance = state
                    .check_ref_tool(principal, &target, Operation::ControlProc, "proc.interrupt")
                    .await?;
                state.ensure_session_writer(state.kernel.proc(instance)?.session_id)?;
                let handle = state.handle(instance)?;
                handle
                    .interrupt(ControlPrincipal::authorized_by_host())
                    .await
                    .map_err(host_error)?;
                Ok(SyscallReply::Ack)
            }
            Syscall::SendAttachments {
                target,
                text,
                attachments,
            } => {
                self.send_attachments(principal, target, text, attachments)
                    .await
            }
            Syscall::InspectModel { target } => self
                .proc_model(principal, target, None)
                .await
                .map(|model| SyscallReply::Model(model.map(Box::new))),
            Syscall::SelectModel { target, selection } => self
                .proc_model(principal, target, Some(selection))
                .await
                .map(|model| SyscallReply::Model(model.map(Box::new))),
            Syscall::CancelTurn { target, dispatch } => {
                self.cancel_turn(principal, target, dispatch).await
            }
            Syscall::TerminalHistory {
                session,
                target,
                before_line,
                limit,
            } => self
                .terminal_history(principal, session, target, before_line, limit)
                .await
                .map(SyscallReply::TerminalHistory),
            Syscall::Detach {
                target,
                session,
                attachment_id,
                attachment_gen,
            } => {
                if !self
                    .detach_remote_terminal(
                        principal,
                        target,
                        session,
                        attachment_id,
                        attachment_gen,
                    )
                    .await?
                {
                    self.detach(principal, target, session, attachment_id, attachment_gen)
                        .await?;
                }
                Ok(SyscallReply::Ack)
            }
            Syscall::SetOwner {
                target,
                session,
                attachment_id,
                attachment_gen,
            } => {
                let handle = self.terminal_control(
                    principal,
                    target,
                    session,
                    attachment_id,
                    attachment_gen,
                )?;
                let epoch = handle
                    .set_owner(terminal::viewer_id(attachment_id), attachment_gen)
                    .await
                    .map_err(host_error)?;
                Ok(SyscallReply::OwnerEpoch(epoch))
            }
            Syscall::Keys {
                target,
                session,
                attachment_id,
                attachment_gen,
                owner_epoch,
                keys,
            } => {
                if let Some(terminal) = self
                    .remote_terminal_control(
                        principal,
                        target,
                        session,
                        attachment_id,
                        attachment_gen,
                        owner_epoch,
                    )
                    .await?
                {
                    return Ok(SyscallReply::Sent(terminal.keys(self, keys).await?));
                }
                let handle = self.terminal_control(
                    principal,
                    target,
                    session,
                    attachment_id,
                    attachment_gen,
                )?;
                let keys = keys.into_iter().map(term_key).collect::<Vec<_>>();
                let receipt = handle
                    .send_keys(
                        terminal::viewer_id(attachment_id),
                        attachment_gen,
                        owner_epoch,
                        &keys,
                    )
                    .await
                    .map_err(host_error)?;
                Ok(SyscallReply::Sent(terminal::send_receipt(receipt)))
            }
            Syscall::Resize {
                target,
                session,
                attachment_id,
                attachment_gen,
                owner_epoch,
                size,
            } => {
                if let Some(terminal) = self
                    .remote_terminal_control(
                        principal,
                        target,
                        session,
                        attachment_id,
                        attachment_gen,
                        owner_epoch,
                    )
                    .await?
                {
                    terminal.resize(self, size).await?;
                    return Ok(SyscallReply::Ack);
                }
                let handle = self.terminal_control(
                    principal,
                    target,
                    session,
                    attachment_id,
                    attachment_gen,
                )?;
                handle
                    .resize(
                        terminal::viewer_id(attachment_id),
                        attachment_gen,
                        owner_epoch,
                        pty::term_size(size),
                    )
                    .await
                    .map_err(host_error)?;
                Ok(SyscallReply::Ack)
            }
            Syscall::ProcPause { target } => self.proc_pause(principal, target),
            Syscall::ProcResume { target } => self.proc_resume(principal, target),
            Syscall::ProcClaimSize {
                target,
                session,
                attachment_id,
                attachment_gen,
                mode,
                size,
            } => {
                self.proc_claim_size(
                    principal,
                    target,
                    session,
                    attachment_id,
                    attachment_gen,
                    mode,
                    size,
                )
                .await
            }
            Syscall::ProcReleaseSize {
                target,
                session,
                attachment_id,
                attachment_gen,
            } => {
                self.proc_release_size(principal, target, session, attachment_id, attachment_gen)
                    .await
            }
            Syscall::SessionFsRead {
                session,
                path,
                start_line,
                max_lines,
            } => {
                self.session_fs_read(principal, session, path, start_line, max_lines)
                    .await
            }
            Syscall::NodeMetrics => self.node_metrics(principal),
            syscall => {
                let state = self.state.clone();
                let principal = principal.clone();
                let socket = self.socket.clone();
                let now = self.now();
                if matches!(
                    syscall,
                    Syscall::Spawn { .. }
                        | Syscall::SpawnWithPtySnapshots { .. }
                        | Syscall::SessionFork { .. }
                        | Syscall::SessionHandoff { .. }
                        | Syscall::Schedule { .. }
                ) {
                    // A disconnected request cannot leave a committed start or
                    // schedule reservation without an owner to reconcile it.
                    use crate::kernel_auth::config_policy::{approved_tool, with_approved_tool};
                    tokio::task::spawn_local(with_approved_tool(approved_tool(), async move {
                        ExecContext::clone(&state)
                            .call(&principal, syscall, &socket, now)
                            .await
                    }))
                    .await
                    .map_err(host_error)?
                } else {
                    Box::pin(ExecContext::clone(&state).call(&principal, syscall, &socket, now))
                        .await
                }
            }
        }
    }
}
