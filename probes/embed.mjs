// One asynchronous virtual workspace driver for the C executable and WASI reactor.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { readFileSync, writeFileSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { WASI } from "node:wasi";

function cHost(path, shell = false) {
  const native = path.endsWith("octoii-native-probe");
  const cwd = native ? mkdtempSync(join(tmpdir(), "octoii-")) : undefined;
  if (native) writeFileSync(join(cwd, "config"), "colur");
  const child = spawn(resolve(path), shell ? ["--simulate-shell"] : [], { cwd, stdio: ["pipe", "pipe", "inherit"] });
  const exit = once(child, "exit");
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  return {
    native,
    conflict() {
      if (native) writeFileSync(join(cwd, "config"), "concurrent");
    },
    async send(event) {
      child.stdin.write((event ? JSON.stringify(event) : "") + "\n");
      const { value, done } = await lines.next();
      assert(!done, "C host closed without a batch");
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
        if (native) assert.equal(readFileSync(join(cwd, "config"), "utf8"), file);
      } finally {
        if (native) rmSync(cwd, { recursive: true });
      }
    },
  };
}

async function wasmHost(path, shell = false) {
  const wasi = new WASI({ version: "preview1", args: [], env: {}, preopens: {} });
  const moduleBytes = readFileSync(path);
  const start = performance.now();
  const { instance } = await WebAssembly.instantiate(moduleBytes, wasi.getImportObject());
  wasi.initialize(instance);
  const startupMs = performance.now() - start;
  const api = instance.exports;
  const symbols = ["abi_version", "wire_version", "create", "step", "restore", "data",
    "size", "status", "turn", "destroy", "alloc", "free"];
  assert.deepEqual(Object.keys(api).sort(),
    ["_initialize", "memory", ...symbols.map(name => "octoii_" + name)].sort());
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
  const create = () => withBuffer(new Uint8Array(4), out => {
    const setup = bytes({ v: 2, id: 7, options: { seed: 43, before_tool_call: "mutations", tools: {shell} } });
    assert.equal(withBuffer(setup, (p,n) => api.octoii_create(1,p,n,out)), 0);
    const handle = new DataView(api.memory.buffer).getUint32(out, true);
    assert(handle);
    return handle;
  });
  assert.equal(api.octoii_abi_version(), 1);
  assert.equal(api.octoii_wire_version(), 2);
  for (let i = 0; i < 16; ++i) {
    const handle = create();
    const input = bytes({v:2,event:{now_ms:1,data:{input:{id:1,text:"task"}}}});
    assert.equal(withBuffer(input, (p,n) => api.octoii_step(handle,2,1,p,n)), 0);
    assert.equal(api.octoii_turn(handle), 1n);
    const batch = api.octoii_data(handle,1);
    withBuffer(Uint8Array.of(0x82,2,0x82,2,0x82,8,1), (p,n) => {
      assert.equal(api.octoii_step(handle,2,2,p,n-1), 3);
      assert.equal(api.octoii_data(handle,1), batch);
      assert.equal(new Uint8Array(api.memory.buffer)[batch], 123);
      assert.equal(api.octoii_step(handle,2,2,p,n), 0);
    });
    assert.equal(api.octoii_status(handle), 0);
    api.octoii_destroy(handle);
  }
  let h = create();
  const restores = [];
  let peakSnapshot = 0;
  const copy = kind => {
    const p = api.octoii_data(h, kind);
    const n = api.octoii_size(h, kind);
    assert(p && n);
    return new Uint8Array(api.memory.buffer, p, n).slice();
  };
  assert.equal(api.octoii_step(h, 2, 1, api.memory.buffer.byteLength - 1, 16), 1);
  assert.equal(api.octoii_step(h, 2, 1, 0xfffffff0, 64), 1);
  assert.equal(api.octoii_status(h), 0);
  return {
    async send(event) {
      if (event) {
        assert.equal(withBuffer(bytes(event), (p,n) => api.octoii_step(h, 2, 1, p,n)), 0);
      } else {
        const snapshot = copy(2);
        peakSnapshot = Math.max(peakSnapshot, snapshot.length);
        api.octoii_destroy(h);
        api.memory.grow(1);
        h = create();
        const bad = snapshot.slice();
        bad[bad.length - 1] ^= 1;
        assert.equal(withBuffer(bad, (p,n) => api.octoii_restore(h, 2, 1,p,n)), 4);
        withBuffer(snapshot, (p,n) => {
          const start = performance.now();
          const status = api.octoii_restore(h, 2, 1,p,n);
          restores.push(performance.now() - start);
          assert.equal(status, 0);
        });
      }
      peakSnapshot = Math.max(peakSnapshot, api.octoii_size(h, 2));
      const batch = copy(1);
      assert.equal(withBuffer(bytes({}), (p,n) => api.octoii_step(h, 9, 1,p,n)), 2);
      assert.deepEqual(copy(1), batch);
      await new Promise(resolve => setImmediate(resolve));
      return JSON.parse(decoder.decode(batch));
    },
    async close() {
      assert.equal(api.octoii_status(h), 0);
      if (process.env.OCTOII_MEASURE) {
        console.log(JSON.stringify({ startupMs, linearBytes: api.memory.buffer.byteLength, peakSnapshot, restoreMs: restores }));
      }
      api.octoii_destroy(h);
    },
  };
}

