use std::collections::BTreeMap;

use bytes::Bytes;
use siphon_db::{DbError, KeyRange, Scope, WorkPool};
use siphon_durable::{
    CheckpointPin, Clock, CommitReceipt, DurableError, DurableScope, ReadScopeCx, TurnCx,
    commit_turn,
};
use siphon_store::{AuthVerifier, ChunkStore, RefStore, ScopeKeyResolver};

use super::tools::write_view;
use super::{AgentError, AgentPhase, AgentState, ThreadEvent};
use crate::schema::{ARTIFACT_INDEX, STATE, VIEW_INDEX, decode, encode};
use crate::view::{DurableView, ViewIndex, ViewSummary};

const TURN_PREFIX: &str = "turn/";

/// Identify the retained scope state before a user or automation turn begins.
pub fn turn_checkpoint(turn_id: u64) -> Result<CheckpointPin, DurableError> {
    CheckpointPin::new(format!("{TURN_PREFIX}{turn_id}"))
}

/// Decode a canonical Octoii turn checkpoint name.
pub fn retained_turn_id(name: &[u8]) -> Option<u64> {
    let digits = name.strip_prefix(TURN_PREFIX.as_bytes())?;
    if digits.first() == Some(&b'0') || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

impl AgentState {
    pub fn ensure_revert_ready(&self) -> Result<(), AgentError> {
        if !matches!(self.phase, AgentPhase::Idle | AgentPhase::Dormant)
            || self.active_turn_id.is_some()
            || !self.pending_effects.is_empty()
            || !self.active_scripts.is_empty()
            || self.pending_approval.is_some()
            || !self.queued_approvals.is_empty()
            || self.pending_wake.is_some()
        {
            return Err(AgentError::RevertRequiresIdle);
        }
        Ok(())
    }
}

/// Restore thread content and its model context in a forward Siphon commit.
/// Live control records and input rows keep their current values.
pub async fn revert_thread_checkpoint<C, R, A, K, W>(
    scope: &Scope<C, R, A, K, W>,
    turn_id: u64,
    epoch: u64,
    clock: &impl Clock,
) -> Result<CommitReceipt, AgentError>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
    W: WorkPool,
{
    let pin = turn_checkpoint(turn_id)?;
    let reader = scope.reader();
    loop {
        let base = scope.begin().await?;
        let current = ReadScopeCx::new(scope, &base);
        let mut state = read_state(&current).await?;
        state.ensure_revert_ready()?;
        let (_, retained) = reader
            .retained_snapshot(current.snapshot(), pin.name())
            .await?
            .ok_or(AgentError::UnknownCheckpoint(turn_id))?;
        let checkpoint = ReadScopeCx::at(scope, &retained);
        let through = checkpoint.event_cursor().await?;
        // Keep current control fields paired with Siphon's effect and alarm records.
        state.active_window_start = read_state(&checkpoint).await?.active_window_start;

        let mut cx = TurnCx::new(scope, &base);
        cx.put(STATE, encode(&state)?);
        cx.emit(encode(&ThreadEvent::CheckpointReverted {
            turn_id,
            through,
        })?)
        .await?;
        let view_range = KeyRange::prefix(b"v/");
        restore_views(
            &mut cx,
            current.range(view_range.clone()).await?,
            checkpoint.range(view_range).await?,
        )
        .await?;
        for prefix in [b"a/".as_slice(), b"m/"] {
            let range = KeyRange::prefix(prefix);
            restore_rows(
                &mut cx,
                current.range(range.clone()).await?,
                checkpoint.range(range).await?,
            );
        }
        if let Some(index) = checkpoint.get(ARTIFACT_INDEX).await? {
            cx.put(ARTIFACT_INDEX, Bytes::copy_from_slice(index.as_ref()));
        } else {
            cx.delete(ARTIFACT_INDEX);
        }

        let turn = cx.into_commit();
        match commit_turn(scope, base, epoch, clock.now_ms(), turn).await {
            Err(DurableError::Db(DbError::Conflict)) => continue,
            result => return Ok(result?),
        }
    }
}

async fn read_state(reader: &ReadScopeCx<'_, impl DurableScope>) -> Result<AgentState, AgentError> {
    Ok(reader
        .get(STATE)
        .await?
        .map(|state| decode(state.as_ref()))
        .transpose()?
        .unwrap_or_default())
}

async fn restore_views(
    cx: &mut TurnCx<'_, impl DurableScope>,
    current: BTreeMap<Bytes, Bytes>,
    retained: BTreeMap<Bytes, Bytes>,
) -> Result<(), AgentError> {
    let mut index = ViewIndex::default();
    for key in current.keys().filter(|key| !retained.contains_key(*key)) {
        cx.delete(key.clone());
    }
    for (key, row) in retained {
        let view: DurableView = decode(&row)?;
        if current.get(&key) == Some(&row) {
            index
                .views
                .insert(view.id.clone(), ViewSummary::from(&view));
        } else {
            write_view(cx, &mut index, view).await?;
        }
    }
    cx.put(VIEW_INDEX, encode(&index)?);
    Ok(())
}

fn restore_rows(
    cx: &mut TurnCx<'_, impl DurableScope>,
    current: BTreeMap<Bytes, Bytes>,
    retained: BTreeMap<Bytes, Bytes>,
) {
    for key in current.keys().filter(|key| !retained.contains_key(*key)) {
        cx.delete(key.clone());
    }
    for (key, row) in retained {
        if current.get(&key) != Some(&row) {
            cx.put(key, row);
        }
    }
}
