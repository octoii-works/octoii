// Unified asynchronous cross-host acceptance driver for Native, C, and WASI (RFC-0001..0006).
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { readFileSync, writeFileSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { WASI } from "node:wasi";

const ABI = 2;
const WIRE = 1;
const JOURNAL = 1;
const THREAD_ID = "00000000000000000000000000000007";
const V1 = "00000000000000000000000000000001";
const V2 = "00000000000000000000000000000002";
const V3 = "00000000000000000000000000000003";
const V9 = "00000000000000000000000000000009";

function cHost(path, shell = false, after = false) {
  const native = path.endsWith("octoii-native-probe");
  const cwd = native ? mkdtempSync(join(tmpdir(), "octoii-")) : undefined;
  if (native) writeFileSync(join(cwd, "config"), "colur");
  const env = { ...process.env };
  if (after) env.OCTOII_TEST_AFTER = "1";
  else delete env.OCTOII_TEST_AFTER;
  const child = spawn(resolve(path), shell ? ["--simulate-shell"] : [], {
    cwd,
    env,
    stdio: ["pipe", "pipe", "inherit"],
  });
  const exit = once(child, "exit");
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  return {
    native,
    conflict() {
      if (native) writeFileSync(join(cwd, "config"), "concurrent");
    },
    async send(stepInput) {
      child.stdin.write((stepInput ? JSON.stringify(stepInput) : "") + "\n");
      const { value, done } = await lines.next();
      assert(!done, `${path} closed without a batch`);
      const data = JSON.parse(value);
      if (!native) return data;
      this.observed = data.observed;
      this.results = data.results;
      return data.batch;
    },
    async close(file) {
      child.stdin.end();
      try {
        assert.deepEqual(await exit, [0, null]);
        if (native && file !== undefined) assert.equal(readFileSync(join(cwd, "config"), "utf8"), file);
      } finally {
        if (native) rmSync(cwd, { recursive: true });
      }
    },
  };
}

async function wasmHost(path, shell = false, after = false) {
  const wasi = new WASI({ version: "preview1", args: [], env: {}, preopens: {} });
  const moduleBytes = readFileSync(path);
  const start = performance.now();
  const { instance } = await WebAssembly.instantiate(moduleBytes, wasi.getImportObject());
  wasi.initialize(instance);
  const startupMs = performance.now() - start;
  const api = instance.exports;
  const symbols = [
    "abi_version", "wire_version", "journal_version",
    "create", "step", "restore", "checkpoint",
    "data", "size",
    "put_blob", "blob_count", "blob_data", "blob_size", "blob_digest",
    "status", "turn", "seq", "destroy", "alloc", "free",
  ];
  assert.deepEqual(
    Object.keys(api).sort(),
    ["_initialize", "memory", ...symbols.map(name => "octoii_" + name)].sort(),
  );
  assert.equal(api.octoii_abi_version(), ABI);
  assert.equal(api.octoii_wire_version(), WIRE);
  assert.equal(api.octoii_journal_version(), JOURNAL);

  const encoder = new TextEncoder();
  const decoder = new TextDecoder("utf8", { fatal: true });
  const bytes = value => encoder.encode(JSON.stringify(value));
  const withBuffer = (data, fn) => {
    const ptr = api.octoii_alloc(data.length);
    assert(ptr);
    try {
      new Uint8Array(api.memory.buffer, ptr, data.length).set(data);
      return fn(ptr, data.length);
    } finally {
      api.octoii_free(ptr, data.length);
    }
  };
  const create = (durable = true) => withBuffer(new Uint8Array(4), out => {
    const setup = bytes({
      v: WIRE,
      threadId: THREAD_ID,
      durable,
      seed: 43,
      beforeToolCall: "mutations",
      afterToolCall: after ? "all" : "none",
      workspace: { shell },
      tools: { shell },
    });
    assert.equal(withBuffer(setup, (p, n) => api.octoii_create(ABI, p, n, out)), 0);
    const handle = new DataView(api.memory.buffer).getUint32(out, true);
    assert(handle);
    return handle;
  });

  // Basic ABI sanity & non-durable cancel check (pure JSON, zero CBOR).
  for (let i = 0; i < 4; ++i) {
    const handle = create(false);
    const input = bytes({ v: WIRE, delivery: { now_ms: 1, data: { command: { prompt: { id: "1", text: "task" } } } } });
    assert.equal(withBuffer(input, (p, n) => api.octoii_step(handle, WIRE, p, n)), 0);
    assert.equal(api.octoii_turn(handle), 1n);
    assert(api.octoii_seq(handle) >= 2n);
    const batchPtr = api.octoii_data(handle, 1);
    assert.equal(new Uint8Array(api.memory.buffer)[batchPtr], 123); // '{'
    const cancel = bytes({ v: WIRE, delivery: { now_ms: 2, data: { command: { cancel: "1" } } } });
    assert.equal(withBuffer(cancel, (p, n) => api.octoii_step(handle, WIRE, p, n)), 0);
    assert.equal(api.octoii_status(handle), 0);
    api.octoii_destroy(handle);
  }

  let h = create(true);
  const batches = [];
  const blobs = new Map();
  const restores = [];
  let peakCheckpoint = 0;
  let lastNow = 0;

  const copy = kind => {
    const p = api.octoii_data(h, kind);
    const n = api.octoii_size(h, kind);
    assert(p && n);
    return new Uint8Array(api.memory.buffer, p, n).slice();
  };

  assert.equal(api.octoii_step(h, WIRE, api.memory.buffer.byteLength - 1, 16), 1);
  assert.equal(api.octoii_step(h, WIRE, 0xfffffff0, 64), 1);
  assert.equal(api.octoii_status(h), 0);

  const driveCommits = now_ms => {
    let out = JSON.parse(decoder.decode(copy(1)));
    while (out.effects.length === 1 && out.effects[0].commit) {
      const c = out.effects[0].commit;
      const bcount = api.octoii_blob_count(h);
      for (let i = 0; i < bcount; ++i) {
        const dp = api.octoii_blob_digest(h, i);
        const bp = api.octoii_blob_data(h, i);
        const bn = api.octoii_blob_size(h, i);
        const dig = decoder.decode(new Uint8Array(api.memory.buffer, dp, 64));
        blobs.set(dig, new Uint8Array(api.memory.buffer, bp, bn).slice());
      }
      batches.push(c.jsonl);
      const ack = bytes({
        v: WIRE,
        delivery: {
          now_ms,
          data: {
            result: {
              committed: {
                ticket: c.ticket,
                expected_seq: c.expected_seq,
                end_seq: c.end_seq,
                digest: c.digest,
              },
            },
          },
        },
      });
      assert.equal(withBuffer(ack, (p, n) => api.octoii_step(h, WIRE, p, n)), 0);
      out = JSON.parse(decoder.decode(copy(1)));
    }
    return out;
  };

  return {
    async send(stepInput) {
      let out;
      if (stepInput) {
        lastNow = stepInput.delivery.now_ms;
        assert.equal(withBuffer(bytes(stepInput), (p, n) => api.octoii_step(h, WIRE, p, n)), 0);
        out = driveCommits(lastNow);
      } else {
        // Export optional rebuildable checkpoint, verify corrupt rejection, then restore from JSONL batches.
        if (api.octoii_checkpoint(h) === 0) {
          peakCheckpoint = Math.max(peakCheckpoint, api.octoii_size(h, 2));
        }
        api.octoii_destroy(h);
        api.memory.grow(1);
        h = create(true);
        for (const data of blobs.values()) {
          withBuffer(new Uint8Array(64), digOut => {
            assert.equal(withBuffer(data, (p, n) => api.octoii_put_blob(h, p, n, digOut)), 0);
          });
        }
        assert.equal(
          withBuffer(bytes({ v: WIRE, checkpoint: "{corrupt", batches: [] }), (p, n) => api.octoii_restore(h, WIRE, p, n)),
          4,
        );
        const req = bytes({ v: WIRE, batches });
        withBuffer(req, (p, n) => {
          const t0 = performance.now();
          const st = api.octoii_restore(h, WIRE, p, n);
          restores.push(performance.now() - t0);
          assert.equal(st, 0);
        });
        out = driveCommits(lastNow);
      }
      const savedBatch = copy(1);
      assert.equal(withBuffer(bytes({}), (p, n) => api.octoii_step(h, 9, p, n)), 2);
      assert.deepEqual(copy(1), savedBatch);
      await new Promise(resolve => setImmediate(resolve));
      return out;
    },
    async close() {
      assert.equal(api.octoii_status(h), 0);
      if (process.env.OCTOII_MEASURE) {
        console.log(JSON.stringify({ startupMs, linearBytes: api.memory.buffer.byteLength, peakCheckpoint, restoreMs: restores }));
      }
      api.octoii_destroy(h);
    },
  };
}

const recorded = process.env.OCTOII_MODEL_TRACE
  ? JSON.parse(readFileSync(process.env.OCTOII_MODEL_TRACE, "utf8")) : null;
const versions = { before: V1, after: V2, conflict: V3 };
const traces = new Map();

function mkDelivery(now_ms, kind, payload) {
  return { v: WIRE, delivery: { now_ms, data: { [kind]: payload } } };
}

function findEffect(batch, tag) {
  return batch.effects.find(e => e[tag] !== undefined)?.[tag];
}

function findEmit(batch, tag) {
  return batch.effects.find(e => e.emit && e.emit[tag] !== undefined)?.emit[tag];
}

async function runCore(host, script, conflict, cancel) {
  const trace = [];
  const send = async stepInput => {
    const batch = await host.send(stepInput);
    trace.push({ stepInput, batch });
    return batch;
  };
  let time = 0;
  let reads = 0;
  let writes = 0;
  let version = versions.before;
  let file = "colur";
  const cmd = payload => send(mkDelivery(++time, "command", payload));
  const res = payload => send(mkDelivery(++time, "result", payload));
  const respond = (ticket, value) => res({ model_response: { ticket, value } });
  const tool = (ticket, value) => res({ tool_result: { ticket, value } });
  const call = (name, args) => ({ calls: [{ name, arguments: JSON.stringify(args) }] });
  const read = call("read", { path: "config" });
  const code = `const r = await tools.read({path:"config"});
    await tools.edit({path:"config",version:r.structuredContent.version,old:"colur",new:"colour"});
    return (await tools.read({path:"config"})).structuredContent.text`;

  const first = await cmd({ prompt: { id: "1", text: "Read config, fix the typo and verify it." } });
  const req0 = findEffect(first, "model");
  assert.equal(req0.tools.shell, false);
  const original = findEffect(await respond(req0.ticket, script ? (recorded?.script[0] ?? call("execute", { code })) : (recorded?.direct[0] ?? read)), "tool");
  assert.equal(original.action.read.path, "config");
  if (host.native) {
    assert.equal(host.observed.text, file);
    version = versions.before = host.observed.version;
  }
  const edit = { path: "config", version, old: "colur", new: "colour" };
  reads++;
  let result = await tool(original.ticket, { outcome: "ok", text: file, version });
  if (!script) result = await respond(findEffect(result, "model").ticket, recorded?.direct[1] ?? call("edit", edit));
  assert.equal(result.status, "waiting");
  const hook = findEffect(result, "hook");
  assert.equal(hook.stage, "before");
  assert.deepEqual(hook.call.action.edit, edit);
  if (conflict) {
    host.conflict?.();
    version = versions.conflict;
    file = "concurrent";
  }
  const resumed = await send(null);
  assert.deepEqual(findEffect(resumed, "hook"), hook);
  const dispatch = findEffect(await res({ hook_resolved: { ticket: hook.call.ticket, outcome: "proceed" } }), "tool");
  assert.deepEqual(dispatch.action.edit, edit);
  if (version === dispatch.action.edit.version) {
    writes++;
    file = file.replace(edit.old, edit.new);
    if (host.native) {
      assert.equal(host.observed.outcome, "ok");
      versions.after = host.observed.version;
    }
    version = versions.after;
  } else if (host.native) {
    assert.equal(host.observed.outcome, "failed");
    assert.equal(host.observed.text, "VersionConflict");
  }
  if (cancel) {
    const stopping = await cmd({ cancel: "1" });
    assert.equal(stopping.status, "waiting");
    assert.deepEqual(stopping.effects, [{ cancel: dispatch.ticket }]);
  }
  // Crash after applying the mutation, before returning its result: must reconcile, never re-dispatch!
  const unknown = await send(null);
  assert.equal(unknown.status, "waiting");
  assert.equal(unknown.effects.length, 1);
  assert.equal(unknown.effects[0].tool.reconcile, true);
  assert.deepEqual(unknown.effects[0].tool.ticket, dispatch.ticket);
  assert.deepEqual(unknown.reconcile.ticket, dispatch.ticket);

  result = await tool(dispatch.ticket, conflict
    ? { outcome: "failed", text: "VersionConflict" }
    : { outcome: "ok", version });
  if (cancel) {
    assert.equal(result.status, "idle");
    assert.equal(findEmit(result, "turn_finished").outcome, "cancelled");
    assert.deepEqual((await tool(dispatch.ticket, { outcome: "ok", version })).effects, []);
  } else {
    if (!conflict) {
      if (!script) result = await respond(findEffect(result, "model").ticket, recorded?.direct[2] ?? read);
      const verification = findEffect(result, "tool");
      assert.equal(verification.action.read.path, "config");
      if (host.native) {
        assert.equal(host.observed.text, file);
        assert.equal(host.observed.version, version);
      }
      reads++;
      result = await tool(verification.ticket, { outcome: "ok", text: file, version });
    }
    const request = findEffect(result, "model");
    const last = request.messages.at(-1).result.value;
    assert.equal(last.outcome, conflict ? "failed" : "ok");
    if (conflict) assert.match(last.text, /VersionConflict/);
    else assert.equal(script ? JSON.parse(last.text) : last.text, "colour");
    const final = await respond(request.ticket, { text: conflict ? "Conflict" : "Verified. Shell unavailable." });
    assert.equal(findEmit(final, "turn_finished").outcome, "ok");
  }
  assert.equal(writes, conflict ? 0 : 1);
  assert.equal(reads, conflict || cancel ? 1 : 2);
  assert.equal(file, conflict ? "concurrent" : "colour");
  await host.close(file);
  const key = JSON.stringify({ script, conflict, cancel });
  if (traces.has(key)) assert.deepEqual(trace, traces.get(key));
  else traces.set(key, trace);
  return { reads, writes, file, edit: dispatch.action.edit };
}

// Run native host first so exact disk FileVersions are captured for C and WASI replay.
const paths = process.argv.slice(2).sort((a, b) =>
  Number(b.endsWith("octoii-native-probe")) - Number(a.endsWith("octoii-native-probe")));
assert(paths.length > 0, "pass at least one host executable or Wasm module");

const expected = new Map();
for (const path of paths) {
  for (const script of [false, true]) {
    for (const [conflict, cancel] of [[false, false], [true, false], [false, true]]) {
      const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
      const result = await runCore(host, script, conflict, cancel);
      const scenario = cancel ? "cancel" : conflict ? "conflict" : "success";
      if (expected.has(scenario)) assert.deepEqual(result, expected.get(scenario));
      else expected.set(scenario, result);
      console.log(path, script ? "script" : "direct", scenario, JSON.stringify(result));
    }
  }
}

// Retry timer, stale result and guidance preservation across restart.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  const cmd = async (now_ms, payload) => {
    const out = await host.send(mkDelivery(now_ms, "command", payload));
    trace.push(out);
    return out.effects;
  };
  const res = async (now_ms, payload) => {
    const out = await host.send(mkDelivery(now_ms, "result", payload));
    trace.push(out);
    return out.effects;
  };
  const restart = async () => {
    const out = await host.send(null);
    trace.push(out);
    return out.effects;
  };
  const first = (await cmd(1, { prompt: { id: "1", text: "request" } }))[1].model;
  const failure = { ticket: first.ticket, reason: "rate_limit", retry_after_ms: 500, usage: { input: 7 } };
  const wait = (await res(2, { model_failed: failure }))[0].timer;
  assert.equal(wait.due_ms, 502);
  assert.equal(wait.ticket.attempt, 2);
  assert.deepEqual(await res(3, { model_failed: failure }), []);
  assert.deepEqual(await restart(), [{ timer: wait }]);
  const guidance = { prompt: { id: "2", text: "follow-up" } };
  assert.deepEqual(await cmd(10, guidance), await cmd(11, guidance));
  assert.deepEqual(await res(501, { timer_fired: wait }), []);
  const retry = (await res(502, { timer_fired: wait }))[0].model;
  assert.deepEqual(retry.messages, first.messages);
  assert.deepEqual(await res(503, { model_response: { ticket: first.ticket, value: { text: "late" } } }), []);
  const next = (await res(504, { model_response: { ticket: retry.ticket, value: { text: "answer" } } }))[0].model;
  assert.equal(next.messages.length, 3);
  assert.equal(next.messages[2].user.text, "follow-up");
  const end = await res(505, { model_response: { ticket: next.ticket, value: { text: "done" } } });
  assert.equal(end[0].emit.turn_finished.outcome, "ok");
  await host.close("colur");
  if (traces.has("retry")) assert.deepEqual(trace, traces.get("retry"));
  else traces.set("retry", trace);
  console.log(path, "retry timer, stale result and guidance OK");
}

