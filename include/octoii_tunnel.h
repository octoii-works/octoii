#ifndef OCTOII_TUNNEL_H
#define OCTOII_TUNNEL_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef enum OctoiiTunnelStatus {
    OCTOII_TUNNEL_OK = 0,
    OCTOII_TUNNEL_INVALID_ARG = 1,
    OCTOII_TUNNEL_BIND_FAILED = 2,
    OCTOII_TUNNEL_CONNECT_FAILED = 3,
    OCTOII_TUNNEL_SESSION_ERROR = 4,
    OCTOII_TUNNEL_FRAME_ERROR = 5,
    OCTOII_TUNNEL_EOF = 6,
    OCTOII_TUNNEL_TIMEOUT = 7,
    OCTOII_TUNNEL_CLOSED = 8,
    OCTOII_TUNNEL_INTERNAL = 9
} OctoiiTunnelStatus;

typedef enum OctoiiStreamPriority {
    OCTOII_STREAM_PRIORITY_URGENT = 0,
    OCTOII_STREAM_PRIORITY_INTERACTIVE = 1,
    OCTOII_STREAM_PRIORITY_BULK = 2
} OctoiiStreamPriority;

typedef struct OctoiiTunnel OctoiiTunnel;
typedef struct OctoiiTunnelSession OctoiiTunnelSession;
typedef struct OctoiiFramedStream OctoiiFramedStream;

/*
 * Connection-level admission callback.
 * Must be thread-safe; invoked on the tunnel's background runtime threads.
 * Return true to allow the authenticated peer, false to deny with UNAUTHORIZED_CODE.
 */
typedef bool (*OctoiiAdmitFn)(
    const uint8_t peer_id[32],
    const uint8_t *alpn,
    size_t alpn_len,
    void *ctx
);

typedef struct OctoiiTunnelConfig {
    /* Optional 32-byte Ed25519 secret seed. If NULL, a fresh keypair is generated. */
    const uint8_t *secret_seed;
    /* Optional server ALPN bytes. If alpn != NULL && alpn_len > 0, incoming sessions are accepted. */
    const uint8_t *alpn;
    size_t alpn_len;
    /* Whether to enable ICE hole-punching (false disables ICE for loopback/direct testing). */
    bool enable_ice;
    /* Optional admission policy callback (NULL = AllowAll). */
    OctoiiAdmitFn admit_cb;
    void *admit_ctx;
} OctoiiTunnelConfig;

OctoiiTunnelStatus octoii_tunnel_bind(
    const OctoiiTunnelConfig *cfg,
    OctoiiTunnel **out_tunnel
);

OctoiiTunnelStatus octoii_tunnel_peer_id(
    const OctoiiTunnel *tunnel,
    uint8_t out_peer_id[32]
);

OctoiiTunnelStatus octoii_tunnel_addr_json(
    const OctoiiTunnel *tunnel,
    uint8_t **out_ptr,
    size_t *out_len
);

OctoiiTunnelStatus octoii_tunnel_connect(
    const OctoiiTunnel *tunnel,
    const uint8_t *peer_addr_json,
    size_t peer_addr_json_len,
    const uint8_t *alpn,
    size_t alpn_len,
    OctoiiTunnelSession **out_session
);

/*
 * Accept the next incoming authenticated session.
 * timeout_ms == 0 waits indefinitely until a session arrives or the tunnel closes.
 */
OctoiiTunnelStatus octoii_tunnel_accept_session(
    const OctoiiTunnel *tunnel,
    uint64_t timeout_ms,
    OctoiiTunnelSession **out_session
);

OctoiiTunnelStatus octoii_tunnel_disconnect_peer(
    const OctoiiTunnel *tunnel,
    const uint8_t peer_id[32]
);

void octoii_tunnel_close(OctoiiTunnel *tunnel);
void octoii_tunnel_free(OctoiiTunnel *tunnel);

OctoiiTunnelStatus octoii_tunnel_session_peer_id(
    const OctoiiTunnelSession *session,
    uint8_t out_peer_id[32]
);

OctoiiTunnelStatus octoii_tunnel_session_open_stream(
    const OctoiiTunnelSession *session,
    uint32_t priority,
    size_t max_frame_len,
    OctoiiFramedStream **out_stream
);

OctoiiTunnelStatus octoii_tunnel_session_accept_stream(
    const OctoiiTunnelSession *session,
    size_t max_frame_len,
    OctoiiFramedStream **out_stream
);

void octoii_tunnel_session_close(
    const OctoiiTunnelSession *session,
    uint32_t code,
    const uint8_t *reason,
    size_t reason_len
);

void octoii_tunnel_session_free(OctoiiTunnelSession *session);

OctoiiTunnelStatus octoii_tunnel_stream_send(
    OctoiiFramedStream *stream,
    const uint8_t *data,
    size_t len
);

OctoiiTunnelStatus octoii_tunnel_stream_recv(
    OctoiiFramedStream *stream,
    uint8_t **out_ptr,
    size_t *out_len
);

OctoiiTunnelStatus octoii_tunnel_stream_finish(OctoiiFramedStream *stream);
void octoii_tunnel_stream_free(OctoiiFramedStream *stream);

void octoii_tunnel_bytes_free(uint8_t *ptr, size_t len);

/*
 * Copies the last error message on the calling thread into a newly allocated buffer.
 * Free with octoii_tunnel_bytes_free(*out_ptr, *out_len).
 */
void octoii_tunnel_last_error(uint8_t **out_ptr, size_t *out_len);

#ifdef __cplusplus
}
#endif

#endif /* OCTOII_TUNNEL_H */
