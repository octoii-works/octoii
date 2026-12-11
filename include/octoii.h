#ifndef OCTOII_H
#define OCTOII_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define OCTOII_ABI_VERSION 1u

typedef struct OctoiiClient OctoiiClient;
typedef struct OctoiiNode OctoiiNode;
typedef struct OctoiiSession OctoiiSession;
typedef struct OctoiiTerminal OctoiiTerminal;
typedef struct OctoiiEventStream OctoiiEventStream;

typedef enum OctoiiStatus {
    OCTOII_OK = 0,
    /* RFC-0002 canonical 9 kernel error codes */
    OCTOII_EPERM = 1,
    OCTOII_ENOENT = 2,
    OCTOII_EEXIST = 3,
    OCTOII_EBUSY = 4,
    OCTOII_EDEADLK = 5,
    OCTOII_ENOSPC = 6,
    OCTOII_ETIMEDOUT = 7,
    OCTOII_EREV_CONFLICT = 8,
    OCTOII_EINTERNAL = 9,
    /* Client / FFI boundary errors */
    OCTOII_INVALID_ARGUMENT = 10,
    OCTOII_CONNECT_FAILED = 11,
    OCTOII_CLOSED = 12,
    OCTOII_HANDSHAKE_REJECTED = 13,
    OCTOII_PROTOCOL_ERROR = 14,
    OCTOII_OUT_OF_MEMORY = 15,
} OctoiiStatus;

/* -------------------------------------------------------------------------
 * Version, Diagnostics & Memory Ownership
 * ------------------------------------------------------------------------- */

uint32_t octoii_abi_version(void);

/* Returns a static NUL-terminated version string. Caller MUST NOT free it. */
const char *octoii_version(void);

/* Copies the thread-local last error message into a caller-owned NUL-terminated buffer.
 * Free with octoii_string_free(). Sets *out_ptr = NULL when no error is recorded. */
void octoii_last_error(char **out_ptr, size_t *out_len);

/* Releases binary buffers allocated by octoii_* APIs. Safe to call with NULL. */
void octoii_bytes_free(uint8_t *ptr, size_t len);

/* Releases NUL-terminated UTF-8 strings allocated by octoii_* APIs. Safe to call with NULL. */
void octoii_string_free(char *ptr);

/* -------------------------------------------------------------------------
 * 1. OctoiiClient (Connection Lifecycle, Discovery & Handle Factories)
 * ------------------------------------------------------------------------- */

OctoiiStatus octoii_client_connect_unix(
    const char *socket_path,
    const char *client_name_or_null,
    OctoiiClient **out_client
);

/* Connects over E2EE QUIC (`octoii-tunnel`).
 * - client_seed_32: required 32-byte Ed25519 signing seed (must match leaf grant subject).
 * - peer_addr_json: serialized PeerAddr JSON string.
 * - grant_chain_cbor: canonical CBOR array of SignedGrant entries. */
OctoiiStatus octoii_client_connect_quic(
    const uint8_t *client_seed_32,
    const char *peer_addr_json,
    const uint8_t *grant_chain_cbor,
    size_t grant_chain_cbor_len,
    const char *client_name_or_null,
    uint8_t enable_ice,
    OctoiiClient **out_client
);

void octoii_client_close(OctoiiClient *client);
void octoii_client_free(OctoiiClient *client);

OctoiiStatus octoii_client_ping(
    OctoiiClient *client,
    uint64_t timeout_ms,
    uint64_t *out_rtt_ms
);

OctoiiStatus octoii_client_open_node(
    OctoiiClient *client,
    OctoiiNode **out_node
);

/* Creates a new Session on the connected node.
 * - title_or_null: optional UTF-8 session title.
 * - cwd: absolute working directory path (also mounted rw when mounts_json_or_null is NULL).
 * - mounts_json_or_null: optional JSON array of `{"path":"...","mode":"ro"|"rw"}`.
 * - out_session: optional caller-owned OctoiiSession handle.
 * - out_session_json: optional caller-owned JSON string (free with octoii_string_free). */
OctoiiStatus octoii_client_create_session(
    OctoiiClient *client,
    const char *title_or_null,
    const char *cwd,
    const char *mounts_json_or_null,
    OctoiiSession **out_session,
    char **out_session_json
);