// Offline hook + policy revocation across restarts.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  let time = 0;
  const cmd = async payload => {
    const out = await host.send(mkDelivery(++time, "command", payload));
    trace.push(out);
    return out;
  };
  const res = async payload => {
    const out = await host.send(mkDelivery(++time, "result", payload));
    trace.push(out);
    return out;
  };
  const restart = async () => {
    const out = await host.send(null);
    trace.push(out);
    return out;
  };
  const first = findEffect(await cmd({ prompt: { id: "1", text: "Fix typo" } }), "model");
  const edit = { path: "config", version: versions.before, old: "colur", new: "colour" };
  const value = { calls: [{ name: "edit", arguments: JSON.stringify(edit) }] };
  const hook = findEffect(await res({ model_response: { ticket: first.ticket, value } }), "hook");
  for (let i = 0; i < 2; ++i) {
    const restored = await restart();
    assert.equal(restored.status, "waiting");
    assert.deepEqual(restored.effects, [{ hook }]);
  }
  const revoked = await cmd({ configure: { tools: { edit: false } } });
  assert.deepEqual(revoked.effects[0], { cancel: hook.call.ticket });
  const request = findEffect(revoked, "model");
  assert.equal(request.tools.edit, false);
  assert.equal(request.messages.at(-1).result.value.rejection, "disabled");
  assert.deepEqual((await res({ hook_resolved: { ticket: hook.call.ticket, outcome: "proceed" } })).effects, []);
  const end = await res({ model_response: { ticket: request.ticket, value: { text: "Edit disabled." } } });
  assert.equal(end.status, "idle");
  await host.close("colur");
  if (traces.has("revoke")) assert.deepEqual(trace, traces.get("revoke"));
  else traces.set("revoke", trace);
  console.log(path, "offline hook and revocation OK");
}

