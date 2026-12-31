// Only the embedding driver has access to pending Promise resolvers.
(() => {
  "use strict";
  const parse = JSON.parse, stringify = JSON.stringify;
  const AsyncFunction = (async () => {}).constructor;
  const { create, freeze, getPrototypeOf, keys } = Object;
  const pending = create(null), images = new WeakMap(), values = create(null);
  const content = [], logs = [];
  let issued = 0, started = false, done = false, failure, size = 0, written = 0;

  function bytes(str) {
    let n = 0;
    for (const c of str) {
      const code = c.codePointAt(0);
      if (code >= 0xd800 && code <= 0xdfff) throw Error("Invalid Unicode");
      n += code < 128 ? 1 : code < 2048 ? 2 : code < 65536 ? 3 : 4;
    }
    return n;
  }
  function compare(a, b) {
    const x = [...a], y = [...b];
    for (let i = 0; i < Math.min(x.length, y.length); i++) {
      const d = x[i].codePointAt(0) - y[i].codePointAt(0);
      if (d) return d;
    }
    return x.length - y.length;
  }
  function encode(value, depth = 0) {
    if (depth > 24) throw Error("JSON nesting limit");
    if (value === null || typeof value === "boolean" || typeof value === "string" || Number.isFinite(value))
      return stringify(value);
    if (typeof value !== "object" || images.has(value)) throw Error("Expected a JSON value");
    if (Array.isArray(value)) {
      if (value.length > 16384) throw Error("Too many items");
      const result = [];
      for (let i = 0; i < value.length; i++) result.push(encode(value[i], depth + 1));
      return "[" + result.join(",") + "]";
    }
    if (getPrototypeOf(value) !== Object.prototype && getPrototypeOf(value) !== null) throw Error("Expected a plain object");
    return "{" + keys(value).sort(compare).map(k => stringify(k) + ":" + encode(value[k], depth + 1)).join(",") + "}";
  }
  function keySize(k) {
    if (typeof k !== "string" || bytes(k) > 256) throw Error("Invalid store key");
    return bytes(k);
  }
  function store(k, value) {
    if (arguments.length !== 2) throw Error("Expected key and value");
    const len = keySize(k);
    const old = values[k] === undefined ? 0 : len + bytes(values[k]);
    if (value === undefined) { delete values[k]; size -= old; return; }
    const raw = encode(value), n = bytes(raw);
    if (n > 262144 || size - old + len + n > 1048576) throw Error("Store limit exceeded");
    values[k] = raw;
    size += len + n - old;
  }
  const load = k => { keySize(k); return values[k] === undefined ? undefined : parse(values[k]); };
  function display(value) { return typeof value === "string" ? value : encode(value); }
  function text(value) {
    if (value === undefined) return;
    const str = display(value);
    if (content.length >= 1023 || (written += str.length) > 1048576) throw Error("Output limit exceeded");
    content.push({text: str});
  }
  function image(value) {
    if (content.length >= 1023) throw Error("Output limit exceeded");
    if (images.has(value)) return void content.push({image: images.get(value)});
    let mime, data;
    if (typeof value === "string") {
      const pos = value.indexOf(";base64,");
      if (!value.startsWith("data:image/") || pos < 0) throw Error("Expected an image data URL");
      mime = value.slice(5, pos);
      data = value.slice(pos + 8);
    } else if (value?.type === "image") {
      mime = value.mimeType;
      data = value.data;
    }
    if (typeof data !== "string" || typeof mime !== "string" || !mime.startsWith("image/") ||
        data.length === 0 || data.length > 12 * 1024 * 1024) throw Error("Invalid inline image");
    content.push({data, mime});
  }
  function log(...args) {
    const line = args.map(display).join(" ");
    if ((written += line.length + 1) > 1048576) throw Error("Log limit exceeded");
    logs.push(line);
  }
  function submit(name, args) {
    if (!args || typeof args !== "object" || Array.isArray(args)) throw Error("Expected an argument object");
    const raw = encode(args);
    if (issued >= 128 || bytes(raw) > 1048576) throw Error("Tool call limit exceeded");
    return new Promise((resolve, reject) => {
      const index = issued++;
      pending[index] = {call: {index, name, args: raw}, resolve, reject};
    });
  }
  function start({code, now, seed, directory, store: baseline}) {
    let state = seed || 1;
    Math.random = () => {
      state ^= state << 13; state ^= state >>> 17; state ^= state << 5;
      return (state >>> 0) / 4294967296;
    };
    const NativeDate = Date;
    function Clock(...args) {
      if (!new.target) return new NativeDate(now).toUTCString();
      return new NativeDate(...(args.length ? args : [now]));
    }
    Clock.prototype = NativeDate.prototype;
    Clock.prototype.constructor = Clock;
    Object.assign(Clock, {now: () => now, UTC: NativeDate.UTC, parse: NativeDate.parse});
    globalThis.Date = Clock;
    for (const k of ["eval","Atomics","SharedArrayBuffer","WeakRef","FinalizationRegistry","performance"]) delete globalThis[k];
    for (const [k, v] of Object.entries(parse(baseline))) store(k, v);
    const catalog = parse(directory);
    const tools = create(null);
    for (const {name} of catalog) {
      const dot = name.indexOf(".");
      const namespace = name.slice(0, dot);
      const target = dot < 0 ? tools : (tools[namespace] ??= create(null));
      target[name.slice(dot + 1)] = (args = {}) => submit(name, args);
    }
    for (const item of Object.values(tools)) freeze(item);
    const lower = s => s.replace(/[A-Z]/g, c => c.toLowerCase());
    const identifier = key => /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(key);
    const access = key => identifier(key) ? "." + key : "[" + stringify(key) + "]";
    const format = (schema, root = schema, ancestors = [], budget = {left: 256}) => {
      if (!schema || ancestors.length > 10 || ancestors.includes(schema) || --budget.left < 0) return "unknown";
      // Track only this branch. Sibling fields may reuse the same definition.
      const path = [...ancestors, schema];
      const child = value => format(value, root, path, budget);
      if (typeof schema.$ref === "string") {
        if (!schema.$ref.startsWith("#/")) return "unknown";
        let pointer;
        try { pointer = decodeURIComponent(schema.$ref.slice(2)); } catch { return "unknown"; }
        let ref = root;
        for (const segment of pointer.split("/")) {
          const k = segment.replace(/~1/g, "/").replace(/~0/g, "~");
          if (!ref || !Object.hasOwn(ref, k)) return "unknown";
          ref = ref[k];
        }
        return child(ref);
      }
      if (Object.hasOwn(schema, "const")) return stringify(schema.const);
      if (Array.isArray(schema.enum)) return schema.enum.map(v => stringify(v)).join(" | ");
      for (const key of ["anyOf", "oneOf", "allOf"])
        if (Array.isArray(schema[key])) {
          const parts = schema[key].map(child);
          if (key !== "allOf") return parts.join(" | ");
          return parts.map(p => p.includes(" | ") ? "(" + p + ")" : p).join(" & ");
        }
      if (Array.isArray(schema.type)) return schema.type.map(type => child({...schema, type})).join(" | ");
      if (schema.type === "array") return "Array<" + child(schema.items) + ">";
      if (schema.type === "object" || schema.properties) {
        const fields = keys(schema.properties || {}).map(k => {
          const required = Array.isArray(schema.required) && schema.required.includes(k);
          return (identifier(k) ? k : stringify(k)) + (required ? ": " : "?: ") + child(schema.properties[k]);
        });
        return "{ " + fields.join(", ") + " }";
      }
      if (schema.type === "integer") return "number";
      return ["string", "number", "boolean", "null"].includes(schema.type) ? schema.type : "unknown";
    };
    function describe(tool) {
      const {name, description} = tool, dot = name.indexOf(".");
      const path = "tools" + (dot < 0 ? access(name) : access(name.slice(0,dot)) + access(name.slice(dot+1)));
      const value = tool.builtinResult || (tool.output_schema ? format(tool.output_schema) : "string");
      const signature = "(args: " + format(tool.input_schema) + ") => Promise<" + value + ">";
      return {name, description, path, signature};
    }
    function search(opts = {}) {
      if (typeof opts === "string") opts = {query: opts};
      const {namespace, query = "", offset = 0, limit = 10} = opts;
      if (!Number.isSafeInteger(offset) || offset < 0 || !Number.isSafeInteger(limit) || limit < 1 || limit > 100) throw Error("Invalid page");
      const terms = lower(query).split(/\s+/).filter(Boolean);
      const found = catalog.filter(t => (namespace === undefined || t.name.startsWith(namespace + ".")) &&
        terms.every(term => lower(t.name + " " + t.description).includes(term)));
      const exact = found.findIndex(t => t.name === query);
      if (exact > 0) found.unshift(...found.splice(exact, 1));
      const matches = [];
      let n = 0;
      for (const match of found.slice(offset, offset + limit)) {
        const raw = stringify(describe(match));
        if ((n += bytes(raw)) > 51000) { if (!matches.length) throw Error("Declaration too large"); break; }
        matches.push(parse(raw));
      }
      const nextOffset = offset + matches.length;
      return nextOffset < found.length ? {matches, nextOffset} : {matches};
    }
    Object.assign(globalThis, {tools: freeze(tools), search, text, image, store, load, keys: () => keys(values).sort(compare),
      console: freeze({log, info: log, warn: log, error: log, debug: log})});
    (async () => {
      try { text(await new AsyncFunction('"use strict";\n' + code)()); }
      catch (e) { failure = String(e).slice(0, 1024); }
      finally { done = true; }
    })();
  }
  return function drive(input) {
    if (input !== undefined) {
      const msg = parse(input);
      if (!started) { started = true; return start(msg); }
      const {index, name, args} = msg.call;
      const slot = pending[index];
      if (!slot || slot.call.name !== name || slot.call.args !== args) throw Error("Replay mismatch");
      delete pending[index];
      if (msg.failure !== null) slot.reject(Object.assign(Error(msg.message || msg.failure), {code: msg.failure, tool: name}));
      else if (msg.image !== null) {
        const handle = freeze(create(null));
        images.set(handle, index);
        slot.resolve(handle);
      } else slot.resolve(parse(msg.value));
      return;
    }
    const calls = keys(pending).map(k => pending[k].call);
    if (!done && calls.length) return stringify({calls});
    if (!done) failure = "Script cannot make progress";
    if (calls.length) failure = "Script ended with pending tools";
    if (logs.length) content.push({text: "<console_output>\n" + logs.join("\n") + "\n</console_output>"});
    const snapshot = "{" + keys(values).sort(compare).map(k => stringify(k) + ":" + values[k]).join(",") + "}";
    return stringify({content, failure, store: snapshot});
  };
})()
