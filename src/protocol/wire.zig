//! RFC-0002 & RFC-0005: `octoii/v1` wire framing, protocol handshake, and bounded length-prefixed framing.

const std = @import("std");
const cbor = @import("../cbor/cbor.zig");
const core = @import("../core/root.zig");
const stream = @import("../stream/root.zig");
const rpc = @import("rpc.zig");

pub const PROTOCOL_ALPN: []const u8 = "octoii/v1";
pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_WIRE_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_WIRE_MAX_DEPTH: usize = 32;
pub const DEFAULT_WIRE_MAX_ELEMENTS: usize = 65_536;

pub const Bytes = rpc.Bytes;

/// Field-level binary CBOR overrides for frozen `core` and `stream` types whose
/// byte-slice fields may hold raw compressed/opaque non-UTF-8 bytes.
pub const ProtocolRules = struct {
    pub fn isBinaryField(comptime Container: type, comptime field_name: []const u8) bool {
        if (Container == stream.ViewportCheckpoint and std.mem.eql(u8, field_name, "payload")) return true;
        if (Container == stream.HistoryPage and std.mem.eql(u8, field_name, "payload")) return true;
        if (Container == core.ArtifactBlob and std.mem.eql(u8, field_name, "bytes")) return true;
        if (Container == core.Session and std.mem.eql(u8, field_name, "metadata")) return true;
        if (Container == core.TerminalKey and std.mem.eql(u8, field_name, "bytes")) return true;
        return false;
    }
};

pub const ProtocolCodec = cbor.serde.Codec(ProtocolRules);

pub const RpcResult = union(enum) {
    ok: rpc.RpcReply,
    err: core.KernelError,
};

pub const WireFrame = union(enum) {
    hello: struct {
        protocol_version: u16 = PROTOCOL_VERSION,
        client_name: []const u8,
        client_version: []const u8,
        grant_chain: []const core.SignedGrant,
    },
    hello_ack: struct {
        protocol_version: u16 = PROTOCOL_VERSION,
        node_id: core.NodeId,
        node_name: []const u8,
        server_version: []const u8,
        effective_caps: core.Caps,
    },
    rpc_call: struct {
        req_id: u64,
        idempotency_key: ?[]const u8 = null,
        call: rpc.RpcCall,
    },
    rpc_reply: struct {
        req_id: u64,
        result: RpcResult,
    },
    terminal_output: struct {
        attachment_id: core.TerminalAttachmentId,
        seq: u64,
        encoding: stream.WireEncoding,
        payload: Bytes,
    },
    terminal_size_owner: struct {
        attachment_id: core.TerminalAttachmentId,
        snapshot: core.SizeOwnerSnapshot,
    },
    terminal_osc: struct {
        attachment_id: core.TerminalAttachmentId,
        seq: u64,
        kind: []const u8,
        payload_json: []const u8,
    },
    terminal_exited: struct {
        attachment_id: core.TerminalAttachmentId,
        instance: core.ProcInstance,
        code: ?i32 = null,
        reason: core.ExitReason,
    },
    kernel_event: struct {
        sub_id: core.EventSubId,
        event: core.KernelEvent,
    },
    ping: struct {
        nonce: u64,
    },
    pong: struct {
        nonce: u64,
    },

    pub fn checkProtocolVersion(self: WireFrame) error{UnsupportedProtocolVersion}!void {
        switch (self) {
            .hello => |h| if (h.protocol_version != PROTOCOL_VERSION) return error.UnsupportedProtocolVersion,
            .hello_ack => |a| if (a.protocol_version != PROTOCOL_VERSION) return error.UnsupportedProtocolVersion,
            else => {},
        }
    }
};

pub const ParsedFrame = struct {
    arena: std.heap.ArenaAllocator,
    frame: WireFrame,

    pub fn deinit(self: *ParsedFrame) void {
        self.arena.deinit();
        self.* = undefined;
    }
};

pub const FrameEncodeError = cbor.serde.EncodeError || error{FrameTooLarge};
pub const FrameDecodeError = cbor.serde.Error || error{FrameTooLarge};

