//! Octoii C ABI exports (`include/octoii.h`, `OCTOII_ABI_VERSION = 1`).

const std = @import("std");
pub const ffi = @import("ffi.zig");

pub const ABI_VERSION = ffi.ABI_VERSION;
pub const OctoiiStatus = ffi.OctoiiStatus;
pub const OctoiiClient = ffi.OctoiiClient;
pub const OctoiiNode = ffi.OctoiiNode;
pub const OctoiiSession = ffi.OctoiiSession;
pub const OctoiiTerminal = ffi.OctoiiTerminal;
pub const OctoiiEventStream = ffi.OctoiiEventStream;
pub const OctoiiTerminalCallbacks = ffi.OctoiiTerminalCallbacks;

/// Referenced from `src/root.zig` at comptime to ensure static library archives
/// (`liboctoii.a`) emit every `export fn octoii_*` symbol declared in `include/octoii.h`.
pub fn exportAll() void {
    comptime {
        _ = &.{
            ffi.octoii_abi_version,
            ffi.octoii_version,
            ffi.octoii_last_error,
            ffi.octoii_bytes_free,
            ffi.octoii_string_free,

            ffi.octoii_client_connect_unix,
            ffi.octoii_client_connect_quic,
            ffi.octoii_client_close,
            ffi.octoii_client_free,
            ffi.octoii_client_ping,
            ffi.octoii_client_open_node,
            ffi.octoii_client_create_session,
            ffi.octoii_client_open_session,
            ffi.octoii_client_list_sessions_json,
            ffi.octoii_client_open_terminal,
            ffi.octoii_client_watch_events,

            ffi.octoii_node_info_json,
            ffi.octoii_node_metrics_json,
            ffi.octoii_node_sync_status_json,
            ffi.octoii_node_sync_json,
            ffi.octoii_node_revoke_grant,
            ffi.octoii_node_revoke_actor,
            ffi.octoii_node_list_asks_json,
            ffi.octoii_node_free,

            ffi.octoii_session_get_json,
            ffi.octoii_session_update_status_json,
            ffi.octoii_session_update_metadata_json,
            ffi.octoii_session_delete,
            ffi.octoii_session_fs_read,
            ffi.octoii_session_spawn_proc_json,
            ffi.octoii_session_list_procs_json,
            ffi.octoii_session_queue_send_json,
            ffi.octoii_session_reply_ask_json,
            ffi.octoii_session_artifact_put,
            ffi.octoii_session_artifact_get,
            ffi.octoii_session_free,

            ffi.octoii_terminal_attach,
            ffi.octoii_terminal_send_bytes,
            ffi.octoii_terminal_claim_size,
            ffi.octoii_terminal_release_size,
            ffi.octoii_terminal_fetch_history,
            ffi.octoii_terminal_read_json,
            ffi.octoii_terminal_grep_json,
            ffi.octoii_terminal_pause,
            ffi.octoii_terminal_resume,
            ffi.octoii_terminal_stop,
            ffi.octoii_terminal_detach,
            ffi.octoii_terminal_free,

            ffi.octoii_event_stream_next_json,
            ffi.octoii_event_stream_unwatch,
            ffi.octoii_event_stream_free,
        };
    }
}

test {
    std.testing.refAllDecls(@This());
    std.testing.refAllDecls(ffi);
}