// Simulated authorized shell dispatch + cancel reconciliation across restarts.
for (const path of paths.filter(p => !p.endsWith("octoii-native-probe"))) {
  const host = path.endsWith(".wasm") ? await wasmHost(path, true) : cHost(path, true);
  let time = 0;
  const cmd = payload => host.send(mkDelivery(++time, "command", payload));
  const res = payload => host.send(mkDelivery(++time, "result", payload));
  const first = findEffect(await cmd({ prompt: { id: "1", text: "Run check" } }), "model");
  const value = { calls: [{ name: "shell", arguments: JSON.stringify({ command: "printf ok" }) }] };
  const hook = findEffect(await res({ model_response: { ticket: first.ticket, value } }), "hook");
  const dispatch = findEffect(await res({ hook_resolved: { ticket: hook.call.ticket, outcome: "proceed" } }), "tool");
  assert.equal(dispatch.action.shell.command, "printf ok");
  assert.deepEqual((await cmd({ cancel: "1" })).effects, [{ cancel: dispatch.ticket }]);
  for (let i = 0; i < 2; ++i) {
    const unknown = await host.send(null);
    assert.equal(unknown.effects.length, 1);
    assert.equal(unknown.effects[0].tool.reconcile, true);
    assert.deepEqual(unknown.effects[0].tool.ticket, dispatch.ticket);
    assert.deepEqual((await res({ model_response: { ticket: first.ticket, value } })).effects, []);
  }
  const end = await res({ tool_result: { ticket: dispatch.ticket, value: { outcome: "ok", text: "ok" } } });
  assert.equal(findEmit(end, "turn_finished").outcome, "cancelled");
  await host.close();
  console.log(path, "cancelled shell reconciliation OK");
}