const versions = {before:1, after:2};
const traces = new Map();
async function run(host, script, conflict, cancel) {
  const trace = [];
  const send = async event => {
    const batch = await host.send(event);
    trace.push({ event, batch });
    return batch;
  };
  let time = 0;
  let reads = 0;
  let writes = 0;
  let version = versions.before;
  let file = "colur";
  const step = data => send({ v: 2, event: { now_ms: ++time, data } });
  const respond = (ticket, value) => step({ response: { ticket, value } });
  const tool = (ticket, value) => step({ tool_result: { ticket, value } });
  const call = (name, args) => ({ calls: [{ name, arguments: JSON.stringify(args) }] });
  const read = call("read", { path: "config" });
  const code = `const r = await tools.read({path:"config"});
    await tools.edit({path:"config",version:r.structuredContent.version,old:"colur",new:"colour"});
    return (await tools.read({path:"config"})).structuredContent.text`;

  const invoke = batch => {
    assert.equal(batch.effects.length, 1);
    return batch.effects[0].invoke_tool;
  };
  const first = await step({ input: { id:1, text:"Read config, fix the typo and verify it." } });
  assert.equal(first.effects[1].request_model.tools.shell, false);
  const original = invoke(await respond(first.effects[1].request_model.ticket,
    script ? call("execute", {code}) : read));
  assert.equal(original.action.read.path, "config");
  if (host.native) {
    assert.equal(host.observed.text, file);
    version = versions.before = host.observed.version;
  }
  const edit = { path:"config", version, old:"colur", new:"colour" };
  reads++;
  let result = await tool(original.ticket, { outcome:"ok", text:file, version });
  if (!script) result = await respond(result.effects[0].request_model.ticket, call("edit", edit));
  assert.equal(result.status, "waiting");
  const hook = result.effects[0].run_hook;
  assert.deepEqual(hook.action.edit, edit);
  if (conflict) { host.conflict?.(); version++; file = "concurrent"; }
  const resumed = await send(null);
  assert.deepEqual(resumed.effects[0].run_hook, hook);
  const dispatch = invoke(await step({ hook_resolved: { ticket:hook.ticket, outcome:"proceed" } }));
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
    const stopping = await step({ cancel: 1 });
    assert.equal(stopping.status, "waiting");
    assert.deepEqual(stopping.effects, [{ cancel_operation: dispatch.ticket }]);
  }
  // Crash after applying the mutation, before returning its result.
  const unknown = await send(null);
  assert.deepEqual(unknown.effects, []);
  assert.deepEqual(unknown.reconcile, dispatch);
  result = await tool(dispatch.ticket, conflict
    ? {outcome:"failed",text:"VersionConflict"} : {outcome:"ok",version});
  if (cancel) {
    assert.equal(result.status, "idle");
    assert.equal(result.effects[0].finished.outcome, "cancelled");
    assert.deepEqual((await tool(dispatch.ticket, {outcome:"ok",version})).effects, []);
  } else {
    if (!conflict) {
      if (!script) result = await respond(result.effects[0].request_model.ticket, read);
      const verification = invoke(result);
      assert.equal(verification.action.read.path, "config");
      if (host.native) {
        assert.equal(host.observed.text, file);
        assert.equal(host.observed.version, version);
      }
      reads++;
      result = await tool(verification.ticket, {outcome:"ok",text:file,version});
    }
    const request = result.effects[0].request_model;
    const last = request.messages.at(-1).result.value;
    assert.equal(last.outcome, conflict ? "failed" : "ok");
    if (conflict) assert.match(last.text, /VersionConflict/);
    else assert.equal(script ? JSON.parse(last.text) : last.text, "colour");
    const final = await respond(request.ticket, {text:conflict ? "Conflict" : "Verified. Shell unavailable."});
    assert.equal(final.effects[0].finished.outcome, "ok");
  }
  assert.equal(writes, conflict ? 0 : 1);
  assert.equal(reads, conflict || cancel ? 1 : 2);
  assert.equal(file, conflict ? "concurrent" : "colour");
  await host.close(file);
  const key = JSON.stringify({script, conflict, cancel});
  if (traces.has(key)) assert.deepEqual(trace, traces.get(key));
  else traces.set(key, trace);
  return { reads, writes, file, edit:dispatch.action.edit };
}

