//! RFC-0002 & RFC-0005: `octoii/v1` microkernel RPC call & reply vocabulary.
//!
//! Pure deterministic value definitions using `cbor.serde.Bytes` for opaque binary
//! payloads and strongly typed `core` / `stream` primitives everywhere else.

const std = @import("std");
const cbor = @import("../cbor/cbor.zig");
const core = @import("../core/root.zig");
const stream = @import("../stream/root.zig");

pub const Bytes = cbor.serde.Bytes;

pub const TunnelPathKind = enum(u8) {
    direct = 0,
    ice = 1,
    relay = 2,
};

pub const HostProcSummary = struct {
    pid: u32,
    name: []const u8,
    rss_bytes: u64,
    cpu_permille: u32,
};

pub const NodeInfo = struct {
    node_id: core.NodeId,
    name: []const u8,
    version: []const u8,
    platform: []const u8,
    arch: []const u8,
    started_ms: u64,
    capabilities: core.Caps,
};

pub const NodeMetrics = struct {
    cpu_permille: u32,
    ram_used_bytes: u64,
    ram_total_bytes: u64,
    swap_used_bytes: u64 = 0,
    swap_total_bytes: u64 = 0,
    disk_free_bytes: u64,
    disk_total_bytes: u64,
    pressure_disk: core.PressureLevel = .normal,
    pressure_memory: core.PressureLevel = .normal,
    pressure_cpu_io: core.PressureLevel = .normal,
    tunnel_path: TunnelPathKind = .direct,
    tunnel_rtt_ms: ?u32 = null,
    top_procs: []const core.ProcResourceUsage = &.{},
    top_host_procs: []const HostProcSummary = &.{},
    collected_ms: u64,
};

pub const PeerSyncState = struct {
    peer: core.NodeId,
    last_synced_seq: u64,
    last_sync_ms: ?u64 = null,
    pending_events: u64 = 0,
    conflict_count: u64 = 0,
};

pub const NodeSyncStatus = struct {
    local_node: core.NodeId,
    latest_seq: u64,
    peers: []const PeerSyncState = &.{},
};

pub const EnvVar = struct {
    key: []const u8,
    value: []const u8,
};

pub const SpawnProcRequest = struct {
    session_id: core.SessionId,
    node_id: ?core.NodeId = null,
    io: core.ProcIo = .pty,
    program: []const u8,
    args: []const []const u8 = &.{},
    fs_scope: ?core.FsScope = null,
    net_scope: core.NetScope = .full,
    access_mode: core.AccessMode = .auto,
    secret_refs: []const core.SecretRef = &.{},
    parent_exit_policy: core.ParentExitPolicy = .cascade_stop,
    pty_size: ?core.PtySize = null,
    env: []const EnvVar = &.{},
    spawned_by: ?core.ProcId = null,
    label: ?[]const u8 = null,
};

pub const ProcLifecycle = union(enum) {
    starting,
    running,
    exited: struct {
        code: ?i32 = null,
        reason: core.ExitReason,
    },
    lost,
};

pub const ProcView = struct {
    instance: core.ProcInstance,
    session_id: core.SessionId,
    io: core.ProcIo,
    program: []const u8,
    lifecycle: ProcLifecycle,
    activity: core.ProcActivity,
    created_ms: u64,
    exited_ms: ?u64 = null,
    size_owner: ?core.SizeOwnerSnapshot = null,
};

pub const FileSlice = struct {
    path: []const u8,
    offset: u64,
    total_bytes: u64,
    eof: bool,
    data: Bytes,
};

pub const ProcWaitReply = struct {
    target: core.ProcInstance,
    timed_out: bool,
    code: ?i32 = null,
    reason: ?core.ExitReason = null,
};

pub const ProcGrepReply = struct {
    target: core.ProcInstance,
    total_matches: u64,
    matches: []const core.GrepMatch,
};

pub const PipeStream = enum(u8) {
    stdout = 0,
    stderr = 1,
};

pub const PipeChunk = struct {
    target: core.ProcInstance,
    stream: PipeStream,
    data: Bytes,
    eof: bool,
};

