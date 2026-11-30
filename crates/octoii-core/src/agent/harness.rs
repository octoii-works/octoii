use bytes::Bytes;
use siphon_durable::{Directive, DurableScope, EffectId, EffectOutcome};

use super::{
    AgentError, AgentPhase, ApprovalKind, AutomationRunOutcome, PendingEffectMeta, ThreadEvent,
    UserMessage,
    transition::{Transition, get},
};
use crate::{
    driver::{DriverBinding, HarnessInstanceRef},
    harness::{
        EFFECT_KIND, HarnessAction, HarnessActivity, HarnessDelivery, HarnessDispatch,
        HarnessOutcome, HarnessReceipt, HarnessStatus, HarnessUncertainty, receipt_key,
    },
    schema::{decode, encode},
};

impl<S: DurableScope> Transition<'_, '_, S> {
    pub(super) fn active_harness(&self) -> Option<(u64, HarnessInstanceRef)> {
        let DriverBinding::External { instance, .. } = &self.meta.driver_binding else {
            return None;
        };
        Some((self.state.active_turn_id?, instance.clone()))
    }

    pub(super) async fn steer_harness(
        &mut self,
        turn_id: u64,
        instance: HarnessInstanceRef,
        message: UserMessage,
    ) -> Result<(), AgentError> {
        if self.state.has_pending_provider_interaction() || self.harness_interrupt_pending().await?
        {
            self.harness_control_notice(
                "Resolve the pending provider interaction or interruption before steering.",
            )
            .await?;
            return Ok(());
        }
        let mut accepted = false;
        for (&id, pending) in &self.state.pending_effects {
            if !matches!(pending, PendingEffectMeta::Harness) {
                continue;
            }
            let Some(receipt) = get::<HarnessReceipt>(self.cx, &receipt_key(id)).await? else {
                continue;
            };
            match receipt.dispatch.action {
                HarnessAction::Steer => {
                    self.harness_control_notice(
                        "Wait for the provider to acknowledge the pending steer.",
                    )
                    .await?;
                    return Ok(());
                }
                HarnessAction::Start { .. } | HarnessAction::Resolve { .. } => {
                    accepted |= receipt.delivery == HarnessDelivery::Accepted
                        && receipt.dispatch.turn_id == turn_id;
                }
                HarnessAction::Interrupt => {}
            }
        }
        if !accepted {
            self.harness_control_notice(
                "Wait for the provider to accept the turn before steering.",
            )
            .await?;
            return Ok(());
        }
        self.append(message.into()).await?;
        self.schedule_harness(turn_id, instance, HarnessAction::Steer)
            .await
    }

    pub(super) async fn schedule_harness(
        &mut self,
        turn_id: u64,
        instance: HarnessInstanceRef,
        action: HarnessAction,
    ) -> Result<(), AgentError> {
        let epoch = self.approval_epoch.ok_or(AgentError::Invalid(
            "provider dispatch requires an active lease",
        ))?;
        let through_seq = self.cx.event_cursor().await?;
        let domain = match action {
            HarnessAction::Start { .. } => "octoii/v4/harness.turn",
            HarnessAction::Resolve { .. } => "octoii/v4/harness.resolve",
            HarnessAction::Interrupt => "octoii/v4/harness.interrupt",
            HarnessAction::Steer => "octoii/v4/harness.steer",
        };
        let id = self.effect_id(domain, &turn_id.to_be_bytes()).await?;
        if get::<HarnessReceipt>(self.cx, &receipt_key(id))
            .await?
            .is_some()
        {
            return Ok(());
        }
        let controls_active_turn = matches!(action, HarnessAction::Steer);
        let dispatch = HarnessDispatch {
            turn_id,
            through_seq,
            epoch,
            instance,
            workspace_id: self.meta.workspace_id.clone(),
            action,
        };
        let receipt = HarnessReceipt {
            dispatch,
            delivery: HarnessDelivery::Intended,
        };
        self.cx.put(receipt_key(id), encode(&receipt)?)?;
        self.cx.directive(Directive::ScheduleEffect {
            id,
            kind: Bytes::from_static(EFFECT_KIND),
            payload: encode(&receipt.dispatch)?,
        });
        self.state
            .pending_effects
            .insert(id, PendingEffectMeta::Harness);
        if !controls_active_turn {
            self.state.phase = AgentPhase::RunningLlm;
        }
        Ok(())
    }

