#ifndef SIPHON_H
#define SIPHON_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Provisional surface. Query capabilities before using optional operations. */
typedef struct SiphonEngine SiphonEngine;
typedef struct SiphonBytes SiphonBytes;
typedef struct SiphonHeadView SiphonHeadView;
typedef struct SiphonReadView SiphonReadView;
typedef struct SiphonVolumeWriter SiphonVolumeWriter;
typedef struct SiphonStagedBlob SiphonStagedBlob;
typedef struct SiphonBlobRef SiphonBlobRef;
typedef uint32_t SiphonStatus;

enum {
    SIPHON_OK = 0,
    SIPHON_INVALID_ARGUMENT = 1,
    SIPHON_ENGINE_CLOSED = 2,
    SIPHON_STORAGE_ERROR = 3,
    SIPHON_WATCH_CLOSED = 4,
    SIPHON_RESYNC_REQUIRED = 5,
    SIPHON_VOLUME_TOMBSTONED = 6,
    SIPHON_UNAUTHORIZED = 7,
    SIPHON_INTEGRITY_VIOLATION = 8,
    SIPHON_EPOCH_FENCED = 9,
    SIPHON_HEAD_CONFLICT = 10,
    SIPHON_PRECONDITION_FAILED = 11,
    SIPHON_ARCHIVED_KEY_IMMUTABLE = 12,
    SIPHON_COLD_SEGMENT_UNAVAILABLE = 13,
    SIPHON_EXPIRED = 14,
    SIPHON_GC_PUBLICATION_FENCED = 15,
    SIPHON_GC_MARK_STALE = 16,
    SIPHON_SYNC_UNAVAILABLE = 17
};

enum {
    SIPHON_CAP_SIGNED_HEAD = 1,
    SIPHON_CAP_REF_WATCH = 2,
    SIPHON_CAP_HEAD_VIEW = 4,
    SIPHON_CAP_READ_ONLY_HEAD = 8,
    SIPHON_CAP_VOLUME_POINT_READ = 16,
    SIPHON_CAP_VOLUME_FENCED_WRITE = 32,
    SIPHON_CAP_VOLUME_SCAN = 64,
    SIPHON_CAP_VOLUME_WATCH = 128,
    SIPHON_CAP_VOLUME_INBOX = 256,
    SIPHON_CAP_VOLUME_LOCAL_ADMIN = 512,
    SIPHON_CAP_VOLUME_SYNC = 1024,
    SIPHON_CAP_VOLUME_OPERATIONS = 2048,
    SIPHON_CAP_VOLUME_ASYNC_OPEN = 4096,
    SIPHON_CAP_VOLUME_ARCHIVE = 8192,
    SIPHON_CAP_VOLUME_REPLICA_PULL = 16384,
    SIPHON_CAP_VOLUME_MATERIAL_CHAIN = 32768,
    SIPHON_CAP_VOLUME_HUB_WRITE = 65536
};

typedef void (*SiphonCallback)(void *context, uint64_t id, SiphonStatus status, SiphonBytes *result);

uint32_t siphon_abi_version(void);
uint64_t siphon_capabilities(void);

/* The native path is borrowed only for this call. NULL indicates failure. */
SiphonEngine *siphon_engine_open(const char *path);

/* Observe an existing pack independently of the writer. Exposes signed heads. */
SiphonEngine *siphon_engine_open_read_only(const char *path);

/*
 * The scope is a copied 16-byte ID. IDs must increase across accepted
 * requests and subscriptions on the engine. SIPHON_OK means one callback
 * (head) or a stream ending with SIPHON_WATCH_CLOSED (watch).
 * Keep context alive through the terminal callback's return. Callbacks run
 * on worker threads. Each nonnull result is owned by the caller.
 */
SiphonStatus siphon_engine_head(const SiphonEngine *engine, const uint8_t (*scope)[16],
                                uint64_t id, SiphonCallback callback, void *context);
