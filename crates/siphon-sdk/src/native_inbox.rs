use std::ffi::c_void;

use super::NativeLibrary;
use bytes::Bytes;

use crate::{
    StoreError,
    volume::{BlobAttach, HostId, InboxEntry, InboxHeadBatch, LeaseGuard, VolumeId, WriteOp},
};

use super::{
    Callback, ENGINE_CLOSED, Error, LocalFuture, NativeVolumeView, NativeVolumeWriter, complete,
    receive,
    scan::decode_blob,
    writer::{Attachments, LeaseWire, OpWire, encode_op, take},
};

const CAP_VOLUME_INBOX: u64 = 256;

type Pending = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    u32,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;
type Peek = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const LeaseWire,
    u32,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;
type Enqueue = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const OpWire,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;
type Rebase = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    u64,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;

#[derive(Clone, Copy)]
pub(super) struct InboxApi {
    pending: Pending,
    peek: Peek,
    enqueue: Enqueue,
    rebase: Rebase,
}

impl InboxApi {
    pub(super) unsafe fn load(
        library: &NativeLibrary,
        capabilities: u64,
    ) -> Result<Option<Self>, Error> {
        if capabilities & CAP_VOLUME_INBOX == 0 {
            return Ok(None);
        }
        // SAFETY: The caller verified the pinned v1 binary and negotiated Inbox support.
        unsafe {
            Ok(Some(Self {
                pending: native_symbol!(library, siphon_read_view_inbox_pending)?,
                peek: native_symbol!(library, siphon_inbox_peek_heads)?,
                enqueue: native_symbol!(library, siphon_inbox_enqueue)?,
                rebase: native_symbol!(library, siphon_inbox_rebase)?,
            }))
        }
    }
}

impl NativeVolumeView {
    pub fn read_inbox_pending(
        &self,
        max_heads: usize,
    ) -> Result<LocalFuture<Result<Vec<InboxHeadBatch>, Error>>, Error> {
        let engine = self.origin.upgrade().ok_or(Error::Status(ENGINE_CLOSED))?;
        let pending = engine.abi.inbox.ok_or(Error::MissingCapabilities)?.pending;
        let volume = self.cursor()?.volume();
        let limit = checked_limit(max_heads)?;
        let id = engine.next_id()?;
        let receiver = engine.callbacks.register(id)?;
        // SAFETY: Native borrows the engine and view only during submission.
        let status = unsafe {
            pending(
                engine.handle.as_ptr(),
                self.handle.as_ptr(),
                limit,
                id,
                Some(complete),
                engine.callbacks.context(),
            )
        };
        engine.callbacks.finish_submission(id, status)?;
        Ok(decode_reply(Box::pin(receive(receiver)), volume, max_heads))
    }
}

impl NativeVolumeWriter {
    pub fn enqueue_inbox(
        &self,
        mut entry: InboxEntry,
        blobs: Vec<BlobAttach>,
    ) -> Result<LocalFuture<Result<(), Error>>, Error> {
        entry.blobs.clear();
        let value = postcard::to_stdvec(&entry)
            .map_err(|_| StoreError::InvalidOperation {
                reason: "could not encode Inbox intent".into(),
            })?
            .into();
        let op = WriteOp::Put {
            key: Bytes::new(),
            value,
            blobs,
        };
        let attachments = Attachments::for_op(&op)?;
        let wire = encode_op(&op, &attachments, &[])?;
        let response = self.request(|engine, writer, id| {
            let enqueue = engine.abi.inbox.ok_or(Error::MissingCapabilities)?.enqueue;
            // SAFETY: Native copies the intent and retains the attachments before returning.
            Ok(unsafe {
                enqueue(
                    engine.handle.as_ptr(),
                    writer,
                    &wire,
                    id,
                    Some(complete),
                    engine.callbacks.context(),
                )
            })
        })?;
        Ok(Box::pin(async move { response.await.map(drop) }))
    }

    pub fn peek_inbox_heads(
        &self,
        lease: &LeaseGuard,
        max_heads: usize,
    ) -> Result<LocalFuture<Result<Vec<InboxHeadBatch>, Error>>, Error> {
        let limit = checked_limit(max_heads)?;
        let volume = lease.volume;
        let lease = LeaseWire::from(lease);
        let response = self.request(|engine, writer, id| {
            let peek = engine.abi.inbox.ok_or(Error::MissingCapabilities)?.peek;
            // SAFETY: Native copies the borrowed lease before returning.
            Ok(unsafe {
                peek(
                    engine.handle.as_ptr(),
                    writer,
                    &lease,
                    limit,
                    id,
                    Some(complete),
                    engine.callbacks.context(),
                )
            })
        })?;
        Ok(decode_reply(response, volume, max_heads))
    }

    pub fn rebase_inbox(&self, cutoff_ms: u64) -> Result<LocalFuture<Result<(), Error>>, Error> {
        let response = self.request(|engine, writer, id| {
            let rebase = engine.abi.inbox.ok_or(Error::MissingCapabilities)?.rebase;
            // SAFETY: The registered callback and native writer stay alive across submission.
            Ok(unsafe {
                rebase(
                    engine.handle.as_ptr(),
                    writer,
                    cutoff_ms,
                    id,
                    Some(complete),
                    engine.callbacks.context(),
                )
            })
        })?;
        Ok(Box::pin(async move { response.await.map(drop) }))
    }
}

fn checked_limit(limit: usize) -> Result<u32, Error> {
    if limit > 128 {
        return Err(StoreError::InvalidOperation {
            reason: "Inbox head limit exceeds 128".into(),
        }
        .into());
    }
    Ok(limit as u32)
}

fn decode_reply(
    response: LocalFuture<Result<Option<super::OwnedBytes>, Error>>,
    volume: VolumeId,
    limit: usize,
) -> LocalFuture<Result<Vec<InboxHeadBatch>, Error>> {
    Box::pin(async move {
        let bytes = response.await?.ok_or(Error::Disconnected)?;
        decode_batches(bytes.as_slice(), volume, limit).ok_or(Error::Disconnected)
    })
}

fn decode_batches(mut wire: &[u8], volume: VolumeId, limit: usize) -> Option<Vec<InboxHeadBatch>> {
    let count = u32::from_le_bytes(take(&mut wire)?) as usize;
    if count > limit {
        return None;
    }
    let mut batches = Vec::with_capacity(count);
    for _ in 0..count {
        let writer = HostId(take(&mut wire)?);
        let head_hash = take(&mut wire)?;
        let batch_digest = take(&mut wire)?;
        let count = u32::from_le_bytes(take(&mut wire)?) as usize;
        if count > 128 {
            return None;
        }
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let entry_id = take::<16>(&mut wire)?;
            let length = u32::from_le_bytes(take(&mut wire)?) as usize;
            let (intent, rest) = wire.split_at_checked(length)?;
            let (mut entry, trailing): (InboxEntry, _) = postcard::take_from_bytes(intent).ok()?;
            if !trailing.is_empty()
                || entry.id != entry_id
                || entry.sender != writer
                || !entry.blobs.is_empty()
                || entry
                    .base_cursor
                    .as_ref()
                    .is_some_and(|cursor| cursor.volume() != volume)
            {
                return None;
            }
            wire = rest;
            let count = u32::from_le_bytes(take(&mut wire)?) as usize;
            if count > 128 {
                return None;
            }
            for _ in 0..count {
                entry.blobs.push(decode_blob(&mut wire)?);
            }
            entries.push(entry);
        }
        batches.push(InboxHeadBatch {
            writer,
            head_hash,
            batch_digest,
            entries,
        });
    }
    wire.is_empty().then_some(batches)
}
