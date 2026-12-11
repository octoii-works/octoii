//! RFC-0004: Pure user-space `ServiceRunner` orchestrating `Home` config/hot-reload,
//! `ScheduleEngine` interval/event triggers, and host-pressure backoff strictly through
//! `*client.OctoiiClient` (`events.watch` + `queue.send`), with zero direct Microkernel access.

const std = @import("std");
const client_mod = @import("../client/root.zig");
const core = @import("../core/root.zig");
const daemon = @import("../daemon/root.zig");
const home = @import("home.zig");
const sandbox = @import("../sandbox/root.zig");
const schedule = @import("schedule.zig");
const vault_proxy = @import("../vault_proxy/root.zig");

pub const RunnerAction = struct {
    session_id: core.SessionId,
    target: ?core.ProcInstance = null,
    message: []const u8,
    mode: core.DeliveryMode = .enqueue,
};

pub const InitialTrigger = struct {
    spec: schedule.TriggerSpec,
    action: RunnerAction,
};

pub const RunnerConfig = struct {
    octoii_root: []const u8,
    tick_interval_ms: u64 = 100,
    initial_triggers: []const InitialTrigger = &.{},
};

const OwnedRunnerAction = struct {
    session_id: core.SessionId,
    target: ?core.ProcInstance,
    message: []u8,
    mode: core.DeliveryMode,

    fn cloneFrom(gpa: std.mem.Allocator, a: RunnerAction) error{OutOfMemory}!OwnedRunnerAction {
        return .{
            .session_id = a.session_id,
            .target = a.target,
            .message = try gpa.dupe(u8, a.message),
            .mode = a.mode,
        };
    }

    fn deinit(self: *OwnedRunnerAction, gpa: std.mem.Allocator) void {
        gpa.free(self.message);
        self.* = undefined;
    }
};

const DispatchWork = struct {
    trigger_id: []u8,
    run_id: u64,
    idempotency_key: []u8,
    action: OwnedRunnerAction,
    scheduled_at_ms: u64,

    fn deinit(self: *DispatchWork, gpa: std.mem.Allocator) void {
        gpa.free(self.trigger_id);
        gpa.free(self.idempotency_key);
        self.action.deinit(gpa);
        self.* = undefined;
    }
};