SiphonStatus siphon_watch_open(const SiphonEngine *engine, const uint8_t (*scope)[16],
                               uint64_t id, SiphonCallback callback, void *context);

/* Queues an unsubscribe. No callback can follow SIPHON_WATCH_CLOSED. */
SiphonStatus siphon_watch_close(const SiphonEngine *engine, uint64_t id);

/*
 * Reject new work and drain accepted requests, snapshot reads and watches.
 * An optional callback with ID zero confirms quiescence. Free the engine after calls
 * referencing it have returned. Engine free joins the native worker and
 * must be called outside callbacks. Results can be freed after quiescence.
 */
SiphonStatus siphon_engine_close(const SiphonEngine *engine, SiphonCallback callback, void *context);
void siphon_engine_free(SiphonEngine *engine);

/* Immutable signed-head snapshot. Both output pointers are caller-owned. */
SiphonStatus siphon_head_view_open(const SiphonEngine *engine, const uint8_t (*scope)[16],
                                  SiphonHeadView **out);
SiphonStatus siphon_head_view_read(const SiphonHeadView *view, SiphonBytes **out);
void siphon_head_view_free(SiphonHeadView *view);

typedef struct SiphonVolumeReadAccess {
    uint8_t scope[16];
    uint8_t authority[32];
    uint8_t trusted_roster[32];
    /* Zero selects an authority-signed delegation on a read-only pack engine.
       A roster device ID is required on a writable or restored engine. */
    uint8_t device[32];
    /* The recipient's original CSPRNG-generated X-Wing seed. */
    uint8_t recipient_seed[32];
    /* Contiguous signed v2 rosters in ascending revision order, each preceded
       by its u32 LE byte length. The last roster must hash to trusted_roster. */
    const uint8_t *roster;
    size_t roster_len;
    /* Consecutive sealed v2 envelopes for this recipient in ascending key epoch.
       The final envelope must match the current roster's key epoch. */
    const uint8_t *envelope;
    size_t envelope_len;
    uint32_t strict;
} SiphonVolumeReadAccess;

typedef struct SiphonVolumeCursor {
    uint8_t volume[16];
    uint64_t epoch;
    uint64_t sequence;
    uint32_t key_epoch;
    uint8_t head_hash[32];
} SiphonVolumeCursor;

/*
 * Open an authenticated snapshot using a signed roster chain and sealed keys.
 * The caller supplies an independently trusted hash for the latest roster.
 * Earlier keys can decrypt retained data and confer no current permissions.
 * Only the open call borrows the access structure and its buffers.
 * strict is zero for standard volumes or one for strict volumes.
 */
SiphonStatus siphon_read_view_open(const SiphonEngine *engine,
                                  const SiphonVolumeReadAccess *access,
                                  SiphonReadView **out);
SiphonStatus siphon_read_view_cursor(const SiphonReadView *view, SiphonVolumeCursor *out);
/* 0 means up-to-date, 1 means consecutive, 2 requires resnapshot. */
SiphonStatus siphon_read_view_advance(const SiphonReadView *view, const SiphonVolumeCursor *from,
                                     uint32_t *out);

/*
 * Async point read using the originating engine. The key is copied before
 * submission returns. An OK completion with a null result means no row.
 * The callback and context remain owned by the caller through completion.
 */
SiphonStatus siphon_read_view_get(const SiphonEngine *engine, const SiphonReadView *view,
                                 const uint8_t *key, size_t key_len, uint64_t id,
                                 SiphonCallback callback, void *context);
/* A row's attachment list contains fixed 76-byte capability records, little endian. */
SiphonStatus siphon_read_view_row_blobs(const SiphonEngine *engine, const SiphonReadView *view,
                                       const uint8_t *key, size_t key_len, uint64_t id,
                                       SiphonCallback callback, void *context);