    pub(super) async fn finish_harness(
        &mut self,
        id: EffectId,
        outcome: EffectOutcome,
    ) -> Result<(), AgentError> {
        let key = receipt_key(id);
        let mut receipt: HarnessReceipt = get(self.cx, &key)
            .await?
            .ok_or(AgentError::Invalid("provider dispatch receipt missing"))?;
        let (response, activities, status) = match outcome {
            EffectOutcome::Completed(data) => match decode::<HarnessOutcome>(&data) {
                Ok(outcome) => (outcome.response, outcome.activities, outcome.status),
                Err(_) => (
                    None,
                    Vec::new(),
                    HarnessStatus::Unknown("provider outcome could not be decoded".into()),
                ),
            },
            EffectOutcome::Failed(_) | EffectOutcome::Interrupted { .. } => (
                None,
                Vec::new(),
                HarnessStatus::Unknown(
                    "provider dispatch was interrupted before its outcome was recorded".into(),
                ),
            ),
        };
        receipt.delivery = match status {
            HarnessStatus::Completed
            | HarnessStatus::Waiting(_)
            | HarnessStatus::Cancelled
            | HarnessStatus::Steered => HarnessDelivery::Confirmed,
            HarnessStatus::Failed(_) | HarnessStatus::ResolutionRejected { .. } => {
                HarnessDelivery::Failed
            }
            HarnessStatus::Unknown(_) => HarnessDelivery::Unknown,
        };
        self.cx.put(key, encode(&receipt)?)?;
        if matches!(receipt.dispatch.action, HarnessAction::Steer) {
            match status {
                HarnessStatus::Steered => {}
                HarnessStatus::Failed(message) | HarnessStatus::Unknown(message) => {
                    self.harness_control_notice(&message).await?
                }
                _ => return Err(AgentError::Invalid("unexpected provider steer outcome")),
            }
            if self.state.active_turn_id.is_none() {
                self.advance_tools().await?;
            }
            return Ok(());
        }
        for activity in activities {
            self.append(ThreadEvent::HarnessActivity(activity)).await?;
        }
        if let Some(response) = response {
            self.state.live_watermark = self
                .state
                .live_watermark
                .max(response.live_watermark.unwrap_or(0));
            self.append(ThreadEvent::AssistantTurn(response)).await?;
        }
        match status {
            HarnessStatus::Completed => {
                self.mark_turn_completed(AutomationRunOutcome::Succeeded)
                    .await?;
                self.advance_tools().await
            }
            HarnessStatus::Cancelled => {
                self.append(ThreadEvent::TurnCancelled).await?;
                self.finish_turn(AutomationRunOutcome::Interrupted).await
            }
            HarnessStatus::Failed(message) => self.llm_failed(message).await,
            HarnessStatus::Steered => Err(AgentError::Invalid(
                "provider turn returned a control outcome",
            )),
            HarnessStatus::Waiting(interaction) => {
                self.request_approval(ApprovalKind::Harness(interaction))
                    .await?;
                self.state.phase = AgentPhase::WaitingApproval;
                Ok(())
            }
            HarnessStatus::ResolutionRejected {
                interaction,
                message,
            } => {
                self.request_reviewed_approval(ApprovalKind::Harness(interaction), Some(message))
                    .await?;
                self.state.phase = AgentPhase::WaitingApproval;
                Ok(())
            }
            HarnessStatus::Unknown(message) => {
                self.interrupt(id, receipt.dispatch.epoch, &message).await?;
                self.state.harness_uncertain = Some(match receipt.dispatch.action {
                    HarnessAction::Resolve { .. } => HarnessUncertainty::Interaction,
                    _ => HarnessUncertainty::Turn,
                });
                self.state.phase = AgentPhase::Idle;
                self.mark_turn_completed(AutomationRunOutcome::Interrupted)
                    .await
            }
        }
    }

    async fn harness_control_notice(&mut self, message: &str) -> Result<(), AgentError> {
        self.append(ThreadEvent::HarnessActivity(
            HarnessActivity::ControlNotice {
                message: message.into(),
            },
        ))
        .await?;
        Ok(())
    }

    pub(super) async fn abandon_harness_dispatch(
        &mut self,
        id: EffectId,
    ) -> Result<(), AgentError> {
        let key = receipt_key(id);
        if let Some(mut receipt) = get::<HarnessReceipt>(self.cx, &key).await? {
            receipt.delivery = HarnessDelivery::Unknown;
            self.cx.put(key, encode(&receipt)?)?;
        }
        Ok(())
    }

    pub(super) async fn harness_interrupt_pending(&self) -> Result<bool, AgentError> {
        for (&id, pending) in &self.state.pending_effects {
            if matches!(pending, PendingEffectMeta::Harness)
                && get::<HarnessReceipt>(self.cx, &receipt_key(id))
                    .await?
                    .is_some_and(|receipt| {
                        matches!(receipt.dispatch.action, HarnessAction::Interrupt)
                    })
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
