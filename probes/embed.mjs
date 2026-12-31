// Drive the same ordered JSON exchanges through Zig, a separate C process,
// and a WASI reactor. The host owns the virtual file and durable bytes.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { readFileSync, writeFileSync } from "node:fs";
import { createInterface } from "node:readline";
import { WASI } from "node:wasi";

const versions = { wire: 2, storage: 1 };
const id = "00000000000070008000000000000001";
const encode = value => JSON.stringify({ ...versions, ...value });
const text = text => ({ type: "text", text });
const prompt = { type: "prompt", requestId: "one", timestamp: 1, content: [text("Fix the spelling in config and verify it.")] };

function subprocess(path, native, recording) {
  const child = spawn(path, [], { stdio: ["pipe", "pipe", "inherit"] });
  const exit = once(child, "exit");
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  async function send(line) {
    child.stdin.write(line + "\n");
    const result = await lines.next();
    assert(!result.done, "host closed unexpectedly");
    // Keep exact C output bytes for comparison in the independent browser host.
    recording?.push([line, result.value]);
    return JSON.parse(result.value);
  }
  return {
    send,
    tool: native ? (file, call) => send("@" + JSON.stringify({ file, call })) : simulate,
    async finish() {
      child.stdin.end();
      assert.equal((await exit)[0], 0);
    },
  };
}

async function reactor(path) {
  const bytes = readFileSync(path);
  const wasi = new WASI({ version: "preview1", args: [], env: {}, preopens: {} });
  const { instance } = await WebAssembly.instantiate(bytes, wasi.getImportObject());
  wasi.initialize(instance);
  const x = instance.exports;
  assert.equal(x.octoii_abi_version(), 3);
  assert.equal(x.octoii_wire_version(), versions.wire);
  assert.equal(x.octoii_storage_version(), versions.storage);
  let handle = 0;
  const result = x.octoii_alloc(4);
  assert(result);
  const buffer = slot => {
    const len = x.octoii_len(handle, slot);
    const start = x.octoii_data(handle, slot);
    assert(start && len);
    return Buffer.from(new Uint8Array(x.memory.buffer, start, len));
  };
  return {
    send(line) {
      if (!line) {
        x.octoii_destroy(handle);
        handle = 0;
        return null;
      }
      const data = Buffer.from(line);
      const p = x.octoii_alloc(data.length);
      assert(p);
      try {
        new Uint8Array(x.memory.buffer, p, data.length).set(data);
        if (!handle) {
          assert.equal(x.octoii_create(4, p, data.length, result), 2);
          assert.equal(new DataView(x.memory.buffer).getUint32(result, true), 0);
          assert.equal(x.octoii_create(3, p, data.length, result), 0);
          handle = new DataView(x.memory.buffer).getUint32(result, true);
          assert(handle);
          assert.equal(x.octoii_step(handle, x.memory.buffer.byteLength - 1, 4), 1);
          assert.equal(x.octoii_step(handle, -1, 100), 1);
          assert.equal(x.octoii_step(handle, 0, 1), 1);
          return null;
        }
        const code = x.octoii_step(handle, p, data.length);
        return code ? { error: code } : JSON.parse(buffer(0));
      } finally {
        x.octoii_free(p, data.length);
      }
    },
    buffer,
    grow() { x.memory.grow(1); },
    fork() {
      const parent = handle;
      handle = 0;
      try {
        this.send(encode({ options: { id: id.slice(0, -1) + "2", model: "demo/one", durable: true } }));
        assert.equal(x.octoii_fork(handle, parent, 900n), 0);
        const [row] = JSON.parse(buffer(0)).outputs;
        assert.equal(row.effect.type, "commit");
        assert.equal(row.effect.id, id.slice(0, -1) + "2");
        assert.equal(JSON.parse(row.effect.state).execution, null);
        const messages = row.effect.history.trim().split("\n").map(line => JSON.parse(line).message.role);
        assert.deepEqual(messages, ["user", "assistant"]);
      } finally {
        if (handle) x.octoii_destroy(handle);
        handle = parent;
      }
    },
    tool: simulate,
    finish() {
      if (handle) x.octoii_destroy(handle);
      x.octoii_free(result, 4);
      console.log("WASI module bytes", bytes.length, "linear memory high-water bytes", x.memory.buffer.byteLength);
    },
  };
}