pub const default_decode_options: cbor.DecodeOptions = .{
    .max_depth = DEFAULT_WIRE_MAX_DEPTH,
    .max_elements = DEFAULT_WIRE_MAX_ELEMENTS,
    .max_bytes = MAX_WIRE_FRAME_BYTES,
    .reject_duplicate_keys = true,
};

pub fn encodeFrame(gpa: std.mem.Allocator, frame: WireFrame) FrameEncodeError![]u8 {
    return try encodeFrameWithLimit(gpa, frame, MAX_WIRE_FRAME_BYTES);
}

pub fn encodeFrameWithLimit(
    gpa: std.mem.Allocator,
    frame: WireFrame,
    max_bytes: usize,
) FrameEncodeError![]u8 {
    const cap = @min(max_bytes, MAX_WIRE_FRAME_BYTES);
    const bytes = try ProtocolCodec.encodeAlloc(gpa, frame);
    errdefer gpa.free(bytes);
    if (bytes.len > cap) return error.FrameTooLarge;
    return bytes;
}

pub fn decodeFrame(gpa: std.mem.Allocator, bytes: []const u8) FrameDecodeError!ParsedFrame {
    return try decodeFrameWithOptions(gpa, bytes, default_decode_options);
}

pub fn decodeFrameWithOptions(
    gpa: std.mem.Allocator,
    bytes: []const u8,
    opts: cbor.DecodeOptions,
) FrameDecodeError!ParsedFrame {
    const cap = @min(opts.max_bytes, MAX_WIRE_FRAME_BYTES);
    if (bytes.len > cap) return error.FrameTooLarge;
    var bounded_opts = opts;
    bounded_opts.max_bytes = cap;

    const parsed = try ProtocolCodec.decodeExact(WireFrame, gpa, bytes, bounded_opts);
    return .{
        .arena = parsed.arena,
        .frame = parsed.value,
    };
}

pub fn writeLengthPrefixedFrame(
    w: *std.Io.Writer,
    gpa: std.mem.Allocator,
    frame: WireFrame,
) (FrameEncodeError || std.Io.Writer.Error)!void {
    const payload = try encodeFrame(gpa, frame);
    defer gpa.free(payload);

    var len_buf: [4]u8 = undefined;
    std.mem.writeInt(u32, &len_buf, @intCast(payload.len), .big);
    try w.writeAll(&len_buf);
    try w.writeAll(payload);
}

pub fn readLengthPrefixedFrame(
    r: *std.Io.Reader,
    gpa: std.mem.Allocator,
) (FrameDecodeError || std.Io.Reader.Error)!ParsedFrame {
    var len_buf: [4]u8 = undefined;
    var len_iovs = [_][]u8{&len_buf};
    try r.readVecAll(&len_iovs);

    const frame_len = std.mem.readInt(u32, &len_buf, .big);
    if (frame_len == 0) return error.UnexpectedEof;
    if (frame_len > MAX_WIRE_FRAME_BYTES) return error.FrameTooLarge;

    const buf = try gpa.alloc(u8, frame_len);
    defer gpa.free(buf);

    var body_iovs = [_][]u8{buf};
    try r.readVecAll(&body_iovs);

    return try decodeFrame(gpa, buf);
}

fn expectDeterministicRoundtrip(gpa: std.mem.Allocator, frame: WireFrame) !void {
    const encoded = try encodeFrame(gpa, frame);
    defer gpa.free(encoded);

    // Ensure every wire frame is already in canonical RFC 8949 §4.2 form.
    var dom = try cbor.decodeExact(gpa, encoded, .{ .max_bytes = MAX_WIRE_FRAME_BYTES, .max_elements = DEFAULT_WIRE_MAX_ELEMENTS });
    defer dom.deinit();
    const canonical_dom = try cbor.encodeCanonical(gpa, dom.value);
    defer gpa.free(canonical_dom);
    try std.testing.expectEqualSlices(u8, canonical_dom, encoded);

    var parsed = try decodeFrame(gpa, encoded);
    defer parsed.deinit();

    const reencoded = try encodeFrame(gpa, parsed.frame);
    defer gpa.free(reencoded);
    try std.testing.expectEqualSlices(u8, encoded, reencoded);
}