SiphonStatus siphon_read_view_blob(const SiphonEngine *engine, const SiphonReadView *view,
                                  const SiphonBlobRef *blob, uint64_t id,
                                  SiphonCallback callback, void *context);
void siphon_read_view_free(SiphonReadView *view);

typedef struct SiphonArchivePolicy {
    const uint8_t *prefix;
    size_t prefix_len;
    size_t stream_prefix_len;
    uint32_t hot_tail_keys;
    uint32_t segment_keys;
    uint32_t segment_max_bytes;
} SiphonArchivePolicy;

typedef struct SiphonScanRequest {
    const uint8_t *start;
    size_t start_len;
    const uint8_t *end;
    size_t end_len;
    const uint8_t *after;
    size_t after_len;
    uint32_t limit;
    uint32_t descending;
} SiphonScanRequest;

typedef struct SiphonByteSlice {
    const uint8_t *bytes;
    size_t len;
} SiphonByteSlice;

/*
 * Subscribes before taking the initial snapshot. Out is caller-owned.
 * A successful subscription shares the request-ID sequence, terminates
 * through siphon_watch_close or engine_close, and ends with WATCH_CLOSED.
 * Callback payloads start with a tag:
 * 0: cursor, u32 key count, u32 length-prefixed binary changed keys.
 * 1: current cursor (resnapshot required).
 * 2: volume ID, detached writer ID (inbox changed).
 * 3: volume ID (authenticated tombstone).
 * Cursor fields use their declaration order, little endian, no C padding.
 */
SiphonStatus siphon_volume_watch_open(const SiphonEngine *engine,
                                     const SiphonVolumeReadAccess *access,
                                     const SiphonArchivePolicy *archive, size_t archive_count,
                                     const SiphonByteSlice *prefixes, size_t prefix_count,
                                     const SiphonVolumeCursor *from, uint64_t id,
                                     SiphonCallback callback, void *context, SiphonReadView **out);

/* Binds the same archive policy table used for the volume's writes. */
SiphonStatus siphon_read_view_open_archived(const SiphonEngine *engine,
                                           const SiphonVolumeReadAccess *access,
                                           const SiphonArchivePolicy *policies,
                                           size_t count, SiphonReadView **out);
typedef void (*SiphonReadViewCompletion)(void *context, uint64_t id, SiphonStatus status, SiphonReadView *view);
/* Credentials and policies are copied before submission returns. The callback owns the view. */
SiphonStatus siphon_read_view_open_async(const SiphonEngine *engine,
                                        const SiphonVolumeReadAccess *access,
                                        const SiphonArchivePolicy *policies, size_t count,
                                        uint64_t id, SiphonReadViewCompletion callback, void *context);

/*
 * The point read and row attachment operations return COLD_SEGMENT_UNAVAILABLE
 * with the segment's 76-byte capability when its contents are offline.
 *
 * Scan inputs are copied on submission. Prefix scans use start as the prefix.
 * Range scans cover [start, end). A null after pointer omits continuation.
 * The result is a u32 row count, key/value pairs, a one-byte continuation
 * presence flag and optional key, and a one-byte cold-gap presence flag
 * and optional 76-byte blob reference. Keys and values are u32 length-prefixed.
 * All integers are little endian. Rows stop before the first unavailable segment.
 */
SiphonStatus siphon_read_view_scan_prefix(const SiphonEngine *engine, const SiphonReadView *view,
                                        const SiphonScanRequest *request, uint64_t id,
                                        SiphonCallback callback, void *context);
SiphonStatus siphon_read_view_scan_range(const SiphonEngine *engine, const SiphonReadView *view,
                                       const SiphonScanRequest *request, uint64_t id,
                                       SiphonCallback callback, void *context);

typedef struct SiphonLease {
    uint8_t volume[16];
    uint8_t holder[32];
    uint64_t epoch;
    uint64_t expires_ms;
    uint32_t expires_logical;
    uint32_t expires_node_id;
} SiphonLease;