// Parallel reads + B completes + steering commits B + restart replays only A!
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  let time = 0;
  const cmd = async payload => {
    const out = await host.send(mkDelivery(++time, "command", payload));
    trace.push(out);
    return out;
  };
  const res = async payload => {
    const out = await host.send(mkDelivery(++time, "result", payload));
    trace.push(out);
    return out;
  };
  const restart = async () => {
    const out = await host.send(null);
    trace.push(out);
    return out;
  };
  const first = findEffect(await cmd({ prompt: { id: "1", text: "inspect" } }), "model");
  const read = { name: "read", arguments: JSON.stringify({ path: "config" }) };
  const calls = (await res({ model_response: { ticket: first.ticket, value: { calls: [read, read] } } })).effects;
  assert.equal(calls.length, 2);
  const [a, b] = calls.map(e => e.tool.ticket);
  assert.notEqual(a.operation, b.operation);
  const reply = (ticket, text) => ({ tool_result: { ticket, value: { outcome: "ok", text } } });
  // Complete B in memory, then steering prompt commits [model_response, tool_finished(B), input_accepted(2)].
  assert.deepEqual((await res(reply(b, "B"))).effects, []);
  const steer = await cmd({ prompt: { id: "2", text: "queued during reads" } });
  assert.equal(findEmit(steer, "input_accepted").turn, "1");
  // Restart: B is durable; only A retries with attempt + 1!
  const resumed = (await restart()).effects;
  assert.equal(resumed.length, 1);
  const retry = resumed[0].tool.ticket;
  assert.deepEqual(retry, { ...a, attempt: a.attempt + 1 });
  assert.deepEqual((await res(reply(a, "late A"))).effects, []);
  assert.deepEqual((await res(reply(b, "late B"))).effects, []);
  const next = findEffect(await res(reply(retry, "A")), "model");
  assert.equal(next.messages.length, 6);
  for (const [index, ticket, text] of [[1, a, "A"], [3, b, "B"]]) {
    assert.equal(next.messages[index].call.id, ticket.operation);
    assert.equal(next.messages[index + 1].result.id, ticket.operation);
    assert.equal(next.messages[index + 1].result.value.text, text);
  }
  assert.equal(next.messages[5].user.text, "queued during reads");
  const done1 = await res({ model_response: { ticket: next.ticket, value: { text: "done" } } });
  assert.equal(findEmit(done1, "turn_finished").turn, "1");
  // Next turn starts with TurnId == InputId ("3")!
  const second = await cmd({ prompt: { id: "3", text: "another turn" } });
  assert.equal(findEmit(second, "input_accepted").turn, "3");
  const done2 = await res({ model_response: { ticket: findEffect(second, "model").ticket, value: { text: "complete" } } });
  assert.equal(findEmit(done2, "turn_finished").turn, "3");
  await host.close("colur");
  if (traces.has("queue")) assert.deepEqual(trace, traces.get("queue"));
  else traces.set("queue", trace);
  console.log(path, "parallel steering, restart, TurnId==InputId and late callbacks OK");
}

