// One asynchronous virtual workspace driver for the C executable and WASI reactor.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { readFileSync, writeFileSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { WASI } from "node:wasi";

const wire = 6;

function cHost(path, shell = false, after = false) {
  const native = path.endsWith("octoii-native-probe");
  const cwd = native ? mkdtempSync(join(tmpdir(), "octoii-")) : undefined;
  if (native) writeFileSync(join(cwd, "config"), "colur");
  const env = { ...process.env };
  if (after) env.OCTOII_TEST_AFTER = "1";
  else delete env.OCTOII_TEST_AFTER;
  const child = spawn(resolve(path), shell ? ["--simulate-shell"] : [], { cwd, env, stdio: ["pipe", "pipe", "inherit"] });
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

async function wasmHost(path, shell = false, after = false) {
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
    const setup = bytes({ v: wire, id: 7, options: { seed: 43, before_tool_call: "mutations", after_tool_call: after ? "all" : "none", tools: {shell} } });
    assert.equal(withBuffer(setup, (p,n) => api.octoii_create(1,p,n,out)), 0);
    const handle = new DataView(api.memory.buffer).getUint32(out, true);
    assert(handle);
    return handle;
  });
  assert.equal(api.octoii_abi_version(), 1);
  assert.equal(api.octoii_wire_version(), wire);
  for (let i = 0; i < 16; ++i) {
    const handle = create();
    const input = bytes({v:wire,event:{now_ms:1,data:{input:{id:1,text:"task"}}}});
    assert.equal(withBuffer(input, (p,n) => api.octoii_step(handle,wire,1,p,n)), 0);
    assert.equal(api.octoii_turn(handle), 1n);
    const batch = api.octoii_data(handle,1);
    withBuffer(Uint8Array.of(0x82,wire,0x82,2,0x82,8,1), (p,n) => {
      assert.equal(api.octoii_step(handle,wire,2,p,n-1), 3);
      assert.equal(api.octoii_data(handle,1), batch);
      assert.equal(new Uint8Array(api.memory.buffer)[batch], 123);
      assert.equal(api.octoii_step(handle,wire,2,p,n), 0);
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
  assert.equal(api.octoii_step(h, wire, 1, api.memory.buffer.byteLength - 1, 16), 1);
  assert.equal(api.octoii_step(h, wire, 1, 0xfffffff0, 64), 1);
  assert.equal(api.octoii_status(h), 0);
  return {
    async send(event) {
      if (event) {
        assert.equal(withBuffer(bytes(event), (p,n) => api.octoii_step(h, wire, 1, p,n)), 0);
      } else {
        const snapshot = copy(2);
        peakSnapshot = Math.max(peakSnapshot, snapshot.length);
        api.octoii_destroy(h);
        api.memory.grow(1);
        h = create();
        const bad = snapshot.slice();
        bad[bad.length - 1] ^= 1;
        assert.equal(withBuffer(bad, (p,n) => api.octoii_restore(h, wire, 1,p,n)), 4);
        withBuffer(snapshot, (p,n) => {
          const start = performance.now();
          const status = api.octoii_restore(h, wire, 1,p,n);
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

// Optional normalized calls captured by the live DeepSeek CLI driver.
const recorded = process.env.OCTOII_MODEL_TRACE
  ? JSON.parse(readFileSync(process.env.OCTOII_MODEL_TRACE, "utf8")) : null;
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
  const step = data => send({ v: wire, event: { now_ms: ++time, data } });
  const respond = (ticket, value) => step({ response: { ticket, value } });
  const tool = (ticket, value) => step({ tool_result: { ticket, value } });
  const call = (name, args) => ({ calls: [{ name, arguments: JSON.stringify(args) }] });
  const read = recorded?.direct[0] ?? call("read", { path: "config" });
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
    script ? (recorded?.script[0] ?? call("execute", {code})) : read));
  assert.equal(original.action.read.path, "config");
  if (host.native) {
    assert.equal(host.observed.text, file);
    version = versions.before = host.observed.version;
  }
  const edit = { path:"config", version, old:"colur", new:"colour" };
  reads++;
  let result = await tool(original.ticket, { outcome:"ok", text:file, version });
  if (!script) result = await respond(result.effects[0].request_model.ticket, recorded?.direct[1] ?? call("edit", edit));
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
      if (!script) result = await respond(result.effects[0].request_model.ticket, recorded?.direct[2] ?? read);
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
    const result = await host.send(data ? { v:wire, event:{now_ms, data} } : null);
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
    const batch = await host.send(data ? {v:wire,event:{now_ms:++time,data}} : null);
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
  const step = data => host.send(data ? {v:wire,event:{now_ms:++time,data}} : null);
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
    const event = data ? {v:wire,event:{now_ms:++time,data}} : null;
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

// A result awaiting transformation can be restored and cancelled. Neither
// a late transformation nor the next turn may expose the unprocessed data.
for (const path of paths) {
  const host = await (path.endsWith(".wasm") ? wasmHost : cHost)(path, false, true);
  const trace = [];
  let clock = 0;
  const send = async data => {
    const packet = data ? {v:wire,event:{now_ms:++clock,data}} : null;
    const batch = await host.send(packet);
    trace.push({packet,batch});
    return batch.effects;
  };
  for (const n of [1,2]) {
    const request = (await send({input:{id:n,text:"Check config"}}))[1].request_model;
    const call = {name:"read",arguments:JSON.stringify({path:"config"})};
    const calls = await send({response:{ticket:request.ticket,value:{calls:Array(n).fill(call)}}});
    assert.equal(calls.length,n);
    for (const {invoke_tool:{ticket}} of calls) {
      const value = {outcome:"ok",version:9,text:"raw fixture",output_path:"/tmp/raw.log"};
      const [effect] = await send({tool_result:{ticket,value}});
      assert.equal(effect.run_after.value.output_path,value.output_path);
    }
    const hooks = await send(null);
    assert.deepEqual(hooks.map(e=>e.run_after.call.ticket),calls.map(e=>e.invoke_tool.ticket));
    const cancelled = await send({cancel:request.ticket.turn});
    assert.equal(cancelled.at(-1).finished.outcome,"cancelled");
    for (const {invoke_tool:{ticket}} of calls)
      assert.deepEqual(await send({transformed:{ticket,text:"late"}}),[]);
  }
  const next = (await send({input:{id:3,text:"Continue"}}))[1].request_model;
  const results = next.messages.filter(m=>m.result).map(m=>m.result.value);
  assert.equal(results.length,3);
  for (const value of results) {
    assert.equal(value.outcome,"ok");
    assert.equal(value.version,9);
    assert.equal(value.text,"");
    assert.equal(value.output_path,null);
  }
  const code = `const original = await tools.read({path:"history://c1"});
    return original.content[0].text;`;
  const calls = [{name:"execute",arguments:JSON.stringify({code})}];
  const child = (await send({response:{ticket:next.ticket,value:{calls}}}))[0].run_after;
  assert.equal(child.value.text,"Check config");
  assert.deepEqual((await send(null))[0].run_after,child);
  const parent = (await send({transformed:{ticket:child.call.ticket,text:"shown"}}))[0].run_after;
  assert.equal(parent.value.text,'"shown"');
  assert.equal(parent.call.ticket.operation,child.call.parent);
  assert.deepEqual((await send(null))[0].run_after,parent);
  assert.deepEqual(await send({transformed:{ticket:child.call.ticket,text:"late"}}),[]);
  const final = (await send({transformed:{ticket:parent.call.ticket,text:"final"}}))[0].request_model;
  assert.equal(final.messages.at(-1).result.value.text,"final");
  assert.equal(final.messages.at(-1).result.id,child.call.parent);
  assert(final.ticket.operation > child.call.ticket.operation);
  await send({response:{ticket:final.ticket,value:{text:"Done"}}});
  await host.close("colur");
  if (traces.has("after")) assert.deepEqual(trace,traces.get("after"));
  else traces.set("after",trace);
  console.log(path,"restored result hook cancellation and nested transformations OK");
}

// A host must acknowledge each job slice separately. A restored timer
// carries the same identity even if the original wake arrives late.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  let now = 0;
  const step = async data => {
    const event = data ? {v:wire,event:{now_ms:++now,data}} : null;
    const batch = await host.send(event);
    trace.push({event,batch});
    return batch.effects;
  };
  const request = (await step({input:{id:1,text:"slice"}}))[1].request_model;
  const code = `const first=tools.read({path:"config"});
    for(let i=0;i<270;i++) await 0;
    const r=await first;
    for(let i=0;i<150;i++) await 1;
    return r.structuredContent.text`;
  const calls = [{name:"execute",arguments:JSON.stringify({code})}];
  const first = (await step({response:{ticket:request.ticket,value:{calls}}}))[0].schedule_timer;
  assert.equal(first.jobs,128);
  assert.deepEqual(await step(null),[{schedule_timer:first}]);
  const second = (await step({timer_fired:first}))[0].schedule_timer;
  assert.equal(second.jobs,256);
  assert.deepEqual(await step({timer_fired:first}),[]);
  const read = (await step({timer_fired:second}))[0].invoke_tool;
  assert.equal(read.action.read.path,"config");
  const third = (await step({tool_result:{ticket:read.ticket,value:{outcome:"ok",text:"colur"}}}))[0].schedule_timer;
  assert.equal(third.jobs,384);
  assert.deepEqual(await step(null),[{schedule_timer:third}]);
  const next = (await step({timer_fired:third}))[0].request_model;
  assert.equal(next.messages.at(-1).result.value.text,'"colur"');
  await step({response:{ticket:next.ticket,value:{text:"ok"}}});
  const again = (await step({input:{id:2,text:"cancel"}}))[1].request_model;
  const timer = (await step({response:{ticket:again.ticket,value:{calls}}}))[0].schedule_timer;
  const cancelled = await step({cancel:again.ticket.turn});
  assert.equal(cancelled.at(-1).finished.outcome,"cancelled");
  assert.deepEqual(await step({timer_fired:timer}),[]);
  await host.close("colur");
  if (traces.has("jobs")) assert.deepEqual(trace,traces.get("jobs"));
  else traces.set("jobs",trace);
  console.log(path,"job slice, stale timer, recovery and cancellation OK");
}

// Accepted steering may never enter a request. Preserve the original IDs
// in receipt order across restart and never requeue duplicates on later turns.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  let time = 0;
  const step = async data => {
    const event = data ? {v:wire,event:{now_ms:++time,data}} : null;
    const batch = await host.send(event);
    trace.push({event,batch});
    return batch.effects;
  };
  for (const turn of [1,2]) {
    const request = (await step({input:{id:turn,text:"task"}}))[1].request_model;
    const ids = [90+turn,40+turn];
    const guide = id => ({input:{id,text:"unused "+id}});
    for (const id of ids) assert.equal((await step(guide(id)))[0].accepted.turn,turn);
    const retry = (await step(null))[0].request_model;
    assert.deepEqual(retry.messages,request.messages);
    const end = await step(turn === 1 ? {cancel:turn} : {interrupted:retry.ticket});
    assert.deepEqual(end.at(-1).finished.unprocessed,ids);
    assert.equal(end.at(-1).finished.outcome,turn === 1 ? "cancelled" : "failed");
    assert.deepEqual(await step(null),[]);
    assert.equal((await step(guide(ids[0])))[0].accepted.turn,turn);
  }
  const next = (await step({input:{id:3,text:"continue"}}))[1].request_model;
  assert.deepEqual(next.messages.map(m=>m.user.text),["task","task","continue"]);
  const done = await step({response:{ticket:next.ticket,value:{text:"ok"}}});
  assert.deepEqual(done[0].finished.unprocessed,[]);
  await host.close("colur");
  if (traces.has("guidance")) assert.deepEqual(trace,traces.get("guidance"));
  else traces.set("guidance",trace);
  console.log(path,"unprocessed steering, restart and duplicate receipt OK");
}

// The host has one ordinary event slot. Confirmation is an independent
// completion callback, so a full slot cannot obstruct publication.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  let time = 0;
  let busy = false;
  let slot;
  const post = data => {
    if (slot !== undefined) return false;
    slot = data;
    return true;
  };
  const drive = async (confirm = async () => {}) => {
    assert(!busy && slot !== undefined);
    busy = true;
    const data = slot;
    slot = undefined;
    const event = data === null ? null : {v:wire,event:{now_ms:++time,data}};
    const batch = await host.send(event);
    await confirm();
    trace.push({event,batch});
    busy = false;
    return batch.effects;
  };
  const send = data => {
    assert(post(data));
    return drive();
  };
  const first = (await send({input:{id:1,text:"inspect"}}))[1].request_model;
  const read = {name:"read",arguments:JSON.stringify({path:"config"})};
  const calls = await send({response:{ticket:first.ticket,value:{calls:[read,read]}}});
  assert.equal(calls.length,2);
  const [a,b] = calls.map(e=>e.invoke_tool.ticket);
  assert.notEqual(a.operation,b.operation);
  const reply = (ticket,text) => ({tool_result:{ticket,value:{outcome:"ok",text}}});
  const guide = {input:{id:2,text:"queued during reads"}};
  // Complete B immediately. A remains pending when the instance stops.
  assert(post(reply(b,"B")));
  assert(!post(guide));
  assert.deepEqual(await drive(),[]);
  assert.equal((await send(guide))[0].accepted.turn,1);
  const resumed = await send(null);
  assert.equal(resumed.length,1);
  const retry = resumed[0].invoke_tool.ticket;
  assert.deepEqual(retry,{...a,attempt:a.attempt+1});
  assert.deepEqual(await send(reply(a,"late A")),[]);
  assert.deepEqual(await send(reply(b,"late B")),[]);
  const next = (await send(reply(retry,"A")))[0].request_model;
  assert.equal(next.messages.length,6);
  for (const [index, ticket, text] of [[1,a,"A"],[3,b,"B"]]) {
    assert.equal(next.messages[index].call.id,ticket.operation);
    assert.equal(next.messages[index+1].result.id,ticket.operation);
    assert.equal(next.messages[index+1].result.value.text,text);
  }
  assert.equal(next.messages[5].user.text,guide.input.text);
  assert(post({response:{ticket:next.ticket,value:{text:"done"}}}));
  const following = {input:{id:3,text:"another turn"}};
  const published = trace.length;
  const finished = await drive(async () => {
    assert(post(following));
    assert(!post(following));
    assert.equal(trace.length,published);
    await new Promise(resolve=>setImmediate(resolve));
  });
  assert.equal(finished[0].finished.turn,1);
  assert.equal(trace.length,published+1);
  const second = await drive();
  assert.equal(second.length,2);
  assert.equal(second[0].accepted.turn,2);
  assert.deepEqual(await send(following),[second[0]]);
  assert.deepEqual(await send({cancel:1}),[]);
  assert.deepEqual(await send(reply(retry,"obsolete")),[]);
  const done = await send({response:{ticket:second[1].request_model.ticket,value:{text:"complete"}}});
  assert.equal(done[0].finished.turn,2);
  assert.equal(done[0].finished.outcome,"ok");
  await host.close("colur");
  if (traces.has("queue")) assert.deepEqual(trace,traces.get("queue"));
  else traces.set("queue",trace);
  console.log(path,"parallel steering, restart, full host queue and late callbacks OK");
}

// A complete response can contain invalid arguments. Keep the identity
// and original JSON through restart without dispatching the rejected edit.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  let time = 0;
  const step = async data => {
    const packet = data ? {v:wire,event:{now_ms:++time,data}} : null;
    const batch = await host.send(packet);
    trace.push({packet,batch});
    return batch.effects;
  };
  const request = (await step({input:{id:1,text:"validate"}}))[1].request_model;
  const bad = {name:"edit",arguments:JSON.stringify({path:"config",version:"1",old:"colur",new:"colour"})};
  const read = {name:"read",arguments:JSON.stringify({path:"config"})};
  const calls = [bad,read,bad];
  const issued = await step({response:{ticket:request.ticket,value:{calls}}});
  assert.equal(issued.length,1);
  const child = issued[0].invoke_tool;
  assert.equal(child.action.read.path,"config");
  const pending = await step(null);
  assert.equal(pending.length,1);
  const retry = pending[0].invoke_tool;
  assert.deepEqual(retry.ticket,{...child.ticket,attempt:child.ticket.attempt+1});
  const next = (await step({tool_result:{ticket:retry.ticket,value:{outcome:"ok",text:"colur"}}}))[0].request_model;
  assert.equal(next.messages.length,7);
  for (const index of [1,5]) {
    const call = next.messages[index].call;
    const result = next.messages[index+1].result;
    assert.equal(call.action.invalid.name,bad.name);
    assert.equal(call.action.invalid.arguments,bad.arguments);
    assert.equal(call.id,result.id);
    assert.equal(result.value.rejection,"invalid_arguments");
    assert.equal(result.value.outcome,"failed");
    assert.equal(result.batch_end,index===5);
  }
  assert.notEqual(next.messages[1].call.id,next.messages[5].call.id);
  assert.equal(next.messages[4].result.value.text,"colur");
  const malformed = {name:"read",arguments:'{"path":'};
  const end = await step({response:{ticket:next.ticket,value:{calls:[read,malformed]}}});
  assert.equal(end.length,1);
  assert.equal(end[0].finished.outcome,"failed");
  await host.close("colur");
  if (traces.has("invalid")) assert.deepEqual(trace,traces.get("invalid"));
  else traces.set("invalid",trace);
  console.log(path,"paired schema errors, sibling recovery and malformed batch rejection OK");
}

// A model selection belongs to the next logical request. The old retry must
// keep its binding even across restart. Restoring A must recover A's items.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  let now = 0;
  const send = async data => {
    const event = data ? {v:wire,event:{now_ms:++now,data}} : null;
    const batch = await host.send(event);
    trace.push({event,batch});
    return batch.effects;
  };
  const initial = (await send({input:{id:1,text:"first"}}))[1].request_model;
  const original = initial.binding;
  const tools = initial.tools;
  const other = {provider_identity:Array(32).fill(211),image_input:false};
  assert.equal(initial.config_revision,0);
  assert.deepEqual(await send({configure:{tools,binding:other}}),[]);
  assert.equal((await send({input:{id:2,text:"second"}}))[0].accepted.turn,1);
  const backoff = (await send({model_failed:{ticket:initial.ticket,reason:"temporary"}}))[0].wait_model;
  assert.deepEqual(await send(null),[{wait_model:backoff}]);
  now = backoff.due_ms;
  const retry = (await send({retry_due:backoff.ticket}))[0].request_model;
  assert.deepEqual(retry.binding,original);
  assert.equal(retry.config_revision,0);
  assert.deepEqual(retry.messages,initial.messages);
  const value = {
    text:"plain",items:[
      {index:0,kind:"reasoning",encrypted_content:"opaque-A",parts:[]},
      {index:1,kind:"message",parts:[{kind:"text",text:"plain"}]}
    ],
    calls:[{name:"read",arguments:JSON.stringify({path:"config"})}],
    origins:[{protocol:"responses",call_id:"only-A"}],
  };
  const read = (await send({response:{ticket:retry.ticket,value}}))[0].invoke_tool;
  const next = (await send({tool_result:{ticket:read.ticket,value:{outcome:"ok",text:"colur"}}}))[0].request_model;
  assert.deepEqual(next.binding,other);
  assert.equal(next.config_revision,1);
  assert.equal(next.messages.at(-1).user.text,"second");
  assert.equal(next.messages[1].assistant,"plain");
  assert(!JSON.stringify(next.messages).includes("opaque-A"));
  assert(!JSON.stringify(next.messages).includes("only-A"));
  const resumed = (await send(null))[0].request_model;
  assert.deepEqual(resumed.binding,other);
  assert.equal(resumed.config_revision,1);
  assert.deepEqual(resumed.messages,next.messages);
  await send({configure:{tools,binding:original}});
  await send({input:{id:3,text:"third"}});
  const again = (await send({response:{ticket:resumed.ticket,value:{text:"B"}}}))[0].request_model;
  assert.deepEqual(again.binding,original);
  assert.equal(again.config_revision,2);
  assert.equal(again.messages[1].reply.items[0].encrypted_content,"opaque-A");
  assert.equal(again.messages[2].call.origin.call_id,"only-A");
  assert.equal(again.messages.at(-1).user.text,"third");
  assert.equal((await send({response:{ticket:again.ticket,value:{text:"complete"}}}))[0].finished.turn,1);
  await host.close("colur");
  if (traces.has("binding")) assert.deepEqual(trace,traces.get("binding"));
  else traces.set("binding",trace);
  console.log(path,"deferred binding, frozen retry and provider projection OK");
}

// A restart between identical edits must preserve the second hook's identity.
// Its stale baseline must still conflict with the first edit.
for (const path of paths) {
  const host = path.endsWith(".wasm") ? await wasmHost(path) : cHost(path);
  const trace = [];
  let time = 0;
  const step = async data => {
    const batch = await host.send(data ? {v:wire,event:{now_ms:++time,data}} : null);
    trace.push(batch);
    return batch.effects;
  };
  const proceed = ticket => step({hook_resolved:{ticket,outcome:"proceed"}});
  const first = (await step({input:{id:1,text:"Repeat edit"}}))[1].request_model;
  const edit = {path:"config",version:versions.before,old:"colur",new:"colour"};
  const code = `const edit = ${JSON.stringify(edit)};
    await tools.edit(edit);
    try { await tools.edit(edit); } catch { return "conflict"; }
    return "unexpected success";`;
  const value = {calls:[{name:"execute",arguments:JSON.stringify({code})}]};
  const a = (await step({response:{ticket:first.ticket,value}}))[0].run_hook;
  const original = (await proceed(a.ticket))[0].invoke_tool;
  assert.deepEqual(original.action.edit,edit);
  if (host.native) assert.equal(host.observed.outcome,"ok");
  const saved = {tool_result:{ticket:original.ticket,value:{outcome:"ok",version:versions.after}}};
  const b = (await step(saved))[0].run_hook;
  assert.deepEqual(b.action,a.action);
  assert.notEqual(b.ticket.operation,a.ticket.operation);
  assert.deepEqual(await step(null),[{run_hook:b}]);
  assert.deepEqual(await proceed(a.ticket),[]);
  assert.deepEqual(await step(saved),[]);
  const repeated = (await proceed(b.ticket))[0].invoke_tool;
  assert.deepEqual(repeated.action,original.action);
  assert.notEqual(repeated.ticket.operation,original.ticket.operation);
  if (host.native) assert.equal(host.observed.text,"VersionConflict");
  const failed = {outcome:"failed",text:"VersionConflict"};
  const next = (await step({tool_result:{ticket:repeated.ticket,value:failed}}))[0].request_model;
  assert.match(next.messages.at(-1).result.value.text,/conflict/);
  await step({response:{ticket:next.ticket,value:{text:"Done"}}});
  await host.close("colour");
  if (traces.has("serial")) assert.deepEqual(trace,traces.get("serial"));
  else traces.set("serial",trace);
  console.log(path,"identical serial edits across restart OK");
}
