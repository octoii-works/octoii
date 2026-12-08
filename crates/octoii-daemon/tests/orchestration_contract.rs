//! Cross-layer contract for a scoped message and its leased v1 storage record.

use std::num::NonZeroU64;

use octoii_core::{
    ArtifactLink, ArtifactPointer, EnvelopeKind, EnvelopeSender, MailboxEnvelope, ProcId,
    ProcInstance, ProcTarget, SessionId,
};
use octoii_protocol::orchestration::ProcSendRequest;
use octoii_storage::{
    HlcTimestamp, HostId, MailboxRecord, MemVolumeStore, OctoiiStore, ReadView, ScanOrder,
    StoreError, Volume, WriteOp, keys::StoreKey,
};

#[tokio::test]
async fn scoped_message_round_trips_and_stale_leased_writes_cannot_reuse_its_sequence() {
    let session = SessionId([3; 16]);
    let sender = ProcInstance {
        proc_id: ProcId([4; 16]),
        instance_gen: 5,
    };
    let recipient = ProcInstance {
        proc_id: ProcId([6; 16]),
        instance_gen: 7,
    };
    let host = HostId([2; 32]);
    let message = ProcSendRequest {
        target: ProcTarget::Exact(recipient),
        body: "Review the test result".into(),
        artifacts: vec![ArtifactLink {
            session_id: session,
            title: "Test result".into(),
            content: ArtifactPointer {
                origin: octoii_core::HostId(host.0),
                digest: [8; 32],
                size: 42,
            },
        }],
        steer: false,
    };
    let wire = postcard::to_stdvec(&message).unwrap();
    let decoded = postcard::from_bytes::<ProcSendRequest>(&wire).unwrap();
    assert_eq!(decoded, message);
    decoded.validate_for_session(session).unwrap();
    assert!(decoded.validate_for_session(SessionId([9; 16])).is_err());
    let mut forged = serde_json::to_value(&message).unwrap();
    forged["from"] = serde_json::to_value(EnvelopeSender::System).unwrap();
    assert!(serde_json::from_value::<ProcSendRequest>(forged).is_err());

    let memory = MemVolumeStore::new(host, || HlcTimestamp {
        physical_ms: 10,
        logical: 0,
        node_id: 1,
    });
    let store = OctoiiStore::daemon_writer(memory, host);
    let volume = Volume::Session(session.0);
    store.open_volume(volume).await.unwrap();
    let lease = store.acquire_lease(volume, 1_000).await.unwrap();
    let envelope = |seq| {
        let record = MailboxEnvelope {
            seq,
            to: recipient.proc_id,
            from: EnvelopeSender::Proc(sender),
            kind: EnvelopeKind::Message,
            correlation: None,
            body: decoded.body.clone(),
            artifacts: decoded.artifacts.clone(),
            created_ms: 10,
            consumed_ms: None,
        };
        record.validate_for_session(session).unwrap();
        assert!(record.validate_for_session(SessionId([9; 16])).is_err());
        record
    };

    let view = store.open_view(volume).await.unwrap();
    assert!(matches!(
        store.orchestration_batch::<MailboxEnvelope>([9; 16], &view),
        Err(StoreError::Unauthorized)
    ));
    let generation = NonZeroU64::new(recipient.instance_gen).unwrap();
    let mut first = store.orchestration_batch(session.0, &view).unwrap();
    first
        .append_mailbox(recipient.proc_id.0, generation, None, |seq| {
            Ok(envelope(seq.get()))
        })
        .await
        .unwrap();
    let mut stale = store.orchestration_batch(session.0, &view).unwrap();
    stale
        .append_mailbox(recipient.proc_id.0, generation, None, |seq| {
            Ok(envelope(seq.get()))
        })
        .await
        .unwrap();
    let meta = |value: &'static [u8]| WriteOp::Put {
        key: StoreKey::Meta.encode(),
        value: bytes::Bytes::from_static(value),
        blobs: Vec::new(),
    };
    store
        .commit_orchestration(&lease, first, vec![meta(b"accepted")])
        .await
        .unwrap();
    assert!(matches!(
        store
            .commit_orchestration(&lease, stale, vec![meta(b"stale")])
            .await,
        Err(StoreError::HeadConflict { .. } | StoreError::PreconditionFailed { .. })
    ));

    let view = store.open_view(volume).await.unwrap();
    assert_eq!(
        view.get(&StoreKey::Meta.encode()).await.unwrap().as_deref(),
        Some(b"accepted".as_slice())
    );
    let mut second = store.orchestration_batch(session.0, &view).unwrap();
    second
        .append_mailbox(recipient.proc_id.0, generation, None, |seq| {
            Ok(envelope(seq.get()))
        })
        .await
        .unwrap();
    store
        .commit_orchestration(&lease, second, Vec::new())
        .await
        .unwrap();

    let view = store.open_view(volume).await.unwrap();
    let page = view
        .scan_prefix(
            &StoreKey::mailbox_prefix(recipient.proc_id.0),
            ScanOrder::Asc,
            None,
            8,
        )
        .await
        .unwrap();
    assert_eq!(page.entries.len(), 2);
    for (index, (key, bytes)) in page.entries.iter().enumerate() {
        let expected = (index + 1) as u64;
        assert_eq!(&key[key.len() - 8..], &expected.to_be_bytes());
        assert_eq!(&bytes[..6], b"O1\0\x21\0\x01");
        let coordinate = StoreKey::decode(key).unwrap();
        let record =
            MailboxRecord::<MailboxEnvelope>::decode_at(session.0, coordinate, bytes).unwrap();
        assert!(
            matches!(record, MailboxRecord::Envelope { instance_gen, envelope: stored, .. }
                if instance_gen == generation && stored == envelope(expected))
        );
        assert!(MailboxRecord::<MailboxEnvelope>::decode_at([9; 16], coordinate, bytes).is_err());
    }
}
