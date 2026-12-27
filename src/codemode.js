// Only the embedding driver can settle a call. Script functions close over
// immutable names, never an operating system handle or a native callback.
(() => {
  "use strict";
  const parse = JSON.parse, stringify = JSON.stringify;
  const AsyncFunction = (async () => {}).constructor;
  const queue = Object.create(null), images = new WeakMap();
  let issued = 0, delivered = 0, outcome, log = "", started = false, selected = null;
  const { assign, create, keys } = Object;
  const { isArray } = Array;
  const { isFinite } = Number;
  const record = value => assign(create(null), value);

  // Use the same wire representation for replay and admission.
  function encode(value, depth = 0) {
    if (depth > 24) throw new Error("Argument nesting limit exceeded");
    if (value === null || typeof value === "string" || typeof value === "boolean")
      return stringify(value);
    if (typeof value === "number" && isFinite(value)) return stringify(value);
    if (typeof value !== "object") throw new Error("Invalid tool argument");
    if (isArray(value)) {
      const list = [];
      for (let i = 0; i < value.length; ++i) list.push(encode(value[i], depth + 1));
      return "[" + list.join(",") + "]";
    }
    return "{" + keys(value).sort().map(k => stringify(k) + ":" + encode(value[k], depth + 1)).join(",") + "}";
  }

  function start({ code, now, seed, names, bindings, maxCalls }) {
    let state = seed || 1;
    const random = () => {
      state ^= state << 13;
      state ^= state >>> 17;
      state ^= state << 5;
      return (state >>> 0) / 4294967296;
    };
    Object.defineProperty(Math, "random", { value: random, configurable: false, writable: false });
    const NativeDate = Date;
    function Clock(...args) {
      if (!new.target) return new NativeDate(now).toUTCString();
      return new NativeDate(...(args.length ? args : [now]));
    }
    Clock.prototype = NativeDate.prototype;
    Clock.prototype.constructor = Clock;
    Object.assign(Clock, { now: () => now, UTC: NativeDate.UTC, parse: NativeDate.parse });
    globalThis.Date = Clock;
    for (const key of ["eval", "SharedArrayBuffer", "Atomics", "WeakRef", "FinalizationRegistry"]) {
      delete globalThis[key];
    }
    const tools = Object.create(null);
    function submit(name, args) {
      const encoded = encode(args);
      if (issued >= maxCalls || !encoded || encoded.length > 65536)
        throw new Error("Tool request limit exceeded");
      return new Promise((resolve, reject) => {
        const id = issued++;
        queue[id] = record({ id, name, args: encoded, resolve, reject });
      });
    }
    for (const name of names) tools[name] = (args = {}) => submit(name, args);
    const catalog = Object.freeze(names.slice());
    tools.search = (query = "") => {
      const key = query.toLowerCase();
      const matches = [];
      for (const name of catalog) {
        const description = bindings.find(v => v.name === name)?.description ?? "";
        if (!name.toLowerCase().includes(key) && !description.toLowerCase().includes(key)) continue;
        matches.push({ name, description });
        if (matches.length === 32) break;
      }
      return matches;
    };
    tools.describe = name => {
      const binding = bindings.find(v => v.name === name);
      if (binding) {
        const desc = { name, version: binding.version, description: binding.description,
          inputSchema: parse(binding.input_schema), readOnly: !!binding.read_only, parallel: !!binding.parallel };
        if (binding.output_schema) desc.outputSchema = parse(binding.output_schema);
        return desc;
      }
      return catalog.includes(name) ? { name } : null;
    };
    if (tools.read) tools.history = Object.freeze({
      search: (query, offset = 0, limit = 10) => submit("history.search", { query, offset, limit }),
    });
    const image = attachment => {
      if (!images.has(attachment)) throw new Error("Expected a read image");
      if (selected !== null) throw new Error("Only one image may be selected");
      selected = images.get(attachment);
    };
    const console = Object.freeze({
      log(...args) {
        const line = args.map(x => typeof x === "string" ? x : stringify(x)).join(" ");
        if (log.length + line.length >= 16384) throw new Error("Log limit exceeded");
        log += line + "\n";
      },
    });
    // Protect the wire envelope from user-defined prototype serialization.
    for (const type of [Object, Array, Function, Promise, WeakMap, String]) {
      Object.freeze(type.prototype);
      Object.freeze(type);
    }
    new AsyncFunction("tools", "console", "image", '"use strict";\n' + code)(Object.freeze(tools), console, image)
      .then(value => {
        const result = value === undefined ? "" : stringify(value);
        if (result === undefined) throw new Error("Invalid return value");
        outcome = record({ text: log + result, image: selected });
      })
      .catch(error => { outcome = record({ error: String(error) }); });
  }

  return payload => {
    if (payload !== undefined) {
      const data = parse(payload);
      if (!started) {
        started = true;
        start(data);
      } else {
        const call = queue[data.id];
        if (!call) throw new Error("Unexpected settlement");
        delete queue[data.id];
        delivered++;
        if (data.error) {
          const error = new Error(data.error);
          if (data.outputPath) error.outputPath = data.outputPath;
          if (data.exitCode != null) error.exitCode = data.exitCode;
          call.reject(error);
        } else {
          const { text, version, nextOffset, exitCode, truncated, outputPath } = data;
          let structuredContent = { text, version, nextOffset, exitCode, truncated, outputPath };
          if (data.image) {
            structuredContent = Object.freeze({ ...data.image, version });
            images.set(structuredContent, data.image.index);
          } else if (["grep", "glob", "history.search"].includes(call.name)) {
            structuredContent = parse(text);
          }
          call.resolve({ content: [{ type: "text", text: data.display ?? text }], structuredContent });
        }
      }
      return;
    }
    if (outcome && issued === delivered) return stringify(outcome);
    const calls = [];
    for (let i = 0; i < issued; i++) {
      const call = queue[i];
      if (call) calls.push(call);
    }
    if (!calls.length) throw new Error("No pending operation");
    return stringify(record({ calls, ended: !!outcome }));
  };
})()