// Result hook (after_tool_call) cancellation and nested history://<seq> transformation.
for (const path of paths) {
  const host = await (path.endsWith(".wasm") ? wasmHost : cHost)(path, false, true);
  const trace = [];
  let clock = 0;
  const cmd = async payload => {
    const out = await host.send(mkDelivery(++clock, "command", payload));
    trace.push(out);
    return out;
  };
  const res = async payload => {
    const out = await host.send(mkDelivery(++clock, "result", payload));
    trace.push(out);
    return out;
  };
  const restart = async () => {
    const out = await host.send(null);
    trace.push(out);
    return out;
  };
  const req1 = findEffect(await cmd({ prompt: { id: "1", text: "Check config" } }), "model");
  const call = { name: "read", arguments: JSON.stringify({ path: "config" }) };
  const calls = (await res({ model_response: { ticket: req1.ticket, value: { calls: [call] } } })).effects;
  const tkt = calls[0].tool.ticket;
  const value = { outcome: "ok", version: V9, text: "raw fixture", output_path: "/tmp/raw.log" };
  const afterHook = findEffect(await res({ tool_result: { ticket: tkt, value } }), "hook");
  assert.equal(afterHook.stage, "after");
  assert.equal(afterHook.actual.output_path, value.output_path);
  assert.deepEqual(findEffect(await restart(), "hook"), afterHook);
  const cancelled = await cmd({ cancel: "1" });
  assert.equal(findEmit(cancelled, "turn_finished").outcome, "cancelled");
  assert.deepEqual((await res({ transformed: { ticket: tkt, text: "late" } })).effects, []);

  const next = findEffect(await cmd({ prompt: { id: "2", text: "Continue" } }), "model");
  const results = next.messages.filter(m => m.result).map(m => m.result.value);
  assert.equal(results.length, 1);
  assert.equal(results[0].outcome, "ok");
  assert.equal(results[0].version, V9);
  assert.equal(results[0].text, "");
  assert.equal(results[0].output_path, undefined);

  const code = `const original = await tools.read({path:"history://1"});
    return original.content[0].text;`;
  const child = findEffect(
    await res({ model_response: { ticket: next.ticket, value: { calls: [{ name: "execute", arguments: JSON.stringify({ code }) }] } } }),
    "hook",
  );
  assert.equal(child.stage, "after");
  assert.equal(child.actual.text, "Check config");
  assert.deepEqual(findEffect(await restart(), "hook"), child);
  const parent = findEffect(await res({ transformed: { ticket: child.call.ticket, text: "shown" } }), "hook");
  assert.equal(parent.actual.text, '"shown"');
  assert.equal(parent.call.ticket.operation, child.call.parent);
  assert.deepEqual(findEffect(await restart(), "hook"), parent);
  assert.deepEqual((await res({ transformed: { ticket: child.call.ticket, text: "late" } })).effects, []);
  const final = findEffect(await res({ transformed: { ticket: parent.call.ticket, text: "final" } }), "model");
  assert.equal(final.messages.at(-1).result.value.text, "final");
  assert.equal(final.messages.at(-1).result.id, child.call.parent);
  await res({ model_response: { ticket: final.ticket, value: { text: "Done" } } });
  await host.close("colur");
  if (traces.has("after")) assert.deepEqual(trace, traces.get("after"));
  else traces.set("after", trace);
  console.log(path, "restored result hook cancellation and nested history:// transformations OK");
}