OctoiiStatus octoii_client_open_session(
    OctoiiClient *client,
    const char *session_id_hex,
    OctoiiSession **out_session
);

OctoiiStatus octoii_client_list_sessions_json(
    OctoiiClient *client,
    uint8_t include_archived,
    uint8_t include_deleted,
    char **out_json
);

OctoiiStatus octoii_client_open_terminal(
    OctoiiClient *client,
    const char *proc_id_hex,
    uint64_t instance_gen,
    OctoiiTerminal **out_terminal
);

OctoiiStatus octoii_client_watch_events(
    OctoiiClient *client,
    uint64_t after_seq,
    const char *session_id_hex_or_null,
    OctoiiEventStream **out_stream
);

/* -------------------------------------------------------------------------
 * 2. OctoiiNode (Node Info, Telemetry, Sync, Revocation & Global Asks)
 * ------------------------------------------------------------------------- */

OctoiiStatus octoii_node_info_json(OctoiiNode *node, char **out_json);
OctoiiStatus octoii_node_metrics_json(OctoiiNode *node, char **out_json);

OctoiiStatus octoii_node_sync_status_json(
    OctoiiNode *node,
    const char *session_id_hex_or_null,
    char **out_json
);

OctoiiStatus octoii_node_sync_json(
    OctoiiNode *node,
    const char *peer_node_id_hex_or_null,
    const char *session_id_hex_or_null,
    char **out_json
);

OctoiiStatus octoii_node_revoke_grant(
    OctoiiNode *node,
    const char *grant_id_hex,
    const char *reason_or_null
);

OctoiiStatus octoii_node_revoke_actor(
    OctoiiNode *node,
    const char *actor_id_hex,
    const char *reason_or_null
);

OctoiiStatus octoii_node_list_asks_json(
    OctoiiNode *node,
    const char *session_id_hex_or_null,
    uint8_t pending_only,
    char **out_json
);

void octoii_node_free(OctoiiNode *node);

/* -------------------------------------------------------------------------
 * 3. OctoiiSession (CAS Layout/Metadata, FsRead, Procs, Queue, Asks, Artifacts)
 * ------------------------------------------------------------------------- */

OctoiiStatus octoii_session_get_json(OctoiiSession *session, char **out_json);

OctoiiStatus octoii_session_update_status_json(
    OctoiiSession *session,
    const char *status,
    uint64_t expected_rev,
    uint8_t has_expected_rev,
    char **out_json
);

OctoiiStatus octoii_session_update_metadata_json(
    OctoiiSession *session,
    uint64_t expected_rev,
    const char *title_or_null,
    const uint8_t *metadata_or_null,
    size_t metadata_len,
    char **out_json
);

OctoiiStatus octoii_session_delete(
    OctoiiSession *session,
    uint64_t expected_rev,
    uint8_t has_expected_rev
);

OctoiiStatus octoii_session_fs_read(
    OctoiiSession *session,
    const char *rel_path,
    uint64_t offset,
    uint32_t max_bytes,
    uint8_t **out_bytes,
    size_t *out_bytes_len,
    char **out_meta_json
);

/* Spawns a process inside the session.
 * - args_json_or_null: optional JSON array of string arguments.
 * - io_mode_or_null: "pty" (default) or "pipe". */
OctoiiStatus octoii_session_spawn_proc_json(
    OctoiiSession *session,
    const char *program,
    const char *args_json_or_null,
    const char *io_mode_or_null,
    uint16_t cols,
    uint16_t rows,
    char **out_json
);

OctoiiStatus octoii_session_list_procs_json(
    OctoiiSession *session,
    uint8_t include_exited,
    char **out_json
);

OctoiiStatus octoii_session_queue_send_json(
    OctoiiSession *session,
    const char *target_proc_hex_or_null,
    uint64_t target_gen,
    const char *text,
    const char *mode_or_null,
    char **out_json
);

OctoiiStatus octoii_session_reply_ask_json(
    OctoiiSession *session,
    const char *ask_id_hex,
    const char *expected_digest_hex,
    const char *answer,
    char **out_json
);

OctoiiStatus octoii_session_artifact_put(
    OctoiiSession *session,
    const char *mime,
    const char *name_or_null,
    const uint8_t *data,
    size_t data_len,
    char **out_meta_json
);