struct SiphonBlobRef {
    uint8_t id[32];
    uint8_t key[32];
    uint32_t key_epoch;
    uint64_t size;
};

enum {
    SIPHON_PUT = 0,
    SIPHON_DELETE = 1,
    SIPHON_EXPECT_ABSENT = 2,
    SIPHON_EXPECT_HASH = 3,
    SIPHON_ACK_INBOX_HEAD = 4
};

typedef struct SiphonWriteOp {
    uint32_t tag;
    const uint8_t *key;
    size_t key_len;
    const uint8_t *value;
    size_t value_len;
    uint8_t expected_hash[32];
    const SiphonStagedBlob *const *staged;
    size_t staged_count;
    const SiphonBlobRef *existing;
    size_t existing_count;
} SiphonWriteOp;

/* Registration borrows the credentials and archive policy table until return. */
SiphonStatus siphon_volume_writer_open(const SiphonEngine *engine,
                                       const SiphonVolumeReadAccess *access,
                                       const uint8_t (*signer)[32],
                                       const SiphonArchivePolicy *policies, size_t count,
                                       SiphonVolumeWriter **out);
void siphon_volume_writer_free(SiphonVolumeWriter *writer);

/*
 * Async acquire (previous NULL) or renewal. On success the payload contains the
 * lease fields in declaration order, little endian, with no C padding. An
 * EPOCH_FENCED payload starts with 0 (unobserved), 1 followed by the u64 observed
 * epoch (no lease), or 2 followed by a lease (held).
 */
SiphonStatus siphon_volume_lease(const SiphonEngine *engine, const SiphonVolumeWriter *writer,
                                const SiphonLease *previous, uint64_t ttl_ms, uint64_t id,
                                SiphonCallback callback, void *context);
/* Reports the trusted physical u64, logical u32 and node u32. */
SiphonStatus siphon_volume_lease_time(const SiphonEngine *engine, const SiphonVolumeWriter *writer,
                                     const SiphonLease *lease, uint64_t id,
                                     SiphonCallback callback, void *context);

/*
 * Commit copies every input before returning and retains staged pins until
 * transaction processing completes. Expected may be null with VOLUME_OPERATIONS.
 * A completion owns its result bytes.
 * Success returns the cursor fields in declaration order, little endian with
 * no padding. HEAD_CONFLICT carries no bytes for an absent current ref, or
 * its 32-byte hash followed by u64 LE fencing epoch and sequence.
 * A precondition failure includes a one-byte kind and the failing binary key.
 * SIPHON_ACK_INBOX_HEAD uses the writer ID as its key and the head hash followed
 * by the batch digest as its value. It participates in the same canonical CAS.
 */
SiphonStatus siphon_volume_commit(const SiphonEngine *engine, const SiphonVolumeWriter *writer,
                                 const SiphonLease *lease, const SiphonVolumeCursor *expected,
                                 const SiphonWriteOp *ops, size_t count, uint64_t id,
                                 SiphonCallback callback, void *context);
SiphonStatus siphon_volume_tombstone(const SiphonEngine *engine, const SiphonVolumeWriter *writer,
                                    uint64_t id, SiphonCallback callback, void *context);

/* Seal one eligible segment under the live lease. Prefix names an archive
 * policy configured at writer open. No eligible rows yields no result bytes.
 * A successful seal returns the new cursor, without logical row deletes. */
SiphonStatus siphon_volume_archive_stream(const SiphonEngine *engine,
                                          const SiphonVolumeWriter *writer,
                                          const SiphonLease *lease,
                                          const SiphonByteSlice *policy_prefix,
                                          const SiphonByteSlice *stream,
                                          uint64_t id, SiphonCallback callback, void *context);

/* Synchronous staging returns an owned GC pin, releasable after quiescence. */
SiphonStatus siphon_volume_stage_blob(const SiphonVolumeWriter *writer, const uint8_t *data,
                                     size_t len, SiphonStagedBlob **out);