// Job slice timer, stale timer rejection, recovery and cancellation.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  let now = 0;
  const cmd = async payload => {
    const out = await host.send(mkDelivery(++now, "command", payload));
    trace.push(out);
    return out;
  };
  const res = async payload => {
    const out = await host.send(mkDelivery(++now, "result", payload));
    trace.push(out);
    return out;
  };
  const restart = async () => {
    const out = await host.send(null);
    trace.push(out);
    return out;
  };
  const request = findEffect(await cmd({ prompt: { id: "1", text: "slice" } }), "model");
  const code = `const first=tools.read({path:"config"});
    for(let i=0;i<270;i++) await 0;
    const r=await first;
    for(let i=0;i<150;i++) await 1;
    return r.structuredContent.text`;
  const calls = [{ name: "execute", arguments: JSON.stringify({ code }) }];
  const first = findEffect(await res({ model_response: { ticket: request.ticket, value: { calls } } }), "timer");
  assert.equal(first.jobs, 128);
  assert.deepEqual((await restart()).effects, [{ timer: first }]);
  const second = findEffect(await res({ timer_fired: first }), "timer");
  assert.equal(second.jobs, 256);
  assert.deepEqual((await res({ timer_fired: first })).effects, []);
  const read = findEffect(await res({ timer_fired: second }), "tool");
  assert.equal(read.action.read.path, "config");
  const third = findEffect(await res({ tool_result: { ticket: read.ticket, value: { outcome: "ok", text: "colur" } } }), "timer");
  assert.equal(third.jobs, 384);
  assert.deepEqual((await restart()).effects, [{ timer: third }]);
  const next = findEffect(await res({ timer_fired: third }), "model");
  assert.equal(next.messages.at(-1).result.value.text, '"colur"');
  await res({ model_response: { ticket: next.ticket, value: { text: "ok" } } });
  const again = findEffect(await cmd({ prompt: { id: "2", text: "cancel" } }), "model");
  const timer = findEffect(await res({ model_response: { ticket: again.ticket, value: { calls } } }), "timer");
  const cancelled = await cmd({ cancel: "2" });
  assert.equal(findEmit(cancelled, "turn_finished").outcome, "cancelled");
  assert.deepEqual((await res({ timer_fired: timer })).effects, []);
  await host.close("colur");
  if (traces.has("jobs")) assert.deepEqual(trace, traces.get("jobs"));
  else traces.set("jobs", trace);
  console.log(path, "job slice, stale timer, recovery and cancellation OK");
}