// The Zig reference executes the built-ins directly. The other hosts supply
// independent virtual results for the fixed read and edit calls below.
function simulate(file, call) {
  const details = { path: "/project/config", fsId: "mem" };
  assert.equal(call.arguments.path, "config");
  if (call.name === "read")
    return { file, status: "completed", output: file, structuredOutput: { text: file }, details, diagnostics: [] };
  assert.equal(call.name, "edit");
  const [edit] = call.arguments.edits;
  const n = file.split(edit.old).length - 1;
  if (n === 1)
    return { file: file.replace(edit.old, edit.new), status: "completed", output: "Applied 1 edits.", structuredOutput: 1, details, diagnostics: [] };
  const message = n ? "edits[0] matched 2 times. Include more context." : "edits[0] not found. Read the file and check whitespace.";
  return { file, status: "failed", output: message, diagnostics: [{ severity: "error", message }] };
}

const read = { name: "read", arguments: { path: "config" } };
const edit = { name: "edit", arguments: { path: "config", edits: [{ old: "colur", new: "colour" }] } };
const script = { name: "execute", arguments: { code: [
  "const original = await tools.read({path:'config'});",
  "if (!original.text.includes('colur')) throw Error('unexpected input');",
  "try { await tools.edit(" + JSON.stringify(edit.arguments) + "); } catch (e) { text(e.code); }",
  "let value; try {value=(await tools.read({path:'config'})).text} catch(e) {value=e.code}",
  "store('checked',value); return value;",
].join("\n") } };
const call = ({ name, arguments: args }, i) => ({ type: "tool_call", id: String(100 + i), name, arguments: args });
const original = "colur=blue\n";
const cases = [
  [original, "colour=blue\n"],
  ["size=3\n" + original, "size=3\ncolour=blue\n"],
  ["shade=blue\n", "shade=blue\n"],
  [original.repeat(2), original.repeat(2)],
  [original, "colour=blue\n", "replace"],
  [original, "colour=blue\n", "withhold"],
];