typedef void (*SiphonStageCompletion)(void *context, uint64_t id, SiphonStatus status, SiphonStagedBlob *blob);
/* Copies the bytes before returning. The callback takes ownership of the pin. */
SiphonStatus siphon_volume_stage_blob_async(const SiphonEngine *engine,
                                            const SiphonVolumeWriter *writer, const uint8_t *data,
                                            size_t len, uint64_t id, SiphonStageCompletion callback,
                                            void *context);
SiphonStatus siphon_staged_blob_ref(const SiphonStagedBlob *blob, SiphonBlobRef *out);
void siphon_staged_blob_free(SiphonStagedBlob *blob);

/*
 * An enqueue borrows a PUT with an empty key. Its value is a Postcard SDK
 * InboxEntry with an empty blob list; attachments come from the PUT tables.
 * The native writer checks sender, base volume and expiry before publishing.
 * GC_PUBLICATION_FENCED carries a u64 little-endian cutoff; rebase only after
 * native trusted time advances past it.
 */
SiphonStatus siphon_inbox_enqueue(const SiphonEngine *engine,
                                 const SiphonVolumeWriter *writer,
                                 const SiphonWriteOp *entry, uint64_t id,
                                 SiphonCallback callback, void *context);
SiphonStatus siphon_inbox_rebase(const SiphonEngine *engine,
                                const SiphonVolumeWriter *writer, uint64_t cutoff_ms,
                                uint64_t id, SiphonCallback callback, void *context);

/*
 * Both batch reads return a u32 count, then writer ID, head hash, batch digest,
 * u32 entry count and entries per batch. An entry is ID, u32 intent length,
 * intent, u32 attachment count and 76-byte blob references. Integers use
 * little endian. Peek requires the live writer lease; pending is read-only.
 */
SiphonStatus siphon_inbox_peek_heads(const SiphonEngine *engine,
                                    const SiphonVolumeWriter *writer, const SiphonLease *lease,
                                    uint32_t max_heads, uint64_t id,
                                    SiphonCallback callback, void *context);
SiphonStatus siphon_read_view_inbox_pending(const SiphonEngine *engine,
                                           const SiphonReadView *view, uint32_t max_heads,
                                           uint64_t id, SiphonCallback callback, void *context);

/*
 * Local administration requires a currently authorized writer with Admin
 * permission. GC always verifies every root in the pack; volume optionally
 * selects a required binding. Result: u64 removed entries and reclaimed bytes.
 */
SiphonStatus siphon_volume_gc(const SiphonEngine *engine, const SiphonVolumeWriter *auth,
                              const uint8_t (*volume)[16], uint64_t id,
                              SiphonCallback callback, void *context);
/* Five u64s: volumes, logical rows, attached blobs, staged pins, archive segments. */
SiphonStatus siphon_volume_metrics(const SiphonEngine *engine, const SiphonVolumeWriter *auth,
                                   uint64_t id, SiphonCallback callback, void *context);

/*
 * Backup paths, recovery keys, and trusted cursors are copied on submission.
 * Export requires authorization for every retained volume in the pack.
 * Restore retains an isolated archive without replacing live refs.
 * Both return u32 volume count, then cursor, u32 gap count and 76-byte gap
 * capabilities per volume. All result integers are little endian.
 */
SiphonStatus siphon_volume_export_backup(const SiphonEngine *engine,
                                         const SiphonVolumeWriter *auth, const char *path,
                                         const uint8_t (*key)[32], uint32_t allow_incomplete,
                                         uint64_t id, SiphonCallback callback, void *context);
SiphonStatus siphon_volume_restore_backup(const SiphonEngine *engine,
                                          const SiphonVolumeWriter *auth, const char *path,
                                          const uint8_t (*key)[32],
                                          const SiphonVolumeCursor *trusted, size_t count,
                                          uint64_t id, SiphonCallback callback, void *context);