// Deferred model switch, frozen retry, and cross-provider encrypted reasoning isolation.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  let now = 0;
  const cmd = async payload => {
    const out = await host.send(mkDelivery(++now, "command", payload));
    trace.push(out);
    return out;
  };
  const res = async payload => {
    const out = await host.send(mkDelivery(++now, "result", payload));
    trace.push(out);
    return out;
  };
  const restart = async () => {
    const out = await host.send(null);
    trace.push(out);
    return out;
  };
  const initial = findEffect(await cmd({ prompt: { id: "1", text: "first" } }), "model");
  const origModel = initial.model;
  const tools = initial.tools;
  const otherModel = {
    name: "other/model",
    provider: { name: "other", version: 2, protocol: "responses" },
    capabilities: { image_input: false, tools: true },
  };
  assert.equal(initial.config_revision, 0);
  await cmd({ configure: { tools, model: otherModel } });
  assert.equal(findEmit(await cmd({ prompt: { id: "2", text: "second" } }), "input_accepted").turn, "1");
  const backoff = findEffect(await res({ model_failed: { ticket: initial.ticket, reason: "temporary" } }), "timer");
  assert.deepEqual((await restart()).effects, [{ timer: backoff }]);
  now = backoff.due_ms;
  const retry = findEffect(await res({ timer_fired: backoff }), "model");
  assert.equal(retry.model.name, origModel.name);
  assert.equal(retry.config_revision, 0);
  assert.deepEqual(retry.messages, initial.messages);

  const value = {
    text: "plain",
    items: [
      { index: 0, kind: "reasoning", encrypted_content: "opaque-A", parts: [] },
      { index: 1, kind: "message", parts: [{ kind: "text", text: "plain" }] },
    ],
    calls: [{ name: "read", arguments: JSON.stringify({ path: "config" }) }],
    origins: [{ protocol: "responses", call_id: "only-A" }],
  };
  const read = findEffect(await res({ model_response: { ticket: retry.ticket, value } }), "tool");
  const next = findEffect(await res({ tool_result: { ticket: read.ticket, value: { outcome: "ok", text: "colur" } } }), "model");
  assert.equal(next.model.name, otherModel.name);
  assert.equal(next.config_revision, 1);
  assert.equal(next.messages.at(-1).user.text, "second");
  assert.equal(next.messages[1].assistant, "plain");
  assert(!JSON.stringify(next.messages).includes("opaque-A"));
  assert(!JSON.stringify(next.messages).includes("only-A"));
  const resumed = findEffect(await restart(), "model");
  assert.equal(resumed.model.name, otherModel.name);
  assert.equal(resumed.config_revision, 1);
  assert.deepEqual(resumed.messages, next.messages);
  await cmd({ configure: { tools, model: origModel } });
  await cmd({ prompt: { id: "3", text: "third" } });
  const again = findEffect(await res({ model_response: { ticket: resumed.ticket, value: { text: "B" } } }), "model");
  assert.equal(again.model.name, origModel.name);
  assert.equal(again.config_revision, 2);
  assert.equal(again.messages[1].reply.items[0].encrypted_content, "opaque-A");
  assert.equal(again.messages[2].call.origin.call_id, "only-A");
  assert.equal(again.messages.at(-1).user.text, "third");
  assert.equal(findEmit(await res({ model_response: { ticket: again.ticket, value: { text: "complete" } } }), "turn_finished").turn, "1");
  await host.close("colur");
  if (traces.has("binding")) assert.deepEqual(trace, traces.get("binding"));
  else traces.set("binding", trace);
  console.log(path, "deferred model switch, frozen retry and provider projection OK");
}

