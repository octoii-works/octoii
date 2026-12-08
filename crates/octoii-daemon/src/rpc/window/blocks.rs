//! Assemble view DTOs from verified storage records.

use std::fmt::Write;

use octoii_core::{BlockKind, BlockRef, DiffLineKind, DiffRef, ProcRecord, SessionId};
use octoii_protocol::window::{MountedBlock, PaneRef, RecordedFile};
use octoii_wire::wire_storage::volume_cursor;

use crate::{
    error::DaemonError,
    store::{ArtifactRecord, HostScene, StoreActor},
};

type Result<T> = std::result::Result<T, DaemonError>;

pub(crate) async fn artifact(
    store: &StoreActor,
    session: SessionId,
    id: &str,
) -> Result<Option<MountedBlock>> {
    let Some(ArtifactRecord {
        cursor,
        owner,
        title,
        text,
        browser_evidence,
    }) = store.artifact_record(session, id).await?
    else {
        return Ok(None);
    };
    let kind = BlockKind::Artifact(id.into());
    Ok(Some(MountedBlock {
        pane: PaneRef {
            block: BlockRef::for_kind(session, &kind),
            kind,
            owner,
            source_cursor: volume_cursor(&cursor),
            recorded: None,
        },
        title,
        text: Some(text),
        browser: None,
        browser_evidence,
    }))
}

pub(crate) async fn proc(
    store: &StoreActor,
    record: &ProcRecord,
    kind: BlockKind,
) -> Result<MountedBlock> {
    let cursor = store.session_cursor(record.session_id).await?;
    Ok(MountedBlock {
        title: record
            .name
            .clone()
            .unwrap_or_else(|| record.display_ref.clone()),
        pane: PaneRef {
            block: BlockRef::for_kind(record.session_id, &kind),
            kind,
            owner: record.instance(),
            source_cursor: volume_cursor(&cursor),
            recorded: None,
        },
        text: None,
        browser: None,
        browser_evidence: None,
    })
}

pub(crate) fn scene(
    session: SessionId,
    id: &str,
    cursor: &octoii_storage::Cursor,
    scene: HostScene,
) -> MountedBlock {
    let kind = BlockKind::Scene(id.into());
    MountedBlock {
        pane: PaneRef {
            block: BlockRef::for_kind(session, &kind),
            kind,
            owner: scene.owner,
            source_cursor: volume_cursor(cursor),
            recorded: None,
        },
        title: scene.title,
        text: Some(scene.packet),
        browser: None,
        browser_evidence: None,
    }
}

pub(crate) async fn recording(
    store: &StoreActor,
    proc: &ProcRecord,
    diff: &RecordedFile,
    render_file: bool,
) -> Result<Option<MountedBlock>> {
    let Some((cursor, file)) = store.recorded_file(proc, diff.seq, &diff.path).await? else {
        return Ok(None);
    };
    Ok(recorded_file(proc, diff, render_file, cursor, file))
}

pub(crate) fn recorded_file(
    proc: &ProcRecord,
    diff: &RecordedFile,
    render_file: bool,
    cursor: octoii_storage::Cursor,
    file: octoii_core::FileEdit,
) -> Option<MountedBlock> {
    if render_file {
        use octoii_core::FileRef;
        let patch = file.patch?;
        let kind = BlockKind::File(FileRef {
            path: file.path.clone(),
            revision: Some(format!("{}:{}", proc.id, diff.seq)),
        });
        return Some(MountedBlock {
            pane: PaneRef {
                block: BlockRef::for_kind(proc.session_id, &kind),
                kind,
                owner: proc.instance(),
                source_cursor: volume_cursor(&cursor),
                recorded: Some(diff.clone()),
            },
            title: file.path,
            text: Some(patch.after),
            browser: None,
            browser_evidence: None,
        });
    }
    let mut text = String::new();
    for line in file.lines {
        let prefix = match line.kind {
            DiffLineKind::Added => '+',
            DiffLineKind::Removed => '-',
            DiffLineKind::Context => ' ',
        };
        writeln!(text, "{prefix}{}", line.text).expect("writing to String is infallible");
    }
    if text.is_empty()
        && let Some(patch) = file.patch
    {
        text = patch.after;
    }
    if text.is_empty() {
        return None;
    }
    let kind = BlockKind::Diff(file.diff.unwrap_or_else(|| DiffRef {
        path: file.path.clone(),
        base_revision: None,
        head_revision: None,
    }));
    Some(MountedBlock {
        pane: PaneRef {
            block: BlockRef::recorded_diff(proc.session_id, proc.id, diff.seq, &diff.path),
            kind,
            owner: proc.instance(),
            source_cursor: volume_cursor(&cursor),
            recorded: Some(diff.clone()),
        },
        title: file.path,
        text: Some(text),
        browser: None,
        browser_evidence: None,
    })
}