pub const TerminalAttached = struct {
    attachment_id: core.TerminalAttachmentId,
    checkpoint: stream.ViewportCheckpoint,
    size_owner: core.SizeOwnerSnapshot,
};

pub const EventSubscription = struct {
    sub_id: core.EventSubId,
    start_seq: u64,
};

pub const RevokeTarget = union(enum) {
    grant_id: core.GrantId,
    actor_id: core.ActorId,
};

pub const RevocationEntry = struct {
    target: RevokeTarget,
    revoked_ms: u64,
    reason: ?[]const u8 = null,
};

pub const HttpMethod = enum(u8) {
    get = 0,
    post = 1,
    put = 2,
    patch = 3,
    delete = 4,
    head = 5,
};

pub const HttpHeader = struct {
    name: []const u8,
    value: []const u8,
};

pub const VaultProxyRequest = struct {
    session_id: core.SessionId,
    secret_ref: core.SecretRef,
    method: HttpMethod = .post,
    url: []const u8,
    headers: []const HttpHeader = &.{},
    body: ?Bytes = null,
    allow_private: bool = false,
    timeout_ms: u32 = 30_000,
};

pub const VaultProxyReply = struct {
    status_code: u16,
    headers: []const HttpHeader = &.{},
    body: Bytes,
};

