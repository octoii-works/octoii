//! One-shot operator answers bound to a live Proc instance. No answer is an entry.

use octoii_core::{
    BlockReason, CallerPrincipal, GateError, InteractionKind, Operation, ProcInstance, ProcState,
};
use octoii_protocol::{interaction::InteractionReply, syscall::SyscallReply};
use tokio::sync::oneshot;

use super::{ProcManager, Result, slots};

pub(super) type Interactions = slots::Map<String, Pending>;

pub(super) struct Pending {
    target: ProcInstance,
    kind: InteractionKind,
    answer: oneshot::Sender<InteractionReply>,
}

#[cfg(any(feature = "harnesses", test))]
pub(super) struct Prompt {
    prompts: Interactions,
    id: String,
    answer: oneshot::Receiver<InteractionReply>,
}

#[cfg(any(feature = "harnesses", test))]
impl Prompt {
    fn open(prompts: &Interactions, target: ProcInstance, kind: InteractionKind) -> Result<Self> {
        let id = octoii_core::DispatchId(rand::random()).to_string();
        let (sender, answer) = oneshot::channel();
        prompts.update(|rows| {
            use std::collections::btree_map::Entry;
            match rows.entry(id.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(Pending {
                        target,
                        kind,
                        answer: sender,
                    });
                    Ok(())
                }
                Entry::Occupied(_) => Err(GateError::AlreadyExists),
            }
        })?;
        Ok(Self {
            prompts: prompts.clone(),
            id,
            answer,
        })
    }

    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) async fn answer(&mut self) -> Result<InteractionReply> {
        (&mut self.answer)
            .await
            .map_err(|_| GateError::Expired.into())
    }
}

#[cfg(any(feature = "harnesses", test))]
impl Drop for Prompt {
    fn drop(&mut self) {
        self.prompts.remove(&self.id);
    }
}

fn accepts(kind: InteractionKind, reply: &InteractionReply) -> bool {
    let valid = |text: &str| !text.is_empty() && text.len() <= 16 * 1024;
    match (kind, reply) {
        (
            InteractionKind::Question,
            InteractionReply::Text(text) | InteractionReply::Option(text),
        ) => valid(text),
        (InteractionKind::SecretRequest, InteractionReply::Secret(secret)) => valid(&secret.0),
        _ => false,
    }
}

impl ProcManager {
    pub(super) async fn respond_interaction(
        &self,
        caller: &CallerPrincipal,
        request_id: &str,
        response: InteractionReply,
    ) -> Result<SyscallReply> {
        if !caller.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        let target = self
            .state
            .interactions
            .update(|rows| rows.get(request_id).map(|pending| pending.target))
            .ok_or(GateError::Expired)?;
        self.state
            .check_proc_policy(
                caller,
                target,
                Operation::SendProc(target),
                "proc.send",
                &[],
            )
            .await?;
        let record = self.kernel.proc(target)?;
        self.state.ensure_session_writer(record.session_id)?;
        if self.kernel.is_stopping(target) {
            return Err(GateError::Stopping.into());
        }
        let expected = match &record.state {
            ProcState::Blocked {
                reason: BlockReason::Question { request_id: id },
                ..
            } if id == request_id => InteractionKind::Question,
            ProcState::Blocked {
                reason: BlockReason::Secret { request_id: id },
                ..
            } if id == request_id => InteractionKind::SecretRequest,
            _ => return Err(GateError::Expired.into()),
        };
        if !accepts(expected, &response) {
            return Err(GateError::InvalidRequest(
                "interaction response does not match the pending request".into(),
            )
            .into());
        }
        let pending = self
            .state
            .interactions
            .remove(&request_id.to_owned())
            .filter(|pending| pending.target == target && pending.kind == expected)
            .ok_or(GateError::Expired)?;
        pending
            .answer
            .send(response)
            .map_err(|_| GateError::Expired)?;
        Ok(SyscallReply::Ack)
    }
}

#[cfg(any(feature = "harnesses", test))]
pub(super) struct TurnInteractions {
    state: std::rc::Weak<super::ExecFields>,
    target: ProcInstance,
}

#[cfg(any(feature = "harnesses", test))]
impl TurnInteractions {
    pub(super) fn new(state: &super::ExecContext, target: ProcInstance) -> Self {
        Self {
            state: std::rc::Rc::downgrade(&state.0),
            target,
        }
    }