pub const ServiceRunner = struct {
    io: std.Io,
    gpa: std.mem.Allocator,
    client: *client_mod.OctoiiClient,
    octoii_root: []u8,
    tick_interval_ms: u64,

    mutex: std.Io.Mutex = .init,
    config: home.LoadedConfig,
    engine: schedule.ScheduleEngine,
    actions: std.StringHashMapUnmanaged(OwnedRunnerAction) = .empty,
    pressure: core.PressureLevel = .normal,

    ev_stream: client_mod.EventStreamHandle,
    executed_count: std.atomic.Value(u64) = .init(0),
    stop: std.atomic.Value(bool) = .init(false),
    thread: ?std.Thread = null,

    pub fn start(
        io: std.Io,
        gpa: std.mem.Allocator,
        cl: *client_mod.OctoiiClient,
        cfg: RunnerConfig,
    ) !*ServiceRunner {
        if (cfg.octoii_root.len == 0 or cfg.tick_interval_ms == 0) return error.InvalidArgument;

        const root_copy = try gpa.dupe(u8, cfg.octoii_root);
        errdefer gpa.free(root_copy);

        var loaded_cfg = try loadConfigFromPath(io, gpa, root_copy);
        errdefer loaded_cfg.deinit();

        var eng = schedule.ScheduleEngine.init(gpa);
        errdefer eng.deinit();

        var actions: std.StringHashMapUnmanaged(OwnedRunnerAction) = .empty;
        errdefer {
            var it = actions.iterator();
            while (it.next()) |kv| {
                gpa.free(kv.key_ptr.*);
                kv.value_ptr.deinit(gpa);
            }
            actions.deinit(gpa);
        }

        const now_ms = nowRealMs(io);
        for (cfg.initial_triggers) |item| {
            try registerTriggerInternal(gpa, &eng, &actions, item.spec, item.action, now_ms);
        }

        var ev_stream = try cl.eventsWatch(0, null);
        errdefer {
            ev_stream.unwatch() catch {};
            ev_stream.deinit();
        }

        const self = try gpa.create(ServiceRunner);
        errdefer gpa.destroy(self);

        self.* = .{
            .io = io,
            .gpa = gpa,
            .client = cl,
            .octoii_root = root_copy,
            .tick_interval_ms = cfg.tick_interval_ms,
            .config = loaded_cfg,
            .engine = eng,
            .actions = actions,
            .ev_stream = ev_stream,
        };

        self.thread = try std.Thread.spawn(.{}, runnerLoop, .{self});
        return self;
    }

    pub fn deinit(self: *ServiceRunner) void {
        self.stop.store(true, .release);
        self.ev_stream.unwatch() catch {};

        if (self.thread) |t| {
            t.join();
            self.thread = null;
        }

        self.ev_stream.deinit();

        var it = self.actions.iterator();
        while (it.next()) |kv| {
            self.gpa.free(kv.key_ptr.*);
            kv.value_ptr.deinit(self.gpa);
        }
        self.actions.deinit(self.gpa);

        self.engine.deinit();
        self.config.deinit();
        self.gpa.free(self.octoii_root);
        self.gpa.destroy(self);
    }

    pub fn registerTrigger(
        self: *ServiceRunner,
        spec: schedule.TriggerSpec,
        action: RunnerAction,
    ) !void {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        try registerTriggerInternal(self.gpa, &self.engine, &self.actions, spec, action, nowRealMs(self.io));
    }

    pub fn pauseTrigger(self: *ServiceRunner, id: []const u8) schedule.ScheduleError!void {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        try self.engine.pause(id);
    }

    pub fn resumeTrigger(self: *ServiceRunner, id: []const u8) schedule.ScheduleError!void {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        try self.engine.resumeTrigger(id, nowRealMs(self.io));
    }

    pub fn currentPressure(self: *ServiceRunner) core.PressureLevel {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        return self.pressure;
    }

    pub fn executedCount(self: *const ServiceRunner) u64 {
        return self.executed_count.load(.acquire);
    }

    /// Hot-reloads `home/octoii.jsonc` + `local.jsonc` with plaintext secret guard.
    /// On any error (e.g. `error.PlaintextSecretDetected`), retains the prior live config intact.
    pub fn reloadConfig(self: *ServiceRunner) !void {
        var new_cfg = try loadConfigFromPath(self.io, self.gpa, self.octoii_root);
        errdefer new_cfg.deinit();

        self.mutex.lockUncancelable(self.io);
        var old_cfg = self.config;
        self.config = new_cfg;
        self.mutex.unlock(self.io);

        old_cfg.deinit();
    }

    pub fn configJsonAlloc(self: *ServiceRunner, gpa: std.mem.Allocator) error{OutOfMemory}![]u8 {
        self.mutex.lockUncancelable(self.io);
        defer self.mutex.unlock(self.io);
        return try self.config.toJsonAlloc(gpa);
    }

    fn runnerLoop(self: *ServiceRunner) void {
        while (!self.stop.load(.acquire)) {
            const ev_res = self.ev_stream.nextEvent(self.tick_interval_ms);
            if (self.stop.load(.acquire)) break;

            var event_kind_buf: [64]u8 = undefined;
            var matched_dotted: ?[]const u8 = null;
            var matched_raw: ?[]const u8 = null;

            if (ev_res) |maybe_ev| {
                if (maybe_ev) |ev_val| {
                    var ev = ev_val;
                    defer ev.deinit();

                    switch (ev.event.kind) {
                        .node_pressure => |np| {
                            const max_p = maxPressure(np.disk, maxPressure(np.memory, np.cpu_io));
                            self.mutex.lockUncancelable(self.io);
                            self.pressure = max_p;
                            self.mutex.unlock(self.io);
                        },
                        else => {
                            const dotted = dottedEventName(ev.event.kind);
                            const raw = ev.event.kindName();
                            matched_dotted = dotted;
                            if (!std.mem.eql(u8, dotted, raw) and raw.len <= event_kind_buf.len) {
                                @memcpy(event_kind_buf[0..raw.len], raw);
                                matched_raw = event_kind_buf[0..raw.len];
                            }
                        },
                    }
                } else {
                    // Clean EOF on event stream (unwatch / server close).
                    break;
                }
            } else |err| switch (err) {
                error.Timeout => {},
                else => break,
            }

            if (self.stop.load(.acquire)) break;

            self.processTick(matched_dotted, matched_raw);
        }
    }

    fn processTick(
        self: *ServiceRunner,
        matched_dotted: ?[]const u8,
        matched_raw: ?[]const u8,
    ) void {
        var work: std.ArrayList(DispatchWork) = .empty;
        defer {
            for (work.items) |*w| w.deinit(self.gpa);
            work.deinit(self.gpa);
        }

        const now_ms = nowRealMs(self.io);

        {
            self.mutex.lockUncancelable(self.io);
            defer self.mutex.unlock(self.io);

            if (matched_dotted) |name| {
                self.collectEventDecisionsLocked(name, now_ms, &work);
            }
            if (matched_raw) |name| {
                self.collectEventDecisionsLocked(name, now_ms, &work);
            }

            if (self.engine.pollIntervalDue(now_ms, self.pressure)) |decisions| {
                defer schedule.freeDecisions(self.gpa, decisions);
                self.appendDispatchWorkLocked(decisions, &work);
            } else |_| {}
        }

        // Dispatch RPCs strictly outside `self.mutex`.
        for (work.items) |w| {
            if (self.stop.load(.acquire)) break;

            var ok = false;
            var summary: []const u8 = "ok";
            if (self.client.queueSend(.{
                .session_id = w.action.session_id,
                .target = w.action.target,
                .text = w.action.message,
                .mode = w.action.mode,
            }, w.idempotency_key)) |owned_const| {
                var owned = owned_const;
                owned.deinit();
                ok = true;
                _ = self.executed_count.fetchAdd(1, .monotonic);
            } else |err| {
                ok = false;
                summary = @errorName(err);
            }

            const done_ms = nowRealMs(self.io);
            self.mutex.lockUncancelable(self.io);
            _ = self.engine.recordOutcome(
                w.trigger_id,
                w.run_id,
                ok,
                summary,
                done_ms,
                localHourFromMs(done_ms),
            ) catch {};
            self.mutex.unlock(self.io);
        }
    }

    fn collectEventDecisionsLocked(
        self: *ServiceRunner,
        event_kind: []const u8,
        now_ms: u64,
        out: *std.ArrayList(DispatchWork),
    ) void {
        if (self.engine.handleEvent(event_kind, 0, now_ms, self.pressure)) |decisions| {
            defer schedule.freeDecisions(self.gpa, decisions);
            self.appendDispatchWorkLocked(decisions, out);
        } else |_| {}
    }

    fn appendDispatchWorkLocked(
        self: *ServiceRunner,
        decisions: []const schedule.TriggerDecision,
        out: *std.ArrayList(DispatchWork),
    ) void {
        for (decisions) |dec| {
            switch (dec) {
                .dispatch => |d| {
                    const act_src = self.actions.get(d.trigger_id) orelse continue;
                    const trig_dup = self.gpa.dupe(u8, d.trigger_id) catch continue;
                    const idem_dup = self.gpa.dupe(u8, d.idempotency_key) catch {
                        self.gpa.free(trig_dup);
                        continue;
                    };
                    const act_dup = OwnedRunnerAction.cloneFrom(self.gpa, .{
                        .session_id = act_src.session_id,
                        .target = act_src.target,
                        .message = act_src.message,
                        .mode = act_src.mode,
                    }) catch {
                        self.gpa.free(trig_dup);
                        self.gpa.free(idem_dup);
                        continue;
                    };
                    out.append(self.gpa, .{
                        .trigger_id = trig_dup,
                        .run_id = d.run_id,
                        .idempotency_key = idem_dup,
                        .action = act_dup,
                        .scheduled_at_ms = d.scheduled_at_ms,
                    }) catch {
                        self.gpa.free(trig_dup);
                        self.gpa.free(idem_dup);
                        var tmp = act_dup;
                        tmp.deinit(self.gpa);
                    };
                },
                else => {},
            }
        }
    }
};