async function run(host, mode, durable, change, expected, transform) {
  const scriptValue = !transform ? expected : transform === "replace" ? "script-view" : "hook_failed";
  const chat = mode === "chat";
  const options = { id, model: "demo/one", durable, codeMode: !chat };
  if (!chat) Object.assign(options, { env: { id: "mem", cwd: "/project", writable: true },
    hooks: { beforeToolCall: true, afterToolCall: true } });
  const start = () => host.send(encode({ options }));
  await start();
  const trace = [], calls = [];
  let file = original, now = 1, request = prompt, hooks = 0, recovered, model = 0, ended = 0;
  let state, position = null, history = "", log, store;
  let restoring, restoreMs, uncertain, parent;
  const loseReceipt = durable && change.startsWith("size=");
  let verified = false;
  for (let round = 0; round < 100; round++) {
    const response = await host.send(encode({ input: request }));
    assert.equal(response.error, undefined, request.type);
    assert.equal(response.wire, versions.wire);
    assert.equal(response.storage, versions.storage);
    trace.push(response.outputs);
    if (request.type === "loaded" && restoring) restoreMs = performance.now() - restoring;
    let action;
    for (const row of response.outputs) {
      if (row.event?.type === "turn_end") {
        assert.equal(row.event.status, "completed");
        ended++;
      }
      if (row.effect) {
        assert(!action, "fixture expects one action at a time");
        action = row.effect;
      }
    }
    if (!action) break;
    const { ticket } = action;
    const timestamp = ++now;
    switch (action.type) {
      case "discover":
        request = { type: "discovered", ticket, timestamp, binding: action.binding, result: { type: "found" } };
        break;
      case "commit": {
        assert(durable);
        assert.equal(action.stage, false);
        assert.deepEqual(action.expected ?? null, position);
        assert.equal(action.position.segment, 1);
        history += action.history;
        assert.equal(Buffer.byteLength(history), Number(action.position.offset));
        state = action.state;
        position = action.position;
        assert.deepEqual(JSON.parse(state).position, position);
        if (action.executionLog) {
          const part = action.executionLog;
          if (!part.offset) log = "";
          assert.equal(Buffer.byteLength(log), part.offset);
          log += part.bytes;
        }
        if (!JSON.parse(state).execution?.tool?.script) log = undefined;
        if (action.codeStore) store = action.codeStore;
        request = { type: "committed", ticket, expected: action.expected ?? null, position };
        if (loseReceipt && !verified && calls.includes("edit")) {
          uncertain = action;
          request = { type: "commit_failed", ticket, kind: "unknown" };
        }
        break;
      }
      case "load":
        if (action.verify) {
          assert.deepEqual({ type: "commit", ...action.verify }, uncertain);
          verified = true;
          request = { type: "loaded", ticket, result: { type: "verified", ticket,
            expected: action.verify.expected ?? null, position } };
          break;
        }
        assert(!action.lookup);
        request = { type: "loaded", ticket, result: { type: "snapshot", state, segments: [history],
          executionLog: log, codeStore: store } };
        break;
      case "model": {
        assert(!action.tools.some(tool => tool.name === "shell"));
        const first = model++ === 0;
        const content = first && !chat ? (mode === "script" ? [script] : [read, edit, read]).map(call)
          : [text(chat ? "Hello." : "Checked the file. Shell tests unavailable.")];
        if (!first && transform) {
          const last = action.items.at(-1);
          assert.equal(last.status, "completed");
          assert(!JSON.stringify(action.items).includes(expected.trim()));
          if (mode === "script") assert.deepEqual(last.content, [text(scriptValue)]);
          else if (transform === "replace") assert.deepEqual(last.content, [text("model-view")]);
          else {
            assert.deepEqual(last.content, []);
            assert.equal(last.diagnostics[0].code, "hook_failed");
          }
        } else if (!first) assert(JSON.stringify(action.items).includes(expected.trim().split("\n").at(-1)));
        request = { type: "model_event", ticket, timestamp, data: { type: "finished", content } };
        break;
      }
      case "hook": {
        const { name, ticket: t } = action.call;
        assert.equal(action.phase, action.result ? "after" : "before");
        if (name === "execute") {
          if (!action.result) parent = t.id;
          assert.equal(parent, t.id);
        }
        assert.equal(action.parent, mode === "script" && name !== "execute" ? parent : undefined);
        const finalRead = name === "read" && calls.length === 3 && action.result;
        const restart = transform ? finalRead : name === "edit" && !action.result;
        if (restart && durable && !recovered) {
          assert.deepEqual(calls, transform ? ["read", "edit", "read"] : ["read"]);
          assert(state);
          recovered = t;
          if (!transform) file = change;
          await host.send("");
          restoring = performance.now();
          await start();
          request = { type: "restore", timestamp };
          break;
        }
        if (restart && durable) assert.deepEqual(t, recovered);
        if (action.result) {
          let patch = {};
          if (transform && finalRead) {
            assert.equal(action.call.arguments.limit, 42);
            assert.deepEqual(action.result.content, [text(expected)]);
            assert.equal(action.structuredOutput.text, expected);
            const stale = await host.send(encode({ input: { type: "hook_resolved", ticket: t,
              timestamp, action: { type: "proceed" } } }));
            assert.deepEqual(stale.outputs, []);
            patch = transform === "replace"
              ? { output: [text("model-view")], structuredOutput: { text: "script-view" } } : null;
          }
          request = { type: "transformed", ticket: t, timestamp, patch };
          break;
        }
        if (name === "read") hooks++;
        const decision = { type: "proceed" };
        if (transform && name === "read" && hooks === 2) decision.value = { path: "config", limit: 42 };
        request = { type: "hook_resolved", ticket: t, timestamp, action: decision };
        break;
      }
      case "tool": {
        calls.push(action.name);
        if (transform && calls.length === 3) assert.deepEqual(action.arguments, { path: "config", limit: 42 });
        const { type, ...invocation } = action;
        const { file: updated, output, ...result } = await host.tool(file, invocation);
        file = updated;
        request = { type: "tool_result", ticket, timestamp, output: [text(output)], ...result };
        break;
      }
      default: throw Error(action.type);
    }
  }
  assert.equal(ended, 1);
  assert.equal(verified, loseReceipt);
  if (chat && host.fork) host.fork();
  assert.equal(model, chat ? 1 : 2);
  assert.deepEqual(calls, chat ? [] : ["read", "edit", "read"]);
  assert.equal(hooks, chat ? 0 : 2);
  assert.equal(file, expected);
  if (durable) {
    assert(recovered && Number.isFinite(restoreMs));
    assert.equal(JSON.parse(state).execution, null);
    if (mode === "script") assert.equal(JSON.parse(store).checked, scriptValue);
  }
  await host.send("");
  return { trace, file, calls, restoreMs };
}