pub const RpcCall = union(enum) {
    // node.*
    node_info: struct {},
    node_metrics: struct {},
    node_sync_status: struct {
        session_id: ?core.SessionId = null,
    },
    node_sync: struct {
        peer: ?core.NodeId = null,
        session_id: ?core.SessionId = null,
    },

    // session.*
    session_create: struct {
        home_node: ?core.NodeId = null,
        title: []const u8 = "",
        tags: []const []const u8 = &.{},
        fs_scope: core.FsScope = .{},
        metadata: Bytes = .empty,
    },
    session_get: struct {
        session_id: core.SessionId,
    },
    session_list: struct {
        include_archived: bool = false,
        include_deleted: bool = false,
    },
    session_update_status: struct {
        session_id: core.SessionId,
        status: core.SessionStatus,
        expected_rev: ?u64 = null,
    },
    session_update_metadata: struct {
        session_id: core.SessionId,
        expected_rev: u64,
        title: ?[]const u8 = null,
        tags: ?[]const []const u8 = null,
        metadata: ?Bytes = null,
    },
    session_update_fs_scope: struct {
        session_id: core.SessionId,
        expected_rev: u64,
        fs_scope: core.FsScope,
    },
    session_delete: struct {
        session_id: core.SessionId,
        expected_rev: ?u64 = null,
    },

    // fs.*
    fs_read: struct {
        session_id: core.SessionId,
        path: []const u8,
        offset: u64 = 0,
        max_bytes: u32 = 64 * 1024,
    },

    // proc.*
    proc_spawn: SpawnProcRequest,
    proc_get: struct {
        target: core.ProcInstance,
    },
    proc_list: struct {
        session_id: ?core.SessionId = null,
        include_exited: bool = false,
    },
    proc_stop: struct {
        target: core.ProcInstance,
        signal: core.StopSignal = .terminate,
        cascade: bool = true,
    },
    proc_pause: struct {
        target: core.ProcInstance,
        cascade: bool = true,
    },
    proc_resume: struct {
        target: core.ProcInstance,
        cascade: bool = true,
    },
    proc_wait: struct {
        target: core.ProcInstance,
        timeout_ms: ?u64 = null,
    },
    proc_read: struct {
        target: core.ProcInstance,
        include_history_tail: bool = false,
        history_lines: u32 = 0,
    },
    proc_grep: struct {
        target: core.ProcInstance,
        query: core.GrepQuery,
    },
    proc_pipe_write: struct {
        target: core.ProcInstance,
        data: Bytes,
        close_stdin: bool = false,
    },
    proc_pipe_read: struct {
        target: core.ProcInstance,
        stream: PipeStream = .stdout,
        max_bytes: u32 = 64 * 1024,
        timeout_ms: ?u64 = null,
    },

    // terminal.*
    terminal_attach: struct {
        target: core.ProcInstance,
        role: core.TerminalRole = .controller,
        initial_size: ?core.PtySize = null,
    },
    terminal_detach: struct {
        attachment_id: core.TerminalAttachmentId,
    },
    terminal_send_bytes: struct {
        attachment_id: core.TerminalAttachmentId,
        bytes: Bytes,
        expected_prompt_id: ?[]const u8 = null,
    },
    terminal_claim_size: struct {
        attachment_id: core.TerminalAttachmentId,
        mode: core.SizeClaimMode = .request,
        size: core.PtySize,
    },
    terminal_release_size: struct {
        attachment_id: core.TerminalAttachmentId,
    },
    terminal_fetch_history: struct {
        attachment_id: core.TerminalAttachmentId,
        offset_from_bottom: u64 = 0,
        page_lines: u32 = 200,
    },

    // queue.*
    queue_send: struct {
        session_id: core.SessionId,
        target: ?core.ProcInstance = null,
        text: []const u8,
        mode: core.DeliveryMode = .enqueue,
        attribute_sender: bool = true,
        wait: bool = false,
    },
    queue_list: struct {
        session_id: core.SessionId,
        target: ?core.ProcInstance = null,
        status: ?core.QueueItemStatus = null,
    },
    queue_cancel: struct {
        session_id: core.SessionId,
        item_id: core.QueueItemId,
    },

    // ask.*
    ask_open: struct {
        request: core.AskRequest,
    },
    ask_reply: struct {
        ask_id: core.AskId,
        expected_digest: [32]u8,
        answer: []const u8,
    },
    ask_cancel: struct {
        ask_id: core.AskId,
        reason: ?[]const u8 = null,
    },
    ask_list: struct {
        session_id: ?core.SessionId = null,
        status: ?core.AskStatus = null,
    },

    // artifact.*
    artifact_put: struct {
        session_id: core.SessionId,
        mime: []const u8,
        name: ?[]const u8 = null,
        data: Bytes,
    },
    artifact_get: struct {
        session_id: core.SessionId,
        hash_hex: []const u8,
    },
    artifact_stat: struct {
        session_id: core.SessionId,
        hash_hex: []const u8,
    },
    artifact_list: struct {
        session_id: core.SessionId,
    },

    // events.*
    events_watch: struct {
        after_seq: u64 = 0,
        session_id: ?core.SessionId = null,
    },
    events_unwatch: struct {
        sub_id: core.EventSubId,
    },

    // grant.*
    grant_revoke: struct {
        target: RevokeTarget,
        reason: ?[]const u8 = null,
    },
    grant_list_revocations: struct {},

    // vault.*
    vault_proxy_request: VaultProxyRequest,
};

pub const RpcReply = union(enum) {
    ok,
    node_info: NodeInfo,
    node_metrics: NodeMetrics,
    node_sync_status: NodeSyncStatus,
    session: core.Session,
    session_list: []const core.Session,
    fs_slice: FileSlice,
    proc_spawned: core.ProcInstance,
    proc: ProcView,
    proc_list: []const ProcView,
    proc_wait: ProcWaitReply,
    proc_read: core.ProcReadSnapshot,
    proc_grep: ProcGrepReply,
    proc_pipe_written: u64,
    proc_pipe_chunk: PipeChunk,
    terminal_attach: TerminalAttached,
    terminal_size_owner: core.SizeOwnerSnapshot,
    terminal_history: stream.HistoryPage,
    queue_item: core.QueueItem,
    queue_list: []const core.QueueItem,
    ask_record: core.AskRecord,
    ask_list: []const core.AskRecord,
    artifact_meta: core.ArtifactMeta,
    artifact_blob: core.ArtifactBlob,
    artifact_list: []const core.ArtifactMeta,
    events_watched: EventSubscription,
    grant_revoked: RevocationEntry,
    grant_revocations: []const RevocationEntry,
    vault_proxy_reply: VaultProxyReply,
};
