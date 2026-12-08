//! Canonical authenticated command routing to resident services.
use super::*;

impl ProcManager {
    pub(crate) async fn call(
        &self,
        principal: &CallerPrincipal,
        syscall: Syscall,
    ) -> Result<SyscallReply> {
        Box::pin(self.dispatch_syscall(principal, syscall)).await
    }

    async fn dispatch_syscall(
        &self,
        principal: &CallerPrincipal,
        syscall: Syscall,
    ) -> Result<SyscallReply> {
        match syscall {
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
            Syscall::SessionList => self.kernel.inspect(|core| {
                let now = self.now();
                core.authorize(principal, Operation::ListSessions, now)?;
                Ok(SyscallReply::Sessions(
                    core.sessions()
                        .filter(|row| {
                            core.authorize(principal, Operation::ReadSession(row.id), now)
                                .is_ok()
                        })
                        .cloned()
                        .collect(),
                ))
            }),
            Syscall::SessionRead { session } => self.kernel.inspect(|core| {
                core.authorize(principal, Operation::ReadSession(session), self.now())?;
                Ok(SyscallReply::Session(
                    core.session(session)
                        .ok_or(GateError::UnknownSession)?
                        .clone(),
                ))
            }),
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
            Syscall::Memory { request } => {
                let reply = ExecContext::clone(&self.state)
                    .memory(principal, request, self.now())
                    .await?;
                Ok(SyscallReply::Memory(reply))
            }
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
            Syscall::Stop { target, cascade } => self.stop_proc(principal, &target, cascade).await,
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
                let instance =
                    state.resolve(principal, &target, Operation::ReadProc, self.now())?;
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
                let remote = if let ProcTarget::Ref(reference) = &target {
                    let state = self.state.clone();
                    state
                        .resolve(principal, reference, Operation::ReadProc, self.now())
                        .ok()
                        .filter(|&instance| {
                            state
                                .kernel
                                .proc(instance)
                                .is_ok_and(|proc| proc.host != state.kernel.host())
                        })
                } else {
                    None
                };
                if let Some(instance) = remote {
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
                    target,
                    &text,
                    &artifacts,
                    (fresh, wait),
                    self.clock.clone(),
                )
                .await
            }
            Syscall::Interrupt { target } => {
                let (_, handle) = self
                    .target(principal, &target, Operation::ControlProc)
                    .await?;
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
                    tokio::task::spawn_local(async move {
                        ExecContext::clone(&state)
                            .call(&principal, syscall, &socket, now)
                            .await
                    })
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
