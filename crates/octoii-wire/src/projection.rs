//! PTY snapshot projection from a verified Session read view.

use octoii_core::{DriverKind, ProcInstance, PtySnapshot, PtySnapshotPage, SessionId};
use octoii_storage::{ReadView, ScanOrder, StoreError, keys::StoreKey};

use crate::records::{PROC, PTY_SNAPSHOT};

/// Pages an exact PTY instance from a verified Session read view.
pub async fn read_pty_snapshots(
    view: &impl ReadView,
    session: SessionId,
    instance: ProcInstance,
    after: Option<u64>,
) -> Result<PtySnapshotPage, StoreError> {
    let key = StoreKey::Proc(instance.proc_id.0).encode();
    let proc = PROC.decode(&view.get(&key).await?.ok_or(StoreError::Unauthorized)?)?;
    if proc.session_id != session
        || proc.instance() != instance
        || !matches!(proc.driver, DriverKind::Pty { .. })
    {
        return Err(StoreError::Unauthorized);
    }
    let prefix = StoreKey::log_prefix(instance.proc_id.0);
    let after = after.map(|seq| {
        StoreKey::Log {
            proc: instance.proc_id.0,
            seq,
        }
        .encode()
    });
    let page = view
        .scan_prefix(&prefix, ScanOrder::Asc, after.as_deref(), 16)
        .await?;
    let mut snapshots = Vec::with_capacity(page.entries.len());
    let mut scanned = None;
    for (key, value) in page.entries {
        let Some(StoreKey::Log { proc, seq }) = StoreKey::decode(&key) else {
            return Err(invalid("invalid settled PTY snapshot key"));
        };
        let row = PTY_SNAPSHOT.decode(&value)?;
        if proc != instance.proc_id.0
            || row.target.proc_id != instance.proc_id
            || !PtySnapshot::valid_text(&row.visible_text)
        {
            return Err(invalid("invalid settled PTY snapshot row"));
        }
        if row.target == instance {
            snapshots.push((seq, row));
        }
        scanned = Some(seq);
    }
    let cold_gap = page.cold_gap.is_some();
    let next_after = (page.next_cursor.is_some() || cold_gap)
        .then_some(scanned)
        .flatten();
    Ok(PtySnapshotPage {
        snapshots,
        next_after,
        cold_gap,
    })
}

fn invalid(reason: &str) -> StoreError {
    StoreError::InvalidOperation {
        reason: reason.into(),
    }
}