async function configuredStream(host) {
  await host.send(encode({ options: { id, model: "demo/one", modelOptions: { reasoning: "low" } } }));
  const trace = [];
  const step = async input => {
    const result = await host.send(encode({ input }));
    assert.equal(result.error, undefined, input.type);
    trace.push(result.outputs);
    return result.outputs;
  };
  const first = (await step(prompt)).at(-1).effect;
  assert.equal(first.configRevision, "0");
  const event = data => step({ type: "model_event", timestamp: 3, ticket: first.ticket, data });
  await event({ type: "began", index: 0, part: "text" });
  const update = await event({ type: "delta", index: 0, block: 1, part: "text", text: "B" });
  assert.equal(update[0].event.delta.block, 1);
  const saved = await step({ type: "configure", timestamp: 4, reasoning: "high", reserveTokens: 2000, keepRecentTokens: 0 });
  assert.deepEqual(saved[0].event.entries, []);
  await step({ ...prompt, requestId: "two", timestamp: 5 });
  await event({ type: "ended", index: 0, block: 0, part: "text", snapshot: "A" });
  const next = (await event({ type: "finished", content: [text("A"), text("B")] })).at(-1).effect;
  assert.equal(next.options.reasoning, "high");
  assert.equal(next.configRevision, "1");
  assert.deepEqual(next.items[1].content, [text("A"), text("B")]);
  await step({ type: "configure", timestamp: 6, clear: ["reasoning", "reserveTokens", "keepRecentTokens"] });
  await step({ type: "model_event", timestamp: 7, ticket: next.ticket, data: { type: "finished", content: [text("ok")] } });
  const last = (await step({ ...prompt, requestId: "three", timestamp: 8 })).at(-1).effect;
  assert.equal(last.configRevision, "2");
  assert.equal(last.options.reasoning, "low");
  await host.send("");
  return trace;
}

async function offlineBinding(host) {
  const externalTools = [{ name: "demo.find", description: "Find", inputSchema: { type: "object" } }];
  await host.send(encode({ options: { id, model: "demo/one", externalTools, hooks: { beforeToolCall: true } } }));
  const trace = [];
  const step = async input => {
    const result = await host.send(encode({ input }));
    assert.equal(result.error, undefined, input.type);
    trace.push(result.outputs);
    return result.outputs;
  };
  const model = (await step(prompt)).at(-1).effect;
  const content = [call({ name: "execute", arguments: { code: "return await tools.demo.find({})" } }, 0)];
  const parent = (await step({ type: "model_event", ticket: model.ticket, timestamp: 2,
    data: { type: "finished", content } })).at(-1).effect;
  const child = (await step({ type: "hook_resolved", timestamp: 3, ticket: parent.call.ticket,
    action: { type: "proceed" } })).at(-1).effect;
  const { ticket } = child.call;
  assert.deepEqual(await step({ type: "replace_bindings", externalTools: [], offlineNamespaces: ["demo"] }), []);
  const waiting = await step({ type: "hook_resolved", timestamp: 4, ticket, action: { type: "proceed", value: { id: 42 } } });
  assert.deepEqual(waiting.at(-1).event, { type: "binding_required", name: "demo.find", ticket });
  assert(!waiting.some(row => row.effect || row.event.type === "turn_end"));
  assert.deepEqual(await step({ type: "resume_binding", ticket, timestamp: 5 }), []);
  assert.deepEqual(await step({ type: "replace_bindings", externalTools }), []);
  const resumed = await step({ type: "resume_binding", ticket, timestamp: 6 });
  assert.deepEqual(resumed.filter(row => row.effect), [{ effect: { type: "tool", name: "demo.find", arguments: { id: 42 }, ticket } }]);
  assert.deepEqual(await step({ type: "resume_binding", ticket, timestamp: 7 }), []);
  await host.send("");
  return trace;
}

