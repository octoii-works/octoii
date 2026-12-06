(() => {
    "use strict";

    // Installed before the page at document start. The capability is never put
    // into the DOM, the page's replaceable Octara method registry, or a result.
    const capability = __OCTOII_BROWSER_CAPABILITY__;
    const apply = Reflect.apply;
    const own = Object.defineProperty;
    const create = Object.create;
    const keys = Object.keys;
    const setPrototype = Object.setPrototypeOf;
    const isArray = Array.isArray;
    const json = JSON.stringify;
    const slice = String.prototype.slice;
    const lower = String.prototype.toLowerCase;
    const replace = String.prototype.replace;
    const trim = String.prototype.trim;
    const regex = RegExp.prototype.test;
    const append = Array.prototype.push;
    const shift = Array.prototype.shift;
    const get = Map.prototype.get;
    const put = Map.prototype.set;
    const erase = Map.prototype.delete;
    const weakGet = WeakMap.prototype.get;
    const weakPut = WeakMap.prototype.set;
    const addListener = EventTarget.prototype.addEventListener;
    const dispatch = EventTarget.prototype.dispatchEvent;
    const prevent = Event.prototype.preventDefault;
    const stop = Event.prototype.stopImmediatePropagation;
    const attribute = Element.prototype.getAttribute;
    const matches = Element.prototype.matches;
    const bounds = Element.prototype.getBoundingClientRect;
    const query = Document.prototype.querySelector;
    const computed = window.getComputedStyle;
    const click = HTMLElement.prototype.click;
    const focus = HTMLElement.prototype.focus;
    const scrollElement = Element.prototype.scrollBy;
    const scrollWindow = window.scrollBy;
    const historyBack = History.prototype.back;
    const historyForward = History.prototype.forward;
    const assign = window.location.assign;
    const reload = window.location.reload;
    const Keyboard = KeyboardEvent;
    const Mouse = MouseEvent;
    const BasicEvent = Event;
    const FileData = window.File;
    const FileTransfer = window.DataTransfer;
    const ByteArray = window.Uint8Array;
    const now = Date.now;
    const round = Math.round;
    const min = Math.min;
    const max = Math.max;
    const finite = Number.isFinite;
    const random = new Uint32Array(2);
    crypto.getRandomValues(random);
    const page = `${random[0]}-${random[1]}`;
    const send = window.webkit.messageHandlers.octara.postMessage;
    const channel = window.webkit.messageHandlers.octara;
    const then = Promise.prototype.then;
    const doc = document;
    const win = window;

    const getter = (prototype, name) => Object.getOwnPropertyDescriptor(prototype, name)?.get;
    const setter = (prototype, name) => Object.getOwnPropertyDescriptor(prototype, name)?.set;
    const nodeType = getter(Node.prototype, "nodeType");
    const nodeValue = getter(Node.prototype, "nodeValue");
    const child = getter(Node.prototype, "firstChild");
    const sibling = getter(Node.prototype, "nextSibling");
    const connected = getter(Node.prototype, "isConnected");
    const parent = getter(Node.prototype, "parentElement");
    const previous = getter(Element.prototype, "previousElementSibling");
    const tagName = getter(Element.prototype, "localName");
    const active = getter(Document.prototype, "activeElement");
    const elementRoot = getter(Document.prototype, "documentElement");
    const target = getter(Event.prototype, "target");
    const inputValue = getter(HTMLInputElement.prototype, "value");
    const setInputValue = setter(HTMLInputElement.prototype, "value");
    const setInputFiles = setter(HTMLInputElement.prototype, "files");
    const transferItems = FileTransfer && getter(FileTransfer.prototype, "items");
    const transferFiles = FileTransfer && getter(FileTransfer.prototype, "files");
    const appendFile = window.DataTransferItemList?.prototype.add;
    const areaValue = getter(HTMLTextAreaElement.prototype, "value");
    const setAreaValue = setter(HTMLTextAreaElement.prototype, "value");
    const options = getter(HTMLSelectElement.prototype, "options");
    const optionValue = getter(HTMLOptionElement.prototype, "value");
    const setSelected = setter(HTMLOptionElement.prototype, "selected");

    const nodeRefs = new WeakMap();
    const references = new Map();
    const order = [];
    const diagnostics = [];
    let reference = 0;
    let sequence = 0;
    let vetoed = false;
    let picker = null;

    const atom = (fn, receiver, ...args) => apply(fn, receiver, args);
    const attr = (node, name) => atom(attribute, node, name);
    const tag = node => atom(tagName, node);
    const attrLower = (node, name) => atom(lower, attr(node, name) || "");
    const isElement = node => !!node && atom(nodeType, node) === 1;
    const on = (object, event, fn, opts) => atom(addListener, object, event, fn, opts);
    function wire(value) {
        if (!value || typeof value !== "object") return value;
        if (isArray(value)) {
            const output = setPrototype([], null);
            for (let i = 0; i < value.length; i++) output[i] = wire(value[i]);
            return output;
        }
        const output = create(null);
        const fields = keys(value);
        for (let i = 0; i < fields.length; i++) output[fields[i]] = wire(value[fields[i]]);
        return output;
    }
    const write = (method, args) => {
        const promise = atom(send, channel, json(wire({ method, args })));
        atom(then, promise, null, () => {});
    };

    function diagnostic(kind, code) {
        if (diagnostics.length === 64) atom(shift, diagnostics);
        atom(append, diagnostics, { seq: ++sequence, kind, code });
    }

    // Diagnostics expose only categories and HTTP status, never console args,
    // error objects, request URLs, response bodies, headers or credentials.
    for (const [level, code] of [["error", "error"], ["warn", "warn"], ["info", "info"], ["log", "log"]]) {
        const original = console[level];
        try {
            console[level] = function (...args) {
                diagnostic("console", code);
                return apply(original, this, args);
            };
        } catch { /* a platform without writable console methods */ }
    }
    on(win, "error", () => diagnostic("page_error", "exception"), true);
    on(win, "unhandledrejection", () => diagnostic("page_error", "rejection"), true);
    const status = getter(Response.prototype, "status");
    const fetchPage = win.fetch;
    win.fetch = function (...args) {
        const promise = apply(fetchPage, this, args);
        atom(then, promise, response => {
            const code = atom(status, response);
            if (code >= 400) diagnostic("request_failed", code);
        }, () => diagnostic("request_failed", "network"));
        return promise;
    };
    const sendRequest = XMLHttpRequest.prototype.send;
    const xhrStatus = getter(XMLHttpRequest.prototype, "status");
    XMLHttpRequest.prototype.send = function (...args) {
        on(this, "loadend", () => {
            const code = atom(xhrStatus, this);
            if (code === 0 || code >= 400) diagnostic("request_failed", code || "network");
        }, { once: true });
        return apply(sendRequest, this, args);
    };

    function clean(value) {
        if (typeof value !== "string") return "";
        value = atom(slice, value, 0, 200);
        if (atom(regex, /password|bearer|cookie|token|secret|credential|authorization|sk-|gh[pousr]_|https?:\/\/|[^\s]+@[^\s]+/i, value)) return "";
        return atom(trim, atom(replace, atom(replace, value, /[\u0000-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/g, " "), /\s+/g, " "));
    }

    function field(node) {
        return atom(matches, node, "input, textarea, select, option, [contenteditable], [contenteditable] *, [role='textbox']");
    }

    function label(node) {
        if (field(node)) return "";
        const named = clean(attr(node, "aria-label") || attr(node, "alt") || attr(node, "title"));
        if (named) return named;
        let text = "";
        let visited = 0;
        function walk(current, depth) {
            for (let part = atom(child, current); part && visited < 24 && text.length < 200; part = atom(sibling, part)) {
                visited++;
                const type = atom(nodeType, part);
                if (type === 3) text += atom(slice, atom(nodeValue, part) || "", 0, 200 - text.length);
                if (type === 1 && depth < 3 && !field(part) && !atom(matches, part, "script, style, template, [hidden]")) walk(part, depth + 1);
            }
        }
        walk(node, 0);
        return clean(text);
    }

    function role(node) {
        const explicit = attrLower(node, "role");
        if (atom(regex, /^(button|checkbox|combobox|dialog|heading|link|list|listitem|main|navigation|option|radio|search|slider|switch|tab|table|textbox|menuitem)$/, explicit)) return explicit;
        switch (tag(node)) {
            case "a": return attr(node, "href") ? "link" : "";
            case "button": case "summary": return "button";
            case "textarea": return "textbox";
            case "select": return "combobox";
            case "input": {
                const type = attrLower(node, "type");
                if (type === "hidden" || type === "password") return "";
                if (type === "file") return "file-input";
                if (type === "checkbox" || type === "radio") return type;
                if (type === "button" || type === "submit" || type === "reset") return "button";
                return "textbox";
            }
            case "h1": case "h2": case "h3": case "h4": case "h5": case "h6": return "heading";
            case "main": case "article": case "table": return tag(node);
            case "nav": return "navigation";
            default: return attr(node, "tabindex") !== null ? "focusable" : "";
        }
    }

    function rect(node) {
        const b = atom(bounds, node);
        if (!finite(b.x) || !finite(b.y) || !finite(b.width) || !finite(b.height)) return null;
        return { x: round(max(-65536, min(65536, b.x))), y: round(max(-65536, min(65536, b.y))),
            width: round(max(0, min(65536, b.width))), height: round(max(0, min(65536, b.height))) };
    }

    function ref(node) {
        let id = atom(weakGet, nodeRefs, node);
        if (!id || !atom(get, references, id)) {
            id = `d${page}-${++reference}`;
            atom(weakPut, nodeRefs, node, id);
            atom(put, references, id, node);
            atom(append, order, id);
            if (order.length > 512) atom(erase, references, atom(shift, order));
        }
        return id;
    }

    function inspect() {
        const elements = [];
        let visited = 0;
        function visit(node, ancestor, depth) {
            if (!isElement(node) || depth >= 48 || ++visited > 750 || elements.length >= 128) return;
            if (atom(matches, node, "script, style, template, iframe, frame, [hidden], [aria-hidden='true']")) return;
            const box = rect(node);
            const position = atom(computed, win, node);
            if (position.display === "none" || position.visibility === "hidden" || position.visibility === "collapse") return;
            const kind = role(node);
            if (kind && box && box.width > 0 && box.height > 0) {
                const id = ref(node);
                atom(append, elements, { ref: id, parent: ancestor, role: kind, name: label(node), rect: box,
                    disabled: attr(node, "disabled") !== null || attr(node, "aria-disabled") === "true" });
                ancestor = id;
            }
            for (let next = atom(child, node); next && visited < 750 && elements.length < 128; next = atom(sibling, next)) {
                if (++visited >= 750) break;
                if (isElement(next)) visit(next, ancestor, depth + 1);
            }
        }
        visit(atom(elementRoot, doc), null, 0);
        return { ok: true, page, elements, diagnostics };
    }

    function selector(node) {
        let path = "";
        for (let depth = 0; node && depth < 16; depth++, node = atom(parent, node)) {
            const name = tag(node);
            if (!atom(regex, /^[a-z][a-z0-9-]{0,31}$/, name)) return "";
            let count = 1;
            let limit = 0;
            for (let sibling = atom(previous, node); sibling; sibling = atom(previous, sibling)) {
                if (++limit > 256) return "";
                if (tag(sibling) === name) ++count;
            }
            path = `${name}:nth-of-type(${count})${path ? ` > ${path}` : ""}`;
        }
        return node ? "" : path;
    }

    function cite(node) {
        const id = picker.id;
        picker = null;
        const box = rect(node);
        const path = selector(node);
        const name = tag(node);
        if (!id || !path || !box || !box.width || !box.height) {
            if (id) write("octoii.browser.cite", { capability, id, page });
            return;
        }
        write("octoii.browser.cite", { capability, id, page, selector: path,
            tag: name, name: label(node), rect: box, diagnostics });
    }

    function human(event) {
        if (!event.isTrusted) return;
        if (!vetoed) {
            vetoed = true;
            write("octoii.browser.veto", { capability });
        }
    }
    on(win, "pointerdown", event => {
        if (!event.isTrusted) return;
        human(event);
        const node = atom(target, event);
        if (picker && now() >= picker.until) picker = null;
        if (picker && isElement(node)) {
            atom(prevent, event);
            atom(stop, event);
            cite(node);
        }
    }, true);
    on(win, "keydown", human, true);
    on(win, "wheel", human, { capture: true, passive: true });

    function element(id) {
        const node = atom(get, references, id);
        if (!node || !atom(connected, node)) return null;
        if (atom(matches, node, "input[type=password], input[type=file], input[type=hidden], iframe, frame, [contenteditable], [contenteditable] *")) return null;
        return node;
    }

    function upload(op) {
        const node = atom(get, references, op.target);
        if (!node || !atom(connected, node)) return { ok: false, error: "stale" };
        if (!atom(matches, node, "input[type=file]") || atom(matches, node, ":disabled")
            || attr(node, "webkitdirectory") !== null || attr(node, "directory") !== null
            || (!FileTransfer || !FileData || !appendFile || !setInputFiles)
            || (op.files.length !== 1 && attr(node, "multiple") === null)) {
            return { ok: false, error: "unavailable" };
        }
        try {
            const transfer = new FileTransfer();
            const items = atom(transferItems, transfer);
            for (let i = 0; i < op.files.length; i++) {
                const item = op.files[i];
                const bytes = new ByteArray(item.bytes.length);
                for (let j = 0; j < item.bytes.length; j++) bytes[j] = item.bytes[j];
                const file = new FileData([bytes], item.name, { type: "application/octet-stream", lastModified: 0 });
                if (!atom(appendFile, items, file)) return { ok: false, error: "unavailable" };
            }
            atom(setInputFiles, node, atom(transferFiles, transfer));
            atom(dispatch, node, new BasicEvent("input", { bubbles: true }));
            atom(dispatch, node, new BasicEvent("change", { bubbles: true }));
        } catch {
            return { ok: false, error: "unavailable" };
        }
        return { ok: true, page };
    }

    function act(args) {
        if (!args.human && (vetoed || atom(query, doc, "iframe, frame, object, embed"))) return { ok: false, error: "controlled" };
        const op = args.operation;
        if (op.op === "upload") return args.human ? upload(op) : { ok: false, error: "controlled" };
        const node = op.target ? element(op.target) : null;
        if (op.target && !node) return { ok: false, error: "stale" };
        switch (op.op) {
            case "navigate": atom(assign, win.location, op.url); break;
            case "back": atom(historyBack, history); break;
            case "forward": atom(historyForward, history); break;
            case "reload": atom(reload, win.location); break;
            case "click":
                if (!atom(matches, node, "a, button, input, select, summary, [role='button'], [role='link'], [tabindex]")) return { ok: false, error: "unavailable" };
                atom(click, node);
                break;
            case "type": {
                if (!atom(matches, node, "textarea, input:not([type]), input[type=text], input[type=email], input[type=search], input[type=url], input[type=tel], input[type=number]")) return { ok: false, error: "unavailable" };
                if (attr(node, "disabled") !== null || attr(node, "readonly") !== null) return { ok: false, error: "unavailable" };
                const area = tag(node) === "textarea";
                const value = op.clear ? "" : atom(area ? areaValue : inputValue, node);
                if (value.length + op.text.length > 16384) return { ok: false, error: "unavailable" };
                atom(focus, node);
                atom(area ? setAreaValue : setInputValue, node, value + op.text);
                atom(dispatch, node, new BasicEvent("input", { bubbles: true }));
                break;
            }
            case "press": {
                const focused = atom(active, doc);
                if (!isElement(focused) || atom(matches, focused, "iframe, frame, input[type=password], input[type=file], [contenteditable]")) return { ok: false, error: "unavailable" };
                const event = { key: op.key, shiftKey: op.shift, ctrlKey: op.control, altKey: op.alt, metaKey: op.meta, bubbles: true, cancelable: true };
                atom(dispatch, focused, new Keyboard("keydown", event));
                atom(dispatch, focused, new Keyboard("keyup", event));
                break;
            }
            case "select": {
                if (tag(node) !== "select" || attr(node, "disabled") !== null) return { ok: false, error: "unavailable" };
                const entries = atom(options, node);
                if (entries.length > 512) return { ok: false, error: "unavailable" };
                for (let i = 0; i < entries.length; i++) {
                    const value = atom(optionValue, entries[i]);
                    let found = false;
                    for (let j = 0; j < op.values.length; j++) found ||= value === op.values[j];
                    atom(setSelected, entries[i], found);
                }
                atom(dispatch, node, new BasicEvent("input", { bubbles: true }));
                atom(dispatch, node, new BasicEvent("change", { bubbles: true }));
                break;
            }
            case "hover": atom(dispatch, node, new Mouse("mouseover", { bubbles: true })); break;
            case "scroll": atom(node ? scrollElement : scrollWindow, node || win, op.dx, op.dy); break;
            default: return { ok: false, error: "unavailable" };
        }
        return { ok: true, page };
    }

    own(win, "__octoiiBrowserDispatch", { value: (secret, args) => {
        if (secret !== capability || !args || typeof args !== "object") return { ok: false, error: "unavailable" };
        switch (args.kind) {
            case "inspect": return inspect();
            case "act": return act(args);
            case "cite": vetoed = true; picker = { id: args.id, until: now() + 30000 }; return { ok: true, page };
            case "cancel_cite": picker = null; return { ok: true, page };
            case "control": vetoed = args.human; return { ok: true, page };
            default: return { ok: false, error: "unavailable" };
        }
    }});
})();