OctoiiStatus octoii_session_artifact_get(
    OctoiiSession *session,
    const char *hash_hex,
    uint8_t **out_bytes,
    size_t *out_bytes_len,
    char **out_meta_json
);

void octoii_session_free(OctoiiSession *session);

/* -------------------------------------------------------------------------
 * 4. OctoiiTerminal (120Hz Binary Hot-Path Streaming, Size Owner, Grep, Signals)
 * ------------------------------------------------------------------------- */

/* All callbacks fire on a dedicated background pump thread (never on caller's UI thread).
 * Borrowed byte/string pointers are valid only for the duration of the callback invocation. */
typedef struct OctoiiTerminalCallbacks {
    void *ctx;
    void (*on_output)(void *ctx, const uint8_t *bytes, size_t len, uint64_t seq);
    void (*on_osc)(
        void *ctx,
        const char *kind,
        size_t kind_len,
        const char *payload_json,
        size_t payload_len,
        uint64_t seq
    );
    void (*on_size_owner)(void *ctx, const char *snapshot_json, size_t snapshot_len);
    void (*on_exit)(
        void *ctx,
        uint8_t has_code,
        int32_t code,
        const char *reason,
        size_t reason_len
    );
} OctoiiTerminalCallbacks;

/* Attaches to the PTY, returns the decoded initial viewport checkpoint bytes directly,
 * and starts pumping live events into `callbacks` (if non-NULL) until detach/free. */
OctoiiStatus octoii_terminal_attach(
    OctoiiTerminal *terminal,
    uint8_t writable,
    uint16_t initial_cols,
    uint16_t initial_rows,
    const OctoiiTerminalCallbacks *callbacks_or_null,
    uint8_t **out_checkpoint_bytes,
    size_t *out_checkpoint_len,
    char **out_attach_meta_json
);

OctoiiStatus octoii_terminal_send_bytes(
    OctoiiTerminal *terminal,
    const uint8_t *bytes,
    size_t len,
    const char *expected_prompt_id_or_null
);

OctoiiStatus octoii_terminal_claim_size(
    OctoiiTerminal *terminal,
    uint8_t take,
    uint16_t cols,
    uint16_t rows,
    char **out_snapshot_json
);

OctoiiStatus octoii_terminal_release_size(
    OctoiiTerminal *terminal,
    char **out_snapshot_json
);

OctoiiStatus octoii_terminal_fetch_history(
    OctoiiTerminal *terminal,
    uint64_t offset_from_bottom,
    uint32_t page_lines,
    uint8_t **out_bytes,
    size_t *out_bytes_len,
    char **out_meta_json
);

OctoiiStatus octoii_terminal_read_json(
    OctoiiTerminal *terminal,
    uint8_t include_history_tail,
    uint32_t history_lines,
    char **out_json
);

OctoiiStatus octoii_terminal_grep_json(
    OctoiiTerminal *terminal,
    const char *pattern,
    uint8_t is_regex,
    uint8_t case_insensitive,
    uint32_t context_lines,
    uint32_t max_matches,
    char **out_json
);

OctoiiStatus octoii_terminal_pause(OctoiiTerminal *terminal);
OctoiiStatus octoii_terminal_resume(OctoiiTerminal *terminal);

OctoiiStatus octoii_terminal_stop(
    OctoiiTerminal *terminal,
    const char *signal_or_null,
    uint8_t cascade
);

OctoiiStatus octoii_terminal_detach(OctoiiTerminal *terminal);
void octoii_terminal_free(OctoiiTerminal *terminal);

/* -------------------------------------------------------------------------
 * 5. OctoiiEventStream (Global / Per-Session Monotonic Kernel Event Subscription)
 * ------------------------------------------------------------------------- */

/* Blocks up to `timeout_ms` (0 = non-blocking poll, UINT64_MAX = wait indefinitely).
 * On EOF/closed stream, returns OCTOII_OK with *out_has_event = 0 and *out_event_json = NULL. */
OctoiiStatus octoii_event_stream_next_json(
    OctoiiEventStream *stream,
    uint64_t timeout_ms,
    uint8_t *out_has_event,
    char **out_event_json
);

OctoiiStatus octoii_event_stream_unwatch(OctoiiEventStream *stream);
void octoii_event_stream_free(OctoiiEventStream *stream);

#ifdef __cplusplus
}
#endif

#endif /* OCTOII_H */