async function environment(host) {
  await host.send(encode({ options: { id, model: "demo/one" } }));
  const step = input => host.send(encode({ input }));
  const change = { type: "replace_env", env: { id: "mem", cwd: "/new", writable: true } };
  const begin = async () => (await step(change)).outputs[0].effect;
  const found = ({ ticket, binding }) => step({ type: "discovered", timestamp: 2, ticket, binding,
    result: { type: "found", instructions: [{ path: "/new/AGENTS.md", content: "New guidance" }] } });
  const stale = await begin();
  assert.equal(stale.type, "discover");
  assert.deepEqual(await step(prompt), { error: 4 });
  await step({ type: "cancel_env_change", ticket: stale.ticket });
  const active = await begin();
  assert.notDeepEqual(stale.ticket, active.ticket);
  assert.deepEqual((await found(stale)).outputs, []);
  assert.deepEqual(await step(prompt), { error: 4 });
  assert.deepEqual((await found(active)).outputs, []);
  const first = await step(prompt);
  const request = first.outputs.at(-1).effect;
  assert.equal(request.type, "model");
  assert(request.instructions.includes("New guidance"));
  assert(request.tools.some(tool => tool.name === "write"));
  const remove = { type: "replace_env", env: null };
  assert.deepEqual(await step(remove), { error: 4 });
  await step({ type: "model_event", timestamp: 3, ticket: request.ticket,
    data: { type: "finished", content: [text("Done.")] } });
  assert.deepEqual((await step(remove)).outputs, []);
  const second = await step({ ...prompt, requestId: "two", timestamp: 4 });
  const next = second.outputs.at(-1).effect;
  assert.equal(next.type, "model");
  assert(!next.instructions.includes("New guidance"));
  assert.equal(next.tools?.length ?? 0, 0);
  await host.send("");
  return [first, second];
}

