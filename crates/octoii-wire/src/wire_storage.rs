//! Conversion between authenticated volume coordinates and portable RPC values.

use octoii_protocol::storage::{
    ColdSegment, FenceState, HlcTimestamp, IntegrityKind, PreconditionKind, StorageError,
    UnsupportedOperation, VolumeCursor, VolumeId,
};
use octoii_storage::{BlobRef, Cursor, StoreError};

pub fn volume_cursor(cursor: &Cursor) -> VolumeCursor {
    VolumeCursor::new(
        VolumeId(cursor.volume().0),
        cursor.epoch(),
        cursor.seq(),
        cursor.key_epoch(),
        cursor.head_hash(),
    )
}

pub fn storage_cursor(
    cursor: &VolumeCursor,
    expected_volume: octoii_storage::VolumeId,
) -> Result<Cursor, StoreError> {
    if cursor.volume().0 != expected_volume.0 {
        return Err(StoreError::IntegrityViolation(
            octoii_storage::IntegrityKind::CursorVolumeMismatch,
        ));
    }
    Ok(Cursor::new(
        expected_volume,
        cursor.epoch(),
        cursor.seq(),
        cursor.key_epoch(),
        cursor.head_hash(),
    ))
}

pub fn cold_segment(blob: &BlobRef) -> ColdSegment {
    ColdSegment {
        id: *blob.capability().0,
        key_epoch: blob.key_epoch(),
        size: blob.size(),
    }
}

pub fn storage_error(error: StoreError) -> StorageError {
    match error {
        StoreError::HeadConflict {
            current_hash,
            current_epoch,
            current_seq,
        } => StorageError::HeadConflict {
            current_hash,
            current_epoch,
            current_seq,
        },
        StoreError::PreconditionFailed { key, kind } => {
            use octoii_storage::PreconditionKind as Native;
            let kind = match kind {
                Native::AlreadyExists => PreconditionKind::AlreadyExists,
                Native::HashMismatch => PreconditionKind::HashMismatch,
                Native::InboxHeadChanged => PreconditionKind::InboxHeadChanged,
                Native::ArchiveSequenceMismatch => PreconditionKind::ArchiveSequenceMismatch,
            };
            StorageError::PreconditionFailed {
                key: key.to_vec(),
                kind,
            }
        }
        StoreError::EpochFenced(state) => StorageError::EpochFenced(fence(state)),
        StoreError::GcPublicationFenced { cutoff_ms } => {
            StorageError::GcPublicationFenced { cutoff_ms }
        }
        StoreError::IntegrityViolation(kind) => {
            use octoii_storage::IntegrityKind as Native;
            let kind = match kind {
                Native::ForkDetected => IntegrityKind::ForkDetected,
                Native::KeyEpochRollback => IntegrityKind::KeyEpochRollback,
                Native::SignatureInvalid => IntegrityKind::SignatureInvalid,
                Native::CursorVolumeMismatch => IntegrityKind::CursorVolumeMismatch,
            };
            StorageError::IntegrityViolation(kind)
        }
        StoreError::ColdSegmentUnavailable { blob } => StorageError::ColdSegmentUnavailable {
            blob: cold_segment(&blob),
        },
        StoreError::ArchivedKeyImmutable => StorageError::ArchivedKeyImmutable,
        StoreError::VolumeTombstoned => StorageError::VolumeTombstoned,
        StoreError::Unauthorized => StorageError::Unauthorized,
        StoreError::UnknownVolume { volume } => StorageError::UnknownVolume {
            volume: VolumeId(volume.0),
        },
        StoreError::InvalidOperation { reason } => StorageError::InvalidOperation { reason },
        StoreError::Unsupported { operation } => {
            use octoii_storage::UnsupportedOperation as Native;
            let operation = match operation {
                Native::Sync => UnsupportedOperation::Sync,
                Native::Backup => UnsupportedOperation::Backup,
                Native::Restore => UnsupportedOperation::Restore,
                Native::StrictVolume => UnsupportedOperation::StrictVolume,
                Native::GarbageCollection => UnsupportedOperation::GarbageCollection,
            };
            StorageError::Unsupported { operation }
        }
        StoreError::Persistence { operation, detail } => {
            StorageError::Persistence { operation, detail }
        }
        StoreError::Expired => StorageError::Expired,
        StoreError::EngineClosed => StorageError::EngineClosed,
        StoreError::SchemaMismatch { expected, found } => {
            StorageError::SchemaMismatch { expected, found }
        }
        StoreError::UnsupportedSchemaVersion {
            tag,
            found,
            max_supported,
        } => StorageError::UnsupportedSchemaVersion {
            tag,
            found,
            max_supported,
        },
        StoreError::Corrupt { detail } => StorageError::Corrupt { detail },
        StoreError::Transient { detail } => StorageError::Transient { detail },
        StoreError::NotFound => StorageError::NotFound,
    }
}

fn fence(state: octoii_storage::FenceState) -> FenceState {
    use octoii_storage::FenceState as Native;

    match state {
        Native::Unobserved => FenceState::Unobserved,
        Native::NoLease { observed_epoch } => FenceState::NoLease { observed_epoch },
        Native::Held {
            holder,
            epoch,
            expires_hlc,
        } => FenceState::Held {
            holder: octoii_core::HostId(holder.0),
            epoch,
            expires_hlc: HlcTimestamp {
                physical_ms: expires_hlc.physical_ms,
                logical: expires_hlc.logical,
                node_id: expires_hlc.node_id,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observer_diagnostics_do_not_export_the_archive_capability() {
        let key = [0xfe; 32];
        let blob = BlobRef::new([23; 32], key, 35, 2048);
        let error = storage_error(StoreError::ColdSegmentUnavailable { blob });
        let payload = postcard::to_stdvec(&error).unwrap();
        assert!(!payload.windows(key.len()).any(|part| part == key));
        assert_eq!(
            postcard::from_bytes::<StorageError>(&payload).unwrap(),
            StorageError::ColdSegmentUnavailable {
                blob: ColdSegment {
                    id: [23; 32],
                    key_epoch: 35,
                    size: 2048
                },
            }
        );
    }

    #[test]
    fn wire_coordinates_and_fences_preserve_authenticated_values() {
        let cursor = Cursor::new(octoii_storage::VolumeId([42; 16]), 5, 8, 13, [21; 32]);
        let projection = volume_cursor(&cursor);
        assert_eq!(
            storage_cursor(&projection, cursor.volume()).unwrap(),
            cursor
        );
        assert!(storage_cursor(&projection, octoii_storage::VolumeId([9; 16])).is_err());
        let expires_hlc = octoii_storage::HlcTimestamp {
            physical_ms: 9_825_016,
            logical: u32::MAX,
            node_id: 55,
        };
        let error = StoreError::EpochFenced(octoii_storage::FenceState::Held {
            holder: octoii_storage::HostId([23; 32]),
            epoch: 62,
            expires_hlc,
        });
        assert_eq!(
            storage_error(error),
            StorageError::EpochFenced(FenceState::Held {
                holder: octoii_core::HostId([23; 32]),
                epoch: 62,
                expires_hlc: HlcTimestamp {
                    physical_ms: expires_hlc.physical_ms,
                    logical: expires_hlc.logical,
                    node_id: expires_hlc.node_id,
                },
            })
        );
    }
}