    pub(super) async fn request(&self, kind: InteractionKind, summary: &str) -> Result<Prompt> {
        if kind == InteractionKind::Approval {
            return Err(GateError::Unauthorized.into());
        }
        let mut state = super::ExecContext(self.state.upgrade().ok_or(GateError::Expired)?);
        if state.kernel.proc(self.target)?.state != ProcState::Running
            || state.kernel.is_stopping(self.target)
        {
            return Err(GateError::Expired.into());
        }
        let prompt = Prompt::open(&state.interactions, self.target, kind)?;
        let request_id = prompt.id().to_owned();
        let reason = if kind == InteractionKind::SecretRequest {
            BlockReason::Secret { request_id }
        } else {
            BlockReason::Question { request_id }
        };
        let now = state.clock.now_ms();
        state
            .transition(
                self.target,
                ProcState::Blocked {
                    reason,
                    summary: summary.into(),
                },
                now,
            )
            .await?;
        Ok(prompt)
    }

    pub(super) async fn resume(&self, request_id: &str) -> Result<()> {
        let mut state = super::ExecContext(self.state.upgrade().ok_or(GateError::Expired)?);
        if state.kernel.is_stopping(self.target) {
            return Err(GateError::Stopping.into());
        }
        if state.kernel.proc(self.target)?.state.blocked_ticket() != Some(request_id) {
            return Err(GateError::Expired.into());
        }
        let now = state.clock.now_ms();
        state.transition(self.target, ProcState::Running, now).await
    }
}

#[cfg(test)]
mod tests {
    use octoii_client::client::{OctoiiClient, RpcClientError};
    use octoii_core::ProcToken;
    use octoii_protocol::{
        interaction::InteractionSecret,
        rpc::{RpcCredential, RpcError},
    };

    use super::*;
    use crate::test_support::{
        hub::run_native_fixture,
        runtime_regressions::{admit_builtin, fixture_server, new_session, runtime},
    };

    #[test]
    fn interaction_replies_are_human_only_typed_one_shot_and_transient() {
        run_native_fixture(|| async {
            let (_profile, _workspace, manager, workspace, host) = runtime().await;
            let session = new_session(&manager, workspace, "Operator responses").await;
            let target = admit_builtin(&manager, session).await;
            let token = ProcToken::from_bytes([23; 32]);
            let claims = manager
                .kernel
                .proc_claims(target, manager.now() + 60_000)
                .unwrap();
            manager
                .state
                .bearers
                .insert(super::super::digest(&token), claims);
            let managed = OctoiiClient::new(manager.socket.clone(), RpcCredential::Proc(token));
            let (operator, server) = fixture_server(&manager, host).await;
            let interactions = TurnInteractions::new(&manager.state, target);

            for response in [
                InteractionReply::Text("typed reply".into()),
                InteractionReply::Option("selected label".into()),
                InteractionReply::Secret(InteractionSecret("transient value".into())),
            ] {
                let kind = match &response {
                    InteractionReply::Secret(_) => InteractionKind::SecretRequest,
                    _ => InteractionKind::Question,
                };
                let mut prompt = interactions.request(kind, "Operator input").await.unwrap();
                let id = prompt.id().to_owned();
                assert!(
                    matches!(managed.respond_interaction(id.clone(), response.clone()).await,
                    Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Gate(GateError::Unauthorized)))
                );
                let wrong_kind = match &response {
                    InteractionReply::Secret(_) => InteractionReply::Text("incorrect kind".into()),
                    _ => InteractionReply::Secret(InteractionSecret("incorrect kind".into())),
                };
                assert!(
                    matches!(operator.respond_interaction(id.clone(), wrong_kind).await,
                    Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Gate(GateError::InvalidRequest(_))))
                );
                operator
                    .respond_interaction(id.clone(), response.clone())
                    .await
                    .unwrap();
                assert_eq!(prompt.answer().await.unwrap(), response);
                assert!(
                    matches!(operator.respond_interaction(id.clone(), response).await,
                    Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Gate(GateError::Expired)))
                );
                interactions.resume(&id).await.unwrap();
            }
            let record = manager.kernel.proc(target).unwrap();
            assert!(
                manager
                    .store
                    .session(session)
                    .entries(&record, None)
                    .await
                    .unwrap()
                    .entries
                    .is_empty()
            );
            server.abort();
        });
    }
}