// Run the disk-backed host first to obtain its exact file versions for replay.
const paths = process.argv.slice(2).sort((a,b) =>
  Number(b.endsWith("octoii-native-probe")) - Number(a.endsWith("octoii-native-probe")));
assert(paths.length > 0, "pass at least one host executable or Wasm module");
const expected = new Map();
for (const path of paths) {
  for (const script of [false,true]) for (const [conflict,cancel] of [[false,false],[true,false],[false,true]]) {
    const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
    const result = await run(host,script,conflict,cancel);
    const scenario = cancel ? "cancel" : conflict ? "conflict" : "success";
    if (expected.has(scenario)) assert.deepEqual(result, expected.get(scenario));
    else expected.set(scenario, result);
    console.log(path, script ? "script" : "direct", scenario, JSON.stringify(result));
  }
}

// One dispatched attempt, one durable timer, a stale completion and exactly
// one answer. The retry must not consume guidance queued during backoff.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  const send = async (now_ms, data) => {
    const result = await host.send(data ? { v:2, event:{now_ms, data} } : null);
    trace.push(result);
    return result.effects;
  };
  const first = (await send(1, {input:{id:1,text:"request"}}))[1].request_model;
  const failure = {ticket:first.ticket,reason:"rate_limit",retry_after_ms:500,usage:{input:7}};
  const wait = (await send(2, {model_failed:failure}))[0].wait_model;
  assert.equal(wait.due_ms, 502);
  assert.equal(wait.ticket.attempt, 2);
  assert.deepEqual(await send(3, {model_failed:failure}), []);
  assert.deepEqual(await send(4, null), [{wait_model:wait}]);
  const guidance = {input:{id:2,text:"follow-up"}};
  assert.deepEqual(await send(10,guidance), await send(11,guidance));
  assert.deepEqual(await send(501,{retry_due:wait.ticket}), []);
  const retry = (await send(502,{retry_due:wait.ticket}))[0].request_model;
  assert.deepEqual(retry.messages,first.messages);
  assert.deepEqual(await send(503,{response:{ticket:first.ticket,value:{text:"late"}}}), []);
  const next = (await send(504,{response:{ticket:retry.ticket,value:{text:"answer"}}}))[0].request_model;
  assert.equal(next.messages.length,3);
  assert.equal(next.messages[2].user.text,"follow-up");
  const end = await send(505,{response:{ticket:next.ticket,value:{text:"done"}}});
  assert.equal(end[0].finished.outcome,"ok");
  await host.close("colur");
  if(traces.has("retry")) assert.deepEqual(trace,traces.get("retry"));
  else traces.set("retry",trace);
  console.log(path,"retry timer, stale result and guidance OK");
}

// An offline host leaves the hook pending. Explicit policy revocation
// must invalidate the original ticket even after another restart.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  let time = 0;
  const step = async data => {
    const batch = await host.send(data ? {v:2,event:{now_ms:++time,data}} : null);
    trace.push(batch);
    return batch;
  };
  const first = (await step({input:{id:1,text:"Fix typo"}})).effects[1].request_model;
  const edit = {path:"config",version:versions.before,old:"colur",new:"colour"};
  const value = {calls:[{name:"edit",arguments:JSON.stringify(edit)}]};
  const pending = await step({response:{ticket:first.ticket,value}});
  const hook = pending.effects[0].run_hook;
  for (let i = 0; i < 2; ++i) {
    const restored = await step(null);
    assert.equal(restored.status, "waiting");
    assert.deepEqual(restored.effects, [{run_hook:hook}]);
  }
  const revoked = await step({tools_changed:{edit:false}});
  assert.deepEqual(revoked.effects[0], {cancel_operation:hook.ticket});
  const request = revoked.effects[1].request_model;
  assert.equal(request.tools.edit, false);
  assert.equal(request.messages.at(-1).result.value.rejection, "disabled");
  assert.deepEqual((await step({hook_resolved:{ticket:hook.ticket,outcome:"proceed"}})).effects, []);
  const end = await step({response:{ticket:request.ticket,value:{text:"Edit disabled."}}});
  assert.equal(end.status, "idle");
  await host.close("colur");
  if (traces.has("revoke")) assert.deepEqual(trace,traces.get("revoke"));
  else traces.set("revoke",trace);
  console.log(path, "offline hook and revocation OK");
}