fn registerTriggerInternal(
    gpa: std.mem.Allocator,
    engine: *schedule.ScheduleEngine,
    actions: *std.StringHashMapUnmanaged(OwnedRunnerAction),
    spec: schedule.TriggerSpec,
    action: RunnerAction,
    now_ms: u64,
) !void {
    try actions.ensureUnusedCapacity(gpa, 1);

    const owned_act = try OwnedRunnerAction.cloneFrom(gpa, action);
    errdefer {
        var tmp = owned_act;
        tmp.deinit(gpa);
    }

    const key_dup = try gpa.dupe(u8, spec.id);
    errdefer gpa.free(key_dup);

    try engine.register(spec, now_ms);
    actions.putAssumeCapacity(key_dup, owned_act);
}

fn loadConfigFromPath(io: std.Io, gpa: std.mem.Allocator, octoii_root: []const u8) !home.LoadedConfig {
    var dir = try std.Io.Dir.cwd().openDir(io, octoii_root, .{ .iterate = true });
    defer dir.close(io);
    return try home.loadMergedConfig(io, gpa, dir);
}

fn dottedEventName(kind: core.KernelEventKind) []const u8 {
    return switch (kind) {
        .session_updated => "session.updated",
        .proc_started => "proc.started",
        .proc_activity => "proc.activity",
        .proc_resume_updated => "proc.resume_updated",
        .proc_exited => "proc.exited",
        .queue_enqueued => "queue.enqueued",
        .queue_delivered => "queue.delivered",
        .ask_opened => "ask.opened",
        .ask_replied => "ask.replied",
        .artifact_stored => "artifact.stored",
        .node_synced => "node.synced",
        .node_pressure => "node.pressure",
        .osc7901_message => "osc7901.message",
    };
}

