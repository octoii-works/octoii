const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

test("the fixed bridge stages approved bytes only on its exact file input", () => {
    class EventTarget {
        events = [];
        addEventListener() {}
        dispatchEvent(event) { this.events.push(event.type); }
    }
    class Node extends EventTarget {
        get nodeType() { return 1; }
        get nodeValue() { return null; }
        get firstChild() { return null; }
        get nextSibling() { return null; }
        get parentElement() { return null; }
        get isConnected() { return true; }
    }
    class Element extends Node {
        attributes = new Map([["type", "file"]]);
        get localName() { return "input"; }
        get previousElementSibling() { return null; }
        getAttribute(name) { return this.attributes.get(name) ?? null; }
        matches(selector) {
            return selector.split(",").some(part => part.trim() === "input" || part.trim() === "input[type=file]");
        }
        getBoundingClientRect() { return { x: 0, y: 0, width: 20, height: 20 }; }
    }
    class HTMLElement extends Element {
        click() {}
        focus() {}
    }
    class HTMLInputElement extends HTMLElement {
        get value() { throw Error("the controller read an input value"); }
        get files() { return this.staged; }
        set files(value) { this.staged = value; }
    }
    class Document extends Node {
        node = new HTMLInputElement();
        get documentElement() { return this.node; }
        get activeElement() { return this.node; }
        querySelector() { return null; }
    }
    class Event { constructor(type) { this.type = type; } }
    class History { back() {} forward() {} }
    class File {
        constructor(parts, name) { this.bytes = Array.from(parts[0]); this.name = name; }
    }
    class DataTransferItemList {
        files = [];
        add(file) { this.files.push(file); return file; }
    }
    class DataTransfer {
        #items = new DataTransferItemList();
        get items() { return this.#items; }
        get files() { return this.#items.files; }
    }

    const context = vm.createContext({
        EventTarget, Node, Element, HTMLElement, HTMLInputElement, Document, Event, File, DataTransfer, DataTransferItemList, History,
        HTMLTextAreaElement: class {}, HTMLSelectElement: class {}, HTMLOptionElement: class {},
        KeyboardEvent: Event, MouseEvent: Event, XMLHttpRequest: class {}, Response: class {},
        crypto: { getRandomValues: bytes => bytes.set([1, 2]) }, document: new Document(),
        console: { error() {}, warn() {}, info() {}, log() {} }, history: {}, location: {},
        getComputedStyle: () => ({}), addEventListener() {},
        webkit: { messageHandlers: { octara: { postMessage: async () => "null" } } },
    });
    context.window = context;
    const source = fs.readFileSync(path.join(__dirname, "..", "octoii-browser-bridge.js"), "utf8");
    vm.runInContext(source.replace("__OCTOII_BROWSER_CAPABILITY__", '"fixture"'), context);
    const invoke = args => context.__octoiiBrowserDispatch("fixture", args);
    const input = context.document.node;
    const [element] = invoke({ kind: "inspect" }).elements;
    assert.equal(element.role, "file-input");
    assert.equal(element.name, "");
    const files = [{ name: "fixture.txt", bytes: [0, 127, 255] }];
    const upload = (overrides = {}, human = true) => invoke({
        kind: "act", human, operation: { op: "upload", target: element.ref, files, ...overrides },
    });
    assert.equal(upload({}, false).error, "controlled");
    assert.equal(upload({ target: "d1-2-999" }).error, "stale");
    assert.equal(upload({ files: [...files, ...files] }).error, "unavailable");
    input.attributes.set("webkitdirectory", "");
    assert.equal(upload().error, "unavailable");
    assert.equal(input.files, undefined);
    input.attributes.delete("webkitdirectory");
    assert.equal(upload().ok, true);
    assert.deepEqual(input.files[0].bytes, files[0].bytes);
    assert.equal(input.files[0].name, "fixture.txt");
    assert.deepEqual(input.events, ["input", "change"]);
});