test "WireFrame variants roundtrip deterministically and hello preserves Ed25519 grant verification" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    const kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const root_actor = core.ActorId.fromPublicKey(kp.public_key);
    const node_id = core.NodeId.fromBytes(@splat(0x11));
    const session_id = core.SessionId.fromBytes(@splat(0x22));
    const proc_id = core.ProcId.fromBytes(@splat(0x33));
    const grant_id = core.GrantId.fromBytes(@splat(0x44));
    const attach_id = core.TerminalAttachmentId.fromBytes(@splat(0x55));
    const sub_id = core.EventSubId.fromBytes(@splat(0x66));
    const inst: core.ProcInstance = .{ .proc_id = proc_id, .instance_gen = 7 };

    var fs = try core.FsScope.init(gpa, "/workspace", &.{.{
        .path = "/workspace",
        .device = 1,
        .inode = 2,
        .mode = .read_only,
    }});
    defer fs.deinit(gpa);

    const claims: core.GrantClaims = .{
        .id = grant_id,
        .parent_grant_id = null,
        .issuer = root_actor,
        .subject = root_actor,
        .caps = .{ .read = true, .send = true, .spawn = true },
        .scope = .{
            .sessions = &.{session_id},
            .fs_scope = fs,
            .net_scope = .proxy_only,
            .max_access = .ask,
            .allowed_secrets = &.{"openai"},
            .allowed_nodes = &.{node_id},
        },
        .budget = .{},
        .issued_ms = 1_000,
        .expires_ms = 10_000,
    };
    var signed = try core.SignedGrant.sign(gpa, claims, kp);
    defer signed.deinit(gpa);
    const chain = [_]core.SignedGrant{signed};

    try expectDeterministicRoundtrip(gpa, .{ .hello = .{
        .client_name = "octoii-cli",
        .client_version = "0.1.0",
        .grant_chain = &chain,
    } });

    // Verify the decoded SignedGrant inside hello still passes Ed25519 grant chain verification.
    const hello_bytes = try encodeFrame(gpa, .{ .hello = .{
        .client_name = "octoii-cli",
        .client_version = "0.1.0",
        .grant_chain = &chain,
    } });
    defer gpa.free(hello_bytes);
    var parsed_hello = try decodeFrame(gpa, hello_bytes);
    defer parsed_hello.deinit();
    try parsed_hello.frame.checkProtocolVersion();

    var revocations: core.RevocationTable = .empty;
    defer revocations.deinit(gpa);
    const verified = try core.verifyGrantChain(
        gpa,
        root_actor,
        parsed_hello.frame.hello.grant_chain,
        &revocations,
        5_000,
        core.Caps.READ.unionWith(core.Caps.SEND),
        session_id,
        node_id,
    );
    try std.testing.expect(verified.issuer.eql(root_actor));
    try std.testing.expect(verified.caps.read and verified.caps.send);

    try expectDeterministicRoundtrip(gpa, .{ .hello_ack = .{
        .node_id = node_id,
        .node_name = "macbook-pro",
        .server_version = "0.1.0",
        .effective_caps = verified.caps,
    } });

    // Bad protocol version check
    const bad_hello_bytes = try encodeFrame(gpa, .{ .hello = .{
        .protocol_version = 99,
        .client_name = "old-client",
        .client_version = "0.0.1",
        .grant_chain = &.{},
    } });
    defer gpa.free(bad_hello_bytes);
    var bad_hello = try decodeFrame(gpa, bad_hello_bytes);
    defer bad_hello.deinit();
    try std.testing.expectError(error.UnsupportedProtocolVersion, bad_hello.frame.checkProtocolVersion());

    try expectDeterministicRoundtrip(gpa, .{ .terminal_output = .{
        .attachment_id = attach_id,
        .seq = 42,
        .encoding = .raw,
        .payload = Bytes.init("\x1b[32mok\x1b[0m\xff\x00"),
    } });

    try expectDeterministicRoundtrip(gpa, .{ .terminal_size_owner = .{
        .attachment_id = attach_id,
        .snapshot = .{
            .owner = attach_id,
            .size_epoch = 3,
            .size = .{ .cols = 120, .rows = 40 },
        },
    } });

    try expectDeterministicRoundtrip(gpa, .{ .terminal_osc = .{
        .attachment_id = attach_id,
        .seq = 43,
        .kind = "badge",
        .payload_json = "{\"text\":\"opus-4\"}",
    } });

    try expectDeterministicRoundtrip(gpa, .{ .terminal_exited = .{
        .attachment_id = attach_id,
        .instance = inst,
        .code = 0,
        .reason = .{ .code = 0 },
    } });

    try expectDeterministicRoundtrip(gpa, .{ .kernel_event = .{
        .sub_id = sub_id,
        .event = .{
            .seq = 12,
            .timestamp_ms = 55_000,
            .actor = root_actor,
            .session_id = session_id,
            .kind = .{ .proc_activity = .{
                .instance = inst,
                .session_id = session_id,
                .activity = .{ .working = .{ .progress = 75 } },
            } },
        },
    } });

    try expectDeterministicRoundtrip(gpa, .{ .ping = .{ .nonce = 0xdeadbeef } });
    try expectDeterministicRoundtrip(gpa, .{ .pong = .{ .nonce = 0xdeadbeef } });
}