// Close the handle after the summary is durable but before the next reply.
// Only the saved suffix, summary pointer and Code Mode store survive the restart.
async function compactedTurn(host) {
  const start = () => host.send(encode({ options: { id, model: "demo/one", durable: true,
    env: { id: "mem", cwd: "/project", writable: true }, codeMode: true } }));
  const trace = [];
  let state, codeStore, history = "", timestamp = 0;
  async function drive(input) {
    for (let n = 0; n < 20; n++) {
      const frame = await host.send(encode({ input }));
      assert.equal(frame.error, undefined, input.type);
      trace.push(frame.outputs);
      const effects = frame.outputs.filter(row => row.effect);
      if (!effects.length) return;
      assert.equal(effects.length, 1);
      const action = effects[0].effect;
      const { ticket, binding, position, expected } = action;
      switch (action.type) {
        case "discover":
          input = { type: "discovered", ticket, timestamp: ++timestamp, binding, result: { type: "found" } };
          break;
        case "commit":
          history += action.history;
          assert.equal(Buffer.byteLength(history), Number(position.offset));
          state = action.state;
          if (action.codeStore) codeStore = action.codeStore;
          input = { type: "committed", ticket, expected: expected ?? null, position };
          break;
        case "load": {
          const bytes = Buffer.from(history);
          const pointer = JSON.parse(state).compaction;
          const marker = JSON.parse(bytes.subarray(Number(pointer.offset)).toString().split("\n")[0]);
          assert.equal(marker.type, "compaction");
          assert.equal(marker.from.segment, 1);
          assert(Number(marker.from.offset) > 0 && Number(marker.from.offset) < Number(pointer.offset));
          const suffix = bytes.subarray(Number(marker.from.offset)).toString();
          assert(!suffix.includes(prompt.content[0].text));
          input = { type: "loaded", ticket, result: { type: "snapshot", state, start: marker.from,
            segments: [suffix], codeStore } };
          break;
        }
        default:
          return action;
      }
    }
    assert.fail("unexpected commit loop");
  }
  const answer = (model, block) => drive({ type: "model_event", ticket: model.ticket, timestamp: ++timestamp,
    data: { type: "finished", content: [block] } });
  const execute = code => call({ name: "execute", arguments: { code } }, 0);
  await start();
  const first = await drive({ ...prompt, timestamp: ++timestamp });
  const second = await answer(first, execute("store('saved','fixture'); return 'stored'"));
  assert.deepEqual(second.items.at(-1).content, [text("stored")]);
  const { type, ...tool } = await answer(second, call(read, 0));
  assert.equal(type, "tool");
  assert.equal(tool.name, "read");
  assert.equal(await drive({ type: "compact", keepRecentTokens: 1, timestamp: ++timestamp }), undefined);
  assert.equal(await drive({ type: "prompt", content: [text("verify")], timestamp: ++timestamp }), undefined);
  const { output, file, ...result } = await host.tool(original, tool);
  assert.equal(file, original);
  const summary = await drive({ type: "tool_result", ticket: tool.ticket, timestamp: ++timestamp,
    ...result, output: [text(output)] });
  assert.equal(summary.purpose, "summary");
  assert.deepEqual(summary.items.map(m => m.role), ["user", "assistant", "tool_result"]);
  assert.equal(summary.items.at(-1).name, "execute");
  const before = await answer(summary, text("stored a value"));
  assert(JSON.parse(state).compaction && JSON.parse(state).codeStore);
  assert.equal(JSON.parse(codeStore).saved, "fixture");
  assert.deepEqual(before.items.map(m => m.role), ["user", "assistant", "tool_result", "user"]);
  assert.deepEqual(before.items[0].content, [text("<summary>\nstored a value\n</summary>")]);
  assert.equal(before.items[1].content[0].id, before.items[2].callId);
  assert.deepEqual(before.items[2].content, [text(original)]);
  assert.deepEqual(before.items[3].content, [text("verify")]);
  await host.send("");
  await start();
  const after = await drive({ type: "restore", timestamp: ++timestamp });
  assert.deepEqual(after.items, before.items);
  assert.equal(after.instructions, before.instructions);
  assert.deepEqual(after.tools, before.tools);
  assert.equal(after.cutoff, before.cutoff);
  assert.deepEqual(after.ticket, { ...before.ticket, attempt: before.ticket.attempt + 1 });
  const final = await answer(after, execute("return load('saved')"));
  assert.deepEqual(final.items.at(-1).content, [text("fixture")]);
  await answer(final, text("done"));
  assert.equal(JSON.parse(state).execution, null);
  assert.equal(trace.flat().filter(row => row.event?.type === "compaction_end").length, 1);
  await host.send("");
  return trace;
}

async function bounds(host) {
  await host.send(encode({ options: { id, model: "demo/one", codeMode: true } }));
  assert.deepEqual(await host.send(encode({ storage: 9, input: prompt })), { error: 2 });
  assert.deepEqual(await host.send(encode({ wire: 7, input: prompt })), { error: 2 });
  assert.deepEqual(await host.send('{"wire":'), { error: 3 });
  const started = await host.send(encode({ input: prompt }));
  assert.equal(started.outputs.find(o => o.event?.type === "input_accepted").event.turn, "1");
  const ticket = started.outputs.find(o => o.effect?.type === "model").effect.ticket;
  const content = [call({ name: "execute", arguments: { code: "text('x'.repeat(60000))" } }, 0)];
  const batch = await host.send(encode({ input: { type: "model_event", timestamp: 2, ticket,
    data: { type: "finished", content } } }));
  const [attachment] = batch.outputs.find(o => o.event?.attachments?.length).event.attachments;
  assert.equal(attachment.size, 60000);
  assert.match(attachment.digest, /^[0-9a-f]{64}$/);
  assert(!("bytes" in attachment));
  if (host.grow) {
    host.grow();
    assert.deepEqual(JSON.parse(host.buffer(0)), batch);
    assert.deepEqual(host.buffer(attachment.index + 1), Buffer.alloc(60000, "x"));
  }
  await host.send("");
  return batch;
}