/* Opens an independent, read-only engine for the last verified restore. It
 * accepts normal scoped read credentials and uses the usual close/free API. */
SiphonStatus siphon_engine_open_restored(const SiphonEngine *engine, SiphonEngine **out);

/*
 * The authenticated host transport owns actual connections and scope admission.
 * The controller runs on the engine worker and must not wait on this engine.
 * Configure applies the peer set atomically. Status returns authenticated peers.
 * Bind adopts the context on success and releases it before quiescence.
 */
typedef struct SiphonSyncController {
    void *context;
    SiphonStatus (*configure)(void *context, const uint8_t (*peers)[32], size_t count);
    SiphonStatus (*status)(void *context, uint8_t (*out)[32], size_t capacity, size_t *count);
    void (*release)(void *context);
} SiphonSyncController;

SiphonStatus siphon_engine_bind_sync(const SiphonEngine *engine, const SiphonSyncController *controller);
SiphonStatus siphon_volume_configure_sync(const SiphonEngine *engine,
                                         const SiphonVolumeWriter *auth,
                                         const uint8_t (*peers)[32], size_t count,
                                         uint64_t id, SiphonCallback callback, void *context);
/* Result: u32 count, then 32 bytes per connected peer. */
SiphonStatus siphon_volume_sync_status(const SiphonEngine *engine,
                                      const SiphonVolumeWriter *auth, uint64_t id,
                                      SiphonCallback callback, void *context);

/* Pulls a canonical ref into a local replica pack using a read-only roster
 * identity. The exchange authenticates the Hub and bounds its round trip.
 * Call the reply sink once, synchronously inside exchange. After successful
 * submission, native owns the transport context and calls release exactly
 * once. Exchange must never wait on this engine. */
typedef SiphonStatus (*SiphonHubReply)(void *sink, const uint8_t *bytes, size_t len);
typedef struct SiphonHubTransport {
    void *context;
    SiphonStatus (*exchange)(void *context, const uint8_t *request, size_t request_len,
                             SiphonHubReply respond, void *sink);
    void (*release)(void *context);
} SiphonHubTransport;
SiphonStatus siphon_volume_replica_pull(const SiphonEngine *engine,
                                        const SiphonVolumeReadAccess *access,
                                        const uint8_t (*signer)[32],
                                        const SiphonHubTransport *transport,
                                        uint64_t id, SiphonCallback callback, void *context);

/* A Hub writer publishes through authenticated Hub CAS. On success it adopts
 * the transport context until the last native reference releases it. The
 * exchange can run synchronously during open. Use separate packs for distinct
 * device identities in the same Hub scope. */
SiphonStatus siphon_volume_hub_writer_open(const SiphonEngine *engine,
                                           const SiphonVolumeReadAccess *access,
                                           const uint8_t (*signer)[32],
                                           const SiphonArchivePolicy *policies, size_t count,
                                           const SiphonHubTransport *transport,
                                           SiphonVolumeWriter **out);
SiphonStatus siphon_volume_hub_publish_roster(const SiphonEngine *engine,
                                             const SiphonVolumeWriter *writer,
                                             const uint8_t *roster, size_t len,
                                             uint64_t id, SiphonCallback callback, void *context);
SiphonStatus siphon_volume_hub_prepare_gc(const SiphonEngine *engine,
                                         const SiphonVolumeWriter *writer,
                                         uint64_t id, SiphonCallback callback, void *context);

SiphonStatus siphon_volume_hub_refresh(const SiphonEngine *engine,
                                      const SiphonVolumeWriter *writer,
                                      uint64_t id, SiphonCallback callback, void *context);

const uint8_t *siphon_bytes_data(const SiphonBytes *bytes, size_t *length);
void siphon_bytes_free(SiphonBytes *bytes);

#ifdef __cplusplus
}
#endif

#endif