test "all RpcCall and RpcReply variants roundtrip deterministically over WireFrame" {
    const gpa = std.testing.allocator;

    const node_id = core.NodeId.fromBytes(@splat(0x01));
    const actor_id = core.ActorId.fromBytes(@splat(0x02));
    const session_id = core.SessionId.fromBytes(@splat(0x03));
    const proc_id = core.ProcId.fromBytes(@splat(0x04));
    const grant_id = core.GrantId.fromBytes(@splat(0x05));
    const ask_id = core.AskId.fromBytes(@splat(0x06));
    const queue_id = core.QueueItemId.fromBytes(@splat(0x07));
    const attach_id = core.TerminalAttachmentId.fromBytes(@splat(0x08));
    const sub_id = core.EventSubId.fromBytes(@splat(0x09));
    const inst: core.ProcInstance = .{ .proc_id = proc_id, .instance_gen = 9 };
    const secret_ref = try core.SecretRef.parse("openai_api_key");
    const hash_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    var mounts = [_]core.VerifiedMount{.{
        .path = "/workspace/octoii",
        .device = 7,
        .inode = 88,
        .mode = .read_write,
    }};
    const scope: core.FsScope = .{
        .cwd = "/workspace/octoii",
        .mounts = &mounts,
    };

    const calls = [_]rpc.RpcCall{
        .{ .node_info = .{} },
        .{ .node_metrics = .{} },
        .{ .node_sync_status = .{ .session_id = session_id } },
        .{ .node_sync = .{ .peer = node_id, .session_id = session_id } },
        .{ .session_create = .{
            .home_node = node_id,
            .title = "main",
            .tags = &.{ "zig", "kernel" },
            .fs_scope = scope,
            .metadata = Bytes.init(&.{ 0x01, 0x02, 0xff }),
        } },
        .{ .session_get = .{ .session_id = session_id } },
        .{ .session_list = .{ .include_archived = true, .include_deleted = false } },
        .{ .session_update_status = .{ .session_id = session_id, .status = .archived, .expected_rev = 4 } },
        .{ .session_update_metadata = .{
            .session_id = session_id,
            .expected_rev = 5,
            .title = "renamed",
            .tags = &.{"v1"},
            .metadata = Bytes.init(&.{ 0xca, 0xfe }),
        } },
        .{ .session_update_fs_scope = .{ .session_id = session_id, .expected_rev = 6, .fs_scope = scope } },
        .{ .session_delete = .{ .session_id = session_id, .expected_rev = 7 } },
        .{ .fs_read = .{ .session_id = session_id, .path = "src/root.zig", .offset = 64, .max_bytes = 4096 } },
        .{ .proc_spawn = .{
            .session_id = session_id,
            .node_id = node_id,
            .io = .pty,
            .program = "/bin/zsh",
            .args = &.{"-l"},
            .fs_scope = scope,
            .net_scope = .proxy_only,
            .access_mode = .auto,
            .secret_refs = &.{secret_ref},
            .parent_exit_policy = .cascade_stop,
            .pty_size = .{ .cols = 100, .rows = 30 },
            .env = &.{.{ .key = "TERM", .value = "xterm-256color" }},
            .spawned_by = proc_id,
            .label = "agent",
        } },
        .{ .proc_get = .{ .target = inst } },
        .{ .proc_list = .{ .session_id = session_id, .include_exited = true } },
        .{ .proc_stop = .{ .target = inst, .signal = .interrupt, .cascade = false } },
        .{ .proc_pause = .{ .target = inst, .cascade = true } },
        .{ .proc_resume = .{ .target = inst, .cascade = true } },
        .{ .proc_wait = .{ .target = inst, .timeout_ms = 5_000 } },
        .{ .proc_read = .{ .target = inst, .include_history_tail = true, .history_lines = 50 } },
        .{ .proc_grep = .{ .target = inst, .query = core.GrepQuery.literal("error") } },
        .{ .proc_pipe_write = .{ .target = inst, .data = Bytes.init("{\"jsonrpc\":\"2.0\"}\n"), .close_stdin = false } },
        .{ .proc_pipe_read = .{ .target = inst, .stream = .stdout, .max_bytes = 8192, .timeout_ms = 1000 } },
        .{ .terminal_attach = .{ .target = inst, .role = .controller, .initial_size = .{ .cols = 80, .rows = 24 } } },
        .{ .terminal_detach = .{ .attachment_id = attach_id } },
        .{ .terminal_send_bytes = .{ .attachment_id = attach_id, .bytes = Bytes.init(&.{ 0x03, 0x1b, '[' }), .expected_prompt_id = "p-1" } },
        .{ .terminal_claim_size = .{ .attachment_id = attach_id, .mode = .take, .size = .{ .cols = 120, .rows = 40 } } },
        .{ .terminal_release_size = .{ .attachment_id = attach_id } },
        .{ .terminal_fetch_history = .{ .attachment_id = attach_id, .offset_from_bottom = 200, .page_lines = 100 } },
        .{ .queue_send = .{ .session_id = session_id, .target = inst, .text = "run tests", .mode = .steer, .attribute_sender = true, .wait = true } },
        .{ .queue_list = .{ .session_id = session_id, .target = inst, .status = .queued } },
        .{ .queue_cancel = .{ .session_id = session_id, .item_id = queue_id } },
        .{ .ask_open = .{ .request = .{
            .id = ask_id,
            .session_id = session_id,
            .proc = inst,
            .kind = .confirm,
            .summary = "Deploy production?",
            .choices = &.{ "yes", "no" },
            .digest = @splat(0x7e),
            .allowed_approvers = &.{actor_id},
            .created_ms = 900,
        } } },
        .{ .ask_reply = .{ .ask_id = ask_id, .expected_digest = @splat(0x7e), .answer = "yes" } },
        .{ .ask_cancel = .{ .ask_id = ask_id, .reason = "superseded" } },
        .{ .ask_list = .{ .session_id = session_id, .status = .pending } },
        .{ .artifact_put = .{ .session_id = session_id, .mime = "image/png", .name = "screen.png", .data = Bytes.init(&.{ 0x89, 'P', 'N', 'G', 0x0d, 0x0a, 0x1a, 0x0a }) } },
        .{ .artifact_get = .{ .session_id = session_id, .hash_hex = hash_hex } },
        .{ .artifact_stat = .{ .session_id = session_id, .hash_hex = hash_hex } },
        .{ .artifact_list = .{ .session_id = session_id } },
        .{ .events_watch = .{ .after_seq = 100, .session_id = session_id } },
        .{ .events_unwatch = .{ .sub_id = sub_id } },
        .{ .grant_revoke = .{ .target = .{ .grant_id = grant_id }, .reason = "compromised" } },
        .{ .grant_list_revocations = .{} },
        .{ .vault_proxy_request = .{
            .session_id = session_id,
            .secret_ref = secret_ref,
            .method = .post,
            .url = "https://api.openai.com/v1/responses",
            .headers = &.{.{ .name = "content-type", .value = "application/json" }},
            .body = Bytes.init("{\"model\":\"gpt-5\"}"),
            .allow_private = false,
            .timeout_ms = 15_000,
        } },
    };

    for (calls, 1..) |call, idx| {
        try expectDeterministicRoundtrip(gpa, .{ .rpc_call = .{
            .req_id = idx,
            .idempotency_key = if (idx % 2 == 0) "01JQ0000000000000000000000" else null,
            .call = call,
        } });
    }

    var vp_raw_buf: [1024]u8 = undefined;
    const vp_chunk = "\x1b[2Jhello world ";
    var pos: usize = 0;
    while (pos + vp_chunk.len <= vp_raw_buf.len) : (pos += vp_chunk.len) {
        @memcpy(vp_raw_buf[pos .. pos + vp_chunk.len], vp_chunk);
    }

    var vp = try stream.ViewportCheckpoint.build(gpa, .{
        .cols = 80,
        .rows = 24,
        .cursor_col = 4,
        .cursor_row = 10,
        .modes = .{ .alt_screen = true, .bracketed_paste = true },
        .scrollback_total_lines = 500,
        .ansi_viewport = vp_raw_buf[0..pos],
    });
    defer vp.deinit(gpa);
    try std.testing.expectEqual(stream.WireEncoding.lz4, vp.encoding);

    const hist_lines = [_][]const u8{ "line A", "line B", "line C" };
    var hp = try stream.HistoryPage.build(gpa, &hist_lines, 0, 2);
    defer hp.deinit(gpa);

    const sample_session: core.Session = .{
        .id = session_id,
        .home_node = node_id,
        .title = "demo",
        .tags = &.{"core"},
        .status = .active,
        .fs_scope = scope,
        .rev = 2,
        .metadata = &.{ 0x00, 0xfe, 0x01 },
        .created_ms = 10,
        .updated_ms = 20,
    };
    const sample_proc: rpc.ProcView = .{
        .instance = inst,
        .session_id = session_id,
        .io = .pty,
        .program = "codex",
        .lifecycle = .running,
        .activity = .{ .blocked = .{ .kind = .permission, .summary = "confirm git push" } },
        .created_ms = 123,
        .size_owner = .{ .owner = attach_id, .size_epoch = 1, .size = .default },
    };
    const sample_queue: core.QueueItem = .{
        .id = queue_id,
        .session_id = session_id,
        .target = inst,
        .sender = actor_id,
        .text = "continue",
        .mode = .enqueue,
        .status = .queued,
        .created_ms = 200,
        .delivered_ms = null,
        .attribute_sender = true,
    };
    const sample_ask: core.AskRecord = .{
        .request = .{
            .id = ask_id,
            .session_id = session_id,
            .proc = inst,
            .kind = .secret,
            .summary = "Enter token",
            .digest = @splat(0x33),
            .created_ms = 300,
        },
        .status = .replied,
        .resolution = .{ .approver = actor_id, .answer = null, .replied_ms = 305 },
    };
    const sample_meta: core.ArtifactMeta = .{
        .hash_hex = hash_hex,
        .session_id = session_id,
        .size_bytes = 5,
        .mime = "application/octet-stream",
        .name = "a.bin",
        .created_ms = 400,
    };
    const sample_rev: rpc.RevocationEntry = .{
        .target = .{ .actor_id = actor_id },
        .revoked_ms = 500,
        .reason = "rotated",
    };
    const sample_spans = [_]core.GrepSpan{.{ .start = 0, .end = 5 }};

    const replies = [_]rpc.RpcReply{
        .ok,
        .{ .node_info = .{
            .node_id = node_id,
            .name = "devbox",
            .version = "0.1.0",
            .platform = "macos",
            .arch = "aarch64",
            .started_ms = 1000,
            .capabilities = .{ .read = true, .send = true, .admin = true },
        } },
        .{ .node_metrics = .{
            .cpu_permille = 250,
            .ram_used_bytes = 4 * 1024 * 1024,
            .ram_total_bytes = 32 * 1024 * 1024,
            .disk_free_bytes = 100_000,
            .disk_total_bytes = 200_000,
            .pressure_cpu_io = .elevated,
            .tunnel_path = .ice,
            .tunnel_rtt_ms = 14,
            .top_procs = &.{.{ .proc_id = proc_id, .rss_bytes = 1024, .cpu_permille = 90, .focused = true, .paused = false }},
            .top_host_procs = &.{.{ .pid = 4242, .name = "docker", .rss_bytes = 2048, .cpu_permille = 150 }},
            .collected_ms = 1100,
        } },
        .{ .node_sync_status = .{
            .local_node = node_id,
            .latest_seq = 88,
            .peers = &.{.{ .peer = node_id, .last_synced_seq = 87, .last_sync_ms = 1090, .pending_events = 1 }},
        } },
        .{ .session = sample_session },
        .{ .session_list = &.{sample_session} },
        .{ .fs_slice = .{ .path = "src/root.zig", .offset = 0, .total_bytes = 4, .eof = true, .data = Bytes.init(&.{ 0x00, 0x01, 0x02, 0xfe }) } },
        .{ .proc_spawned = inst },
        .{ .proc = sample_proc },
        .{ .proc_list = &.{sample_proc} },
        .{ .proc_wait = .{ .target = inst, .timed_out = false, .code = 0, .reason = .{ .code = 0 } } },
        .{ .proc_read = .{ .target = inst, .cols = 80, .rows = 24, .in_alt_screen = false, .visible_text = "$ ls\n", .last_command_exit_code = 0 } },
        .{ .proc_grep = .{
            .target = inst,
            .total_matches = 1,
            .matches = &.{.{ .line = 10, .text = "error here", .is_match = true, .spans = &sample_spans }},
        } },
        .{ .proc_pipe_written = 128 },
        .{ .proc_pipe_chunk = .{ .target = inst, .stream = .stderr, .data = Bytes.init("warn\xff"), .eof = true } },
        .{ .terminal_attach = .{
            .attachment_id = attach_id,
            .checkpoint = vp,
            .size_owner = .{ .owner = attach_id, .size_epoch = 1, .size = .default },
        } },
        .{ .terminal_size_owner = .{ .owner = attach_id, .size_epoch = 2, .size = .{ .cols = 120, .rows = 40 } } },
        .{ .terminal_history = hp },
        .{ .queue_item = sample_queue },
        .{ .queue_list = &.{sample_queue} },
        .{ .ask_record = sample_ask },
        .{ .ask_list = &.{sample_ask} },
        .{ .artifact_meta = sample_meta },
        .{ .artifact_blob = .{ .meta = sample_meta, .bytes = &.{ 0xde, 0xad, 0xbe, 0xef, 0x00 } } },
        .{ .artifact_list = &.{sample_meta} },
        .{ .events_watched = .{ .sub_id = sub_id, .start_seq = 101 } },
        .{ .grant_revoked = sample_rev },
        .{ .grant_revocations = &.{sample_rev} },
        .{ .vault_proxy_reply = .{
            .status_code = 200,
            .headers = &.{.{ .name = "x-req", .value = "1" }},
            .body = Bytes.init("{\"ok\":true}"),
        } },
    };

    for (replies, 1..) |rep, idx| {
        try expectDeterministicRoundtrip(gpa, .{ .rpc_reply = .{
            .req_id = idx,
            .result = .{ .ok = rep },
        } });
    }

    try expectDeterministicRoundtrip(gpa, .{ .rpc_reply = .{
        .req_id = 999,
        .result = .{ .err = core.KernelError.eperm("missing CAP_SEND") },
    } });
}