async function outputShapes(host) {
  await host.send(encode({ options: { id, model: "demo/one", durable: true,
    env: { id: "mem", cwd: "/project", writable: true } } }));
  const priority = [];
  const queue = [{ type: "prompt", requestId: "p1", timestamp: 1, content: [text("read both")] }];
  const order = [];
  const rawTrace = [];
  let inDispatch = false;
  let ts = 1, modelCalls = 0, turnId = null;
  let sawEmpty = 0, sawEventsOnly = 0, sawActionsOnly = 0, sawInterleaved = 0;
  const saved = { delta: null, progress: null, tools: [] };
  const pendingTools = [];

  while (priority.length || queue.length) {
    assert(!inDispatch, "reentrant step is forbidden");
    const input = priority.length ? priority.shift() : queue.shift();
    const frame = await host.send(encode({ input }));
    assert.equal(frame.error, undefined, input.type);
    // Copy the entire decoded output sequence before dispatching item 0.
    const outputs = structuredClone(frame.outputs);
    if (host.grow) {
      // Detach the previous linear memory ArrayBuffer before reading queued data.
      host.grow();
      assert.deepEqual(JSON.parse(host.buffer(0)), frame);
    }
    rawTrace.push(outputs);

    inDispatch = true;
    const labels = [];
    let events = 0, effects = 0, transitions = 0, lastKind = 0;
    for (const row of outputs) {
      const isEvent = "event" in row;
      const isEffect = "effect" in row;
      assert(isEvent !== isEffect);
      if (isEvent) {
        events++;
        if (lastKind === 2) transitions++;
        lastKind = 1;
        labels.push("event:" + row.event.type);
        if (row.event.type === "turn_start") turnId = row.event.value;
        else if (row.event.type === "message_update" && saved.delta === null) saved.delta = row.event.delta.text;
        else if (row.event.type === "tool_update" && saved.progress === null) saved.progress = row.event.output;
      } else {
        effects++;
        if (lastKind === 1) transitions++;
        lastKind = 2;
        const action = row.effect;
        labels.push("effect:" + action.type);
        if (action.type === "discover") {
          queue.push({ type: "discovered", ticket: action.ticket, timestamp: ++ts,
            binding: action.binding, result: { type: "found" } });
        } else if (action.type === "commit") {
          priority.push({ type: "committed", ticket: action.ticket,
            expected: action.expected ?? null, position: action.position });
        } else if (action.type === "model") {
          modelCalls++;
          if (modelCalls === 1) {
            queue.push(
              { type: "model_event", ticket: action.ticket, timestamp: ++ts,
                data: { type: "began", index: 0, part: "text" } },
              { type: "model_event", ticket: action.ticket, timestamp: ++ts,
                data: { type: "delta", index: 0, part: "text", text: "hi" } },
              { type: "model_event", ticket: action.ticket, timestamp: ++ts,
                data: { type: "ended", index: 0, part: "text" } },
              { type: "model_event", ticket: action.ticket, timestamp: ++ts,
                data: { type: "began", index: 1, part: "arguments", name: "read" } },
              { type: "model_event", ticket: action.ticket, timestamp: ++ts,
                data: { type: "ended", index: 1, part: "arguments", snapshot: '{"path":"a.txt"}' } },
              { type: "model_event", ticket: action.ticket, timestamp: ++ts,
                data: { type: "began", index: 2, part: "arguments", name: "read" } },
              { type: "model_event", ticket: action.ticket, timestamp: ++ts,
                data: { type: "ended", index: 2, part: "arguments", snapshot: '{"path":"b.txt"}' } },
              { type: "prompt", requestId: "steer", timestamp: ++ts, content: [text("note")] },
              { type: "prompt", requestId: "steer", timestamp: ++ts, content: [text("note")] },
              { type: "cancel", turn: "999", timestamp: ++ts },
              { type: "model_event", ticket: action.ticket, timestamp: ++ts, data: { type: "finished" } },
            );
          } else {
            queue.push(
              { type: "cancel", turn: turnId, timestamp: ++ts },
              { type: "cancel", turn: turnId, timestamp: ++ts },
            );
          }
        } else if (action.type === "tool") {
          // Copy tool payload before returning from the dispatch loop; never step inline.
          const copy = structuredClone(action);
          saved.tools.push(copy.arguments.path);
          pendingTools.push(copy);
          if (pendingTools.length === 2) {
            const [first, second] = pendingTools;
            queue.push(
              { type: "tool_progress", ticket: first.ticket, output: "chunk-a" },
              { type: "tool_result", ticket: first.ticket, timestamp: ++ts,
                status: "completed", output: [text("alpha")] },
              { type: "tool_progress", ticket: second.ticket, output: "chunk-b" },
              { type: "tool_result", ticket: second.ticket, timestamp: ++ts,
                status: "completed", output: [text("beta")] },
            );
          }
        }
      }
    }
    inDispatch = false;
    order.push(labels);

    if (events === 0 && effects === 0) sawEmpty++;
    else if (events > 0 && effects === 0) sawEventsOnly++;
    else if (events === 0 && effects > 0) sawActionsOnly++;
    else if (transitions >= 2) sawInterleaved++;
  }

  assert(sawEmpty >= 4 && sawEventsOnly >= 6 && sawActionsOnly >= 4 && sawInterleaved >= 1);
  assert(order.some(row => JSON.stringify(row) === JSON.stringify([
    "event:message_end", "event:tool_start", "effect:tool", "event:tool_start", "effect:tool",
  ])));
  assert(order.some(row => JSON.stringify(row) === JSON.stringify([
    "event:committed", "effect:cancel", "effect:commit",
  ])));
  assert.deepEqual(saved, { delta: "hi", progress: "chunk-a", tools: ["a.txt", "b.txt"] });
  await host.send("");
  return { rawTrace, order };
}