// An identical fragment at the next sequence is meaningful. A retransmission
// at the previous sequence is not. Compare the entire observable trace.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const first = await host.send(mkDelivery(1, "command", { prompt: { id: "1", text: "Echo" } }));
  const ticket = findEffect(first, "model").ticket;
  const trace = [first];
  const fragment = async (sequence, event) => {
    const result = await host.send(mkDelivery(2 + sequence, "result", { model_stream: { ticket, sequence, event } }));
    trace.push(result);
    return result;
  };
  const delta = { delta: { index: 0, part: { kind: "text" }, text: "ha" } };
  await fragment(0, { began: { index: 0, item: { kind: "message" } } });
  assert.equal(findEmit(await fragment(1, delta), "text_delta").text, "ha");
  assert.deepEqual((await fragment(1, delta)).effects, []);
  assert.equal(findEmit(await fragment(2, delta), "text_delta").text, "ha");
  await fragment(3, { ended: { index: 0 } });
  const end = await fragment(4, { finished: { status: "completed" } });
  assert.equal(findEmit(end, "turn_finished").text, "haha");
  await host.close("colur");
  if (traces.has("fragments")) assert.deepEqual(trace, traces.get("fragments"));
  else traces.set("fragments", trace);
  console.log(path, "stream retransmission and repeated text OK");
}

// The second edit has identical arguments but a separate operation. Replaying
// the first completion must never satisfy it or repeat its mutation.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  let time = 0;
  const send = async (kind, data) => {
    const batch = await host.send(data ? mkDelivery(++time, kind, data) : null);
    trace.push(batch);
    return batch;
  };
  const answer = data => send("result", data);
  const proceed = ticket => answer({ hook_resolved: { ticket, outcome: "proceed" } });
  const initial = await send("command", { prompt: { id: "1", text: "Repeat edit" } });
  const edit = { path: "config", version: versions.before, old: "colur", new: "colour" };
  const code = `const edit = ${JSON.stringify(edit)};
    await tools.edit(edit);
    try { await tools.edit(edit); } catch { return "conflict"; }
    return "unexpected success";`;
  const value = { calls: [{ name: "execute", arguments: JSON.stringify({ code }) }] };
  const first = await answer({ model_response: { ticket: findEffect(initial, "model").ticket, value } });
  const a = findEffect(first, "hook").call;
  const original = findEffect(await proceed(a.ticket), "tool");
  assert.deepEqual(original.action.edit, edit);
  if (host.native) assert.equal(host.observed.outcome, "ok");
  const saved = { tool_result: { ticket: original.ticket, value: { outcome: "ok", version: versions.after } } };
  const before = await answer(saved);
  const b = findEffect(before, "hook").call;
  assert.notEqual(a.ticket.operation, b.ticket.operation);
  assert.deepEqual((await send()).effects, before.effects.filter(e => e.hook));
  assert.deepEqual((await proceed(a.ticket)).effects, []);
  assert.deepEqual((await answer(saved)).effects, []);
  const repeated = findEffect(await proceed(b.ticket), "tool");
  assert.deepEqual(repeated.action, original.action);
  assert.notEqual(repeated.ticket.operation, original.ticket.operation);
  if (host.native) assert.equal(host.observed.text, "VersionConflict");
  const failed = { outcome: "failed", text: "VersionConflict" };
  const next = findEffect(await answer({ tool_result: { ticket: repeated.ticket, value: failed } }), "model");
  assert.match(next.messages.at(-1).result.value.text, /conflict/);
  await answer({ model_response: { ticket: next.ticket, value: { text: "Done" } } });
  await host.close("colour");
  if (traces.has("serial")) assert.deepEqual(trace, traces.get("serial"));
  else traces.set("serial", trace);
  console.log(path, "identical serial edits across restart OK");
}