test "length-prefixed framing streams multiple frames and enforces 4 MiB wire frame ceiling" {
    const gpa = std.testing.allocator;

    var aw: std.Io.Writer.Allocating = .init(gpa);
    defer aw.deinit();

    try writeLengthPrefixedFrame(&aw.writer, gpa, .{ .ping = .{ .nonce = 1 } });
    try writeLengthPrefixedFrame(&aw.writer, gpa, .{ .pong = .{ .nonce = 2 } });

    var reader: std.Io.Reader = .fixed(aw.written());
    var f1 = try readLengthPrefixedFrame(&reader, gpa);
    defer f1.deinit();
    try std.testing.expectEqual(@as(u64, 1), f1.frame.ping.nonce);

    var f2 = try readLengthPrefixedFrame(&reader, gpa);
    defer f2.deinit();
    try std.testing.expectEqual(@as(u64, 2), f2.frame.pong.nonce);

    try std.testing.expectError(error.EndOfStream, readLengthPrefixedFrame(&reader, gpa));

    // Reject oversized length-prefixed header BEFORE allocating
    var oversized_hdr: [4]u8 = undefined;
    std.mem.writeInt(u32, &oversized_hdr, @intCast(MAX_WIRE_FRAME_BYTES + 1), .big);
    var bad_hdr_reader: std.Io.Reader = .fixed(&oversized_hdr);
    try std.testing.expectError(error.FrameTooLarge, readLengthPrefixedFrame(&bad_hdr_reader, gpa));

    // Reject zero-length header
    var zero_hdr: [4]u8 = @splat(0);
    var zero_reader: std.Io.Reader = .fixed(&zero_hdr);
    try std.testing.expectError(error.UnexpectedEof, readLengthPrefixedFrame(&zero_reader, gpa));

    // Reject truncated length-prefixed frame body without leaking buffer
    const truncated = aw.written()[0 .. aw.written().len - 2];
    var trunc_reader: std.Io.Reader = .fixed(truncated);
    var first_ok = try readLengthPrefixedFrame(&trunc_reader, gpa);
    defer first_ok.deinit();
    try std.testing.expectError(error.EndOfStream, readLengthPrefixedFrame(&trunc_reader, gpa));

    // Reject trailing bytes inside decodeFrame
    const good_ping = try encodeFrame(gpa, .{ .ping = .{ .nonce = 7 } });
    defer gpa.free(good_ping);
    const with_tail = try std.mem.concat(gpa, u8, &.{ good_ping, &[_]u8{0x01} });
    defer gpa.free(with_tail);
    try std.testing.expectError(error.TrailingBytes, decodeFrame(gpa, with_tail));

    // Reject > 4 MiB raw payload in decodeFrame and encodeFrame
    const too_big_buf = try gpa.alloc(u8, MAX_WIRE_FRAME_BYTES + 1);
    defer gpa.free(too_big_buf);
    @memset(too_big_buf, 0x00);
    try std.testing.expectError(error.FrameTooLarge, decodeFrame(gpa, too_big_buf));

    const oversized_output: WireFrame = .{ .terminal_output = .{
        .attachment_id = core.TerminalAttachmentId.fromBytes(@splat(0xaa)),
        .seq = 1,
        .encoding = .raw,
        .payload = Bytes.init(too_big_buf),
    } };
    try std.testing.expectError(error.FrameTooLarge, encodeFrame(gpa, oversized_output));
}

test "fuzz octoii/v1 WireFrame decodeFrame with std.testing.Smith" {
    try std.testing.fuzz({}, struct {
        fn testOne(_: void, smith: *std.testing.Smith) !void {
            const gpa = std.testing.allocator;
            var buf: [2048]u8 = undefined;
            const n = smith.slice(&buf);
            const data = buf[0..n];

            var parsed = decodeFrame(gpa, data) catch return;
            defer parsed.deinit();

            const reencoded = try encodeFrame(gpa, parsed.frame);
            defer gpa.free(reencoded);

            var reparsed = try decodeFrame(gpa, reencoded);
            defer reparsed.deinit();

            const second = try encodeFrame(gpa, reparsed.frame);
            defer gpa.free(second);
            try std.testing.expectEqualSlices(u8, reencoded, second);
        }
    }.testOne, .{});
}