const [native, c, wasm, traceFile] = process.argv.slice(2);
const recording = traceFile ? [] : undefined;
const hosts = [subprocess(native, true), subprocess(c, false, recording), await reactor(wasm)];
try {
  assert.deepEqual(await bounds(hosts[1]), await bounds(hosts[2]));
  assert.deepEqual(await environment(hosts[1]), await environment(hosts[2]));
  let matched = 0;
  const shapes = await outputShapes(hosts[0]);
  for (const host of hosts.slice(1)) assert.deepEqual(await outputShapes(host), shapes);
  matched++;
  const cDirect = JSON.parse(execFileSync(c, ["--check-consumption"], { encoding: "utf8" }));
  assert.deepEqual(cDirect, shapes.order);
  const configured = await configuredStream(hosts[0]);
  for (const host of hosts.slice(1)) assert.deepEqual(await configuredStream(host), configured);
  matched++;
  const rebound = await offlineBinding(hosts[0]);
  for (const host of hosts.slice(1)) assert.deepEqual(await offlineBinding(host), rebound);
  matched++;
  const compacted = await compactedTurn(hosts[0]);
  for (const host of hosts.slice(1)) assert.deepEqual(await compactedTurn(host), compacted);
  matched++;
  const times = [];
  const tasks = [["chat", false, original, original]];
  for (const mode of ["direct", "script"]) {
    tasks.push([mode, false, ...cases[0]]);
    for (const pair of cases) tasks.push([mode, true, ...pair]);
  }
  for (const task of tasks) {
    const results = [];
    for (const host of hosts) results.push(await run(host, ...task));
    for (const result of results.slice(1)) assert.deepEqual(result.trace, results[0].trace);
    if (task[1]) times.push(results[2].restoreMs);
    matched++;
  }
  assert.equal(matched, tasks.length + 4);
  times.sort((a, b) => a - b);
  const mid = Math.floor(times.length / 2);
  const median = times.length % 2 ? times[mid] : (times[mid - 1] + times[mid]) / 2;
  console.log("PASS", matched, "matching Zig, C and WASI traces. WASI restore median ms", median.toFixed(2));
} finally {
  await Promise.all(hosts.map(h => h.finish()));
}
if (recording) writeFileSync(traceFile, JSON.stringify(recording));