fn maxPressure(a: core.PressureLevel, b: core.PressureLevel) core.PressureLevel {
    return @fromBackingInt(@max(@backingInt(a), @backingInt(b)));
}

fn nowRealMs(io: std.Io) u64 {
    const ns = std.Io.Clock.real.now(io).nanoseconds;
    if (ns <= 0) return 0;
    return @intCast(@divTrunc(ns, std.time.ns_per_ms));
}

fn localHourFromMs(now_ms: u64) u8 {
    const secs = @divTrunc(now_ms, 1000);
    const hours = @divTrunc(secs, 3600);
    return @intCast(@mod(hours, 24));
}

// -------------------------------------------------------------------------
// Tests: Real UDS Daemon + OctoiiClient + ServiceRunner E2E
// -------------------------------------------------------------------------

test "ServiceRunner E2E: dispatches interval & event triggers over OctoiiClient and enforces hot-reload secret scan" {
    const gpa = std.testing.allocator;
    const io = std.testing.io;

    var tmp = std.testing.tmpDir(.{ .iterate = true });
    defer tmp.cleanup();
    try tmp.dir.createDirPath(io, "store");
    try tmp.dir.createDirPath(io, "work");
    try tmp.dir.createDirPath(io, "octoii/home");

    try tmp.dir.writeFile(io, .{
        .sub_path = "octoii/home/octoii.jsonc",
        .data = "// base config\n{\"theme\": \"light\", \"interval_ms\": 100,}\n",
    });

    var store_dir = try tmp.dir.openDir(io, "store", .{ .iterate = true });
    defer store_dir.close(io);

    const work_abs = try tmp.dir.realPathFileAlloc(io, "work", gpa);
    defer gpa.free(work_abs);
    var work_mount = try sandbox.verifyMountDir(io, gpa, work_abs, .read_write);
    defer work_mount.deinit(gpa);

    const octoii_root = try tmp.dir.realPathFileAlloc(io, "octoii", gpa);
    defer gpa.free(octoii_root);

    var rand_b: [8]u8 = undefined;
    io.random(&rand_b);
    const sock_path = try std.fmt.allocPrint(gpa, "/tmp/octoii-runner-{s}.sock", .{std.fmt.bytesToHex(rand_b, .lower)});
    defer gpa.free(sock_path);

    const owner_kp = std.crypto.sign.Ed25519.KeyPair.generate(io);
    const node_id = core.NodeId.fromPublicKey(owner_kp.public_key);
    const owner_actor = core.ActorId.fromNodeId(node_id);

    var vault_store = vault_proxy.VaultStore.init(gpa);
    defer vault_store.deinit();
    var mock_http = vault_proxy.MockTransport.init(gpa);
    defer mock_http.deinit();
    var mock_probe: daemon.MockPressureProbe = .{};

    var srv = try daemon.Daemon.start(io, gpa, .{
        .kernel = .{
            .node_id = node_id,
            .owner_actor = owner_actor,
            .node_name = "runner-node",
            .root_dir = store_dir,
            .vault_store = &vault_store,
            .transport = mock_http.transport(),
            .pressure_probe = mock_probe.probe(),
        },
        .uds_path = sock_path,
        .guard_interval_ms = 0,
    });
    defer srv.deinit();

    var cl = try client_mod.OctoiiClient.connectUnix(io, gpa, sock_path, .{ .client_name = "runner-client" });
    defer cl.deinit();

    var scope = try core.FsScope.init(gpa, work_abs, (&work_mount)[0..1]);
    defer scope.deinit(gpa);

    var sess = try cl.sessionCreate(.{ .title = "runner-sess", .fs_scope = scope }, null);
    defer sess.deinit();
    const sid = sess.value.id;

    var runner = try ServiceRunner.start(io, gpa, cl, .{
        .octoii_root = octoii_root,
        .tick_interval_ms = 20,
        .initial_triggers = &.{
            .{
                .spec = .{
                    .id = "heartbeat-interval",
                    .kind = .{ .interval = .{ .interval_ms = 30 } },
                    .action = .{ .send = .{ .session_id = sid, .prompt = "tick" } },
                    .initial_next_due_ms = 0,
                },
                .action = .{
                    .session_id = sid,
                    .message = "interval-fired",
                },
            },
            .{
                .spec = .{
                    .id = "on-proc-exit",
                    .kind = .{ .event = .{ .event_kind = "proc.exited" } },
                    .action = .{ .send = .{ .session_id = sid, .prompt = "exit" } },
                },
                .action = .{
                    .session_id = sid,
                    .message = "event-fired",
                },
            },
        },
    });
    defer runner.deinit();

    // Spawn a short-lived proc to fire `proc.exited` while interval triggers run
    const inst = try cl.procSpawn(.{
        .session_id = sid,
        .io = .pipe,
        .program = "/bin/sh",
        .args = &.{ "-c", "exit 0" },
        .fs_scope = scope,
    }, null);
    const wait_res = try cl.procWait(inst, 3_000);
    try std.testing.expect(!wait_res.timed_out);

    // Wait briefly until both interval and event triggers have delivered via queueSend
    var saw_interval = false;
    var saw_event = false;
    for (0..60) |_| {
        var q_res = try cl.queueList(.{ .session_id = sid });
        defer q_res.deinit();
        for (q_res.value) |qi| {
            if (std.mem.endsWith(u8, qi.text, "interval-fired")) saw_interval = true;
            if (std.mem.endsWith(u8, qi.text, "event-fired")) saw_event = true;
        }
        if (saw_interval and saw_event) break;
        io.sleep(.{ .nanoseconds = 25 * std.time.ns_per_ms }, .awake) catch {};
    }
    try std.testing.expect(saw_interval);
    try std.testing.expect(saw_event);
    try std.testing.expect(runner.executedCount() >= 2);
    try std.testing.expectEqual(core.PressureLevel.normal, runner.currentPressure());

    // Hot-reload valid local.jsonc overlay
    try tmp.dir.writeFile(io, .{
        .sub_path = "octoii/local.jsonc",
        .data = "{\"theme\": \"dark\", \"extra\": true}",
    });
    try runner.reloadConfig();
    const cfg_dark = try runner.configJsonAlloc(gpa);
    defer gpa.free(cfg_dark);
    try std.testing.expect(std.mem.indexOf(u8, cfg_dark, "\"dark\"") != null);

    // Hot-reload config containing plaintext OpenAI key MUST fail and preserve prior live config
    try tmp.dir.writeFile(io, .{
        .sub_path = "octoii/local.jsonc",
        .data = "{\"api_key\": \"sk-1234567890abcdefghijklmnop\"}",
    });
    try std.testing.expectError(error.PlaintextSecretDetected, runner.reloadConfig());

    const cfg_preserved = try runner.configJsonAlloc(gpa);
    defer gpa.free(cfg_preserved);
    try std.testing.expect(std.mem.indexOf(u8, cfg_preserved, "\"dark\"") != null);
    try std.testing.expect(std.mem.indexOf(u8, cfg_preserved, "sk-") == null);
}