// Simulate an authorized shell dispatch. No process runs in this fixture.
for (const path of paths.filter(p => !p.endsWith("octoii-native-probe"))) {
  const host = path.endsWith(".wasm") ? await wasmHost(path, true) : cHost(path, true);
  let time = 0;
  const step = data => host.send(data ? {v:2,event:{now_ms:++time,data}} : null);
  const first = (await step({input:{id:1,text:"Run check"}})).effects[1].request_model;
  const value = {calls:[{name:"shell",arguments:JSON.stringify({command:"printf ok"})}]};
  const hook = (await step({response:{ticket:first.ticket,value}})).effects[0].run_hook;
  const dispatch = (await step({hook_resolved:{ticket:hook.ticket,outcome:"proceed"}})).effects[0].invoke_tool;
  assert.equal(dispatch.action.shell.command, "printf ok");
  assert.deepEqual((await step({cancel:1})).effects, [{cancel_operation:dispatch.ticket}]);
  for (let i = 0; i < 2; ++i) {
    const unknown = await step(null);
    assert.deepEqual(unknown.effects, []);
    assert.deepEqual(unknown.reconcile, dispatch);
    assert.deepEqual((await step({response:{ticket:first.ticket,value}})).effects, []);
  }
  const end = await step({tool_result:{ticket:dispatch.ticket,value:{outcome:"ok",text:"ok"}}});
  assert.equal(end.effects[0].finished.outcome, "cancelled");
  await host.close();
  console.log(path, "cancelled shell reconciliation OK");
}

// B finishes first. Restore must retry only A and keep B as the race winner.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  let time = 0;
  const step = async data => {
    const event = data ? {v:2,event:{now_ms:++time,data}} : null;
    const batch = await host.send(event);
    trace.push({event,batch});
    return batch.effects;
  };
  const first = (await step({input:{id:1,text:"Find colur"}}))[1].request_model;
  const code = `const a = tools.glob({path:"config",pattern:"config"});
    const b = tools.grep({path:"config",pattern:"colur"});
    const winner = await Promise.race([a,b]);
    const both = await Promise.all([a,b]);
    return [winner.structuredContent.matches[0].text,
      both[0].structuredContent.matches[0].path, both[1].structuredContent.matches[0].line];`;
  const value = {calls:[{name:"execute",arguments:JSON.stringify({code})}]};
  const batch = await step({response:{ticket:first.ticket,value}});
  assert.equal(batch.length,2);
  const [a,b] = batch.map(effect => effect.invoke_tool);
  assert.equal(a.action.glob.pattern,"config");
  assert.equal(b.action.grep.pattern,"colur");
  const glob = {matches:[{path:"config"}]};
  const grep = {matches:[{path:"config",line:1,text:"colur",truncated:false}]};
  if (host.native) assert.deepEqual(host.results.map(r => JSON.parse(r.text)), [glob,grep]);
  const deliver = (ticket,page) => step({tool_result:{ticket,value:{outcome:"ok",text:JSON.stringify(page)}}});
  assert.deepEqual(await deliver(b.ticket,grep), []);
  const resumed = await step(null);
  assert.equal(resumed.length,1);
  const retry = resumed[0].invoke_tool;
  assert.deepEqual(retry.action,a.action);
  assert.deepEqual(retry.ticket,{...a.ticket,attempt:a.ticket.attempt+1});
  if (host.native) assert.deepEqual(JSON.parse(host.observed.text),glob);
  assert.deepEqual(await deliver(a.ticket,glob), []);
  const request = (await deliver(retry.ticket,glob))[0].request_model;
  assert.deepEqual(JSON.parse(request.messages.at(-1).result.value.text),["colur","config",1]);
  assert.equal((await step({response:{ticket:request.ticket,value:{text:"Found"}}}))[0].finished.outcome,"ok");
  await host.close("colur");
  if (traces.has("search")) assert.deepEqual(trace,traces.get("search"));
  else traces.set("search",trace);
  console.log(path,"out-of-order glob and grep recovery OK");
}
