(() => {
  // This is installed in a private Chromium isolated world per document.
  // This helper returns DOM projections only. It has no storage, cookie,
  // header, arbitrary evaluation, network, or file-path operation.
  if (Object.hasOwn(globalThis, "__octoiiHostPage")) return;
  const nonce = [...crypto.getRandomValues(new Uint32Array(4))]
    .map(part => part.toString(16).padStart(8, "0")).join("");
  const ids = new WeakMap();
  const refs = new Map();
  let next = 0;
  const selector = "a[href], button, input, textarea, select, summary, [role], [tabindex], h1, h2, h3, main, nav";
  const editors = "input, textarea, select, [role=textbox], [contenteditable], [contenteditable] *";
  const ghosts = "[hidden], [aria-hidden=true], script, style, template, iframe, frame, object, embed";
  const blocked = "input[type=password], input[type=hidden], input[type=file], [contenteditable], [contenteditable] *";

  function scrub(value) {
    const text = String(value ?? "").slice(0, 160).replace(/[\u0000-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/g, " ").trim();
    return /password|secret|cookie|bearer|credential|authorization|token|https?:\/\/|\S+@\S+|\b[0-9a-f]{32,}\b/i.test(text) ? "" : text;
  }

  function label(node) {
    if (node.matches(editors)) return "";
    const named = scrub(node.getAttribute("aria-label") || node.getAttribute("alt") || node.getAttribute("title"));
    if (named) return named;
    let text = "";
    let visited = 0;
    function walk(root, depth) {
      for (let child = root.firstChild; child && visited++ < 24 && text.length < 160; child = child.nextSibling) {
        if (child.nodeType === Node.TEXT_NODE) text += child.nodeValue.slice(0, 160 - text.length);
        if (child.nodeType === Node.ELEMENT_NODE && depth < 3 && !child.matches(`${editors}, ${ghosts}`)) walk(child, depth + 1);
      }
    }
    walk(node, 0);
    return scrub(text);
  }

  function role(node) {
    const aria = node.getAttribute("role");
    if (/^(button|checkbox|combobox|dialog|heading|link|list|listitem|main|navigation|option|radio|slider|switch|tab|table|textbox|menuitem)$/.test(aria ?? "")) return aria;
    if (node.matches("a[href]")) return "link";
    if (node.matches("button,summary")) return "button";
    if (node.matches("input[type=file]")) return "file-input";
    if (node.matches("input[type=checkbox]")) return "checkbox";
    if (node.matches("input[type=radio]")) return "radio";
    if (node.matches("input,textarea")) return "textbox";
    if (node.matches("select")) return "combobox";
    if (node.matches("h1,h2,h3")) return "heading";
    if (node.matches("main,nav")) return "region";
    return "focusable";
  }

  function ref(node) {
    let id = ids.get(node);
    if (!id || !refs.has(id)) {
      id = `d${nonce}-${++next}`;
      ids.set(node, id);
      refs.set(id, node);
      if (refs.size > 768) refs.delete(refs.keys().next().value);
    }
    return id;
  }

  function element(id) {
    const node = refs.get(id);
    return node?.isConnected ? node : null;
  }

  function inspect() {
    const elements = [];
    const emitted = new WeakMap();
    const walker = document.createTreeWalker(document, NodeFilter.SHOW_ELEMENT, {
      acceptNode(node) { return node.matches(ghosts) ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT; },
    });
    for (let visited = 0, node; visited < 900 && elements.length < 96 && (node = walker.nextNode()); visited++) {
      if (!node.matches(selector) || node.matches("input[type=password], input[type=hidden]")) continue;
      const rect = node.getBoundingClientRect();
      if (!rect.width || !rect.height || getComputedStyle(node).visibility !== "visible") continue;
      let parent = node.parentElement;
      let parentRef = null;
      for (let depth = 0; parent && depth < 12; depth++, parent = parent.parentElement) {
        if (emitted.has(parent)) { parentRef = emitted.get(parent); break; }
      }
      const id = ref(node);
      elements.push({ ref: id, parent: parentRef, role: role(node), name: label(node), disabled: node.matches(":disabled,[aria-disabled=true]"), rect: {
        x: Math.round(Math.max(-65536, Math.min(65536, rect.x))),
        y: Math.round(Math.max(-65536, Math.min(65536, rect.y))),
        width: Math.round(Math.min(65536, rect.width)), height: Math.round(Math.min(65536, rect.height)),
      }});
      emitted.set(node, id);
    }
    return { title: scrub(document.title), loading: document.readyState === "loading", elements };
  }

  function upload(node, files) {
    if (!node.matches("input[type=file]:not(:disabled)") || node.hasAttribute("webkitdirectory") || node.hasAttribute("directory")
      || (!node.multiple && files.length !== 1)) return "unsupported";
    const transfer = new DataTransfer();
    for (const file of files) {
      transfer.items.add(new File([new Uint8Array(file.bytes)], file.name, { lastModified: 0 }));
    }
    node.files = transfer.files;
    emit(node, ["input", "change"]);
    return "ok";
  }

  function emit(node, events) {
    // A site's handlers may open a modal. Complete the typed request before
    // dispatching events so the caller can send the separate dialog command.
    setTimeout(() => {
      if (!node.isConnected) return;
      for (const type of events) node.dispatchEvent(new Event(type, { bubbles: true }));
    }, 0);
  }

  Object.defineProperty(globalThis, "__octoiiHostPage", { value: args => {
    if (args.op === "inspect") return inspect();
    const node = args.target ? element(args.target) : document.activeElement;
    if (args.target && !node) return "stale";
    if (args.op === "upload") return upload(node, args.files);
    if (node?.matches(blocked)) return "unsupported";
    switch (args.op) {
      case "click":
        if (!node?.matches(selector) || node.matches(":disabled,[aria-disabled=true]")) return "unsupported";
        setTimeout(() => { if (node.isConnected) node.click(); }, 0);
        break;
      case "type":
        if (!node?.matches("textarea,input:not([type]),input[type=text],input[type=email],input[type=search],input[type=url],input[type=tel],input[type=number]")
            || node.matches(":disabled,[readonly]")) return "unsupported";
        node.focus();
        node.value = args.clear ? args.text : node.value.slice(0, 16384 - args.text.length) + args.text;
        emit(node, ["input"]);
        break;
      case "press":
        if (!node || node.matches("iframe,frame")) return "unsupported";
        setTimeout(() => {
          if (!node.isConnected) return;
          for (const type of ["keydown", "keyup"]) node.dispatchEvent(new KeyboardEvent(type, {
            key: args.key, shiftKey: args.shift, ctrlKey: args.control, altKey: args.alt, metaKey: args.meta,
            bubbles: true, cancelable: true,
          }));
        }, 0);
        break;
      case "select":
        if (!node?.matches("select:not(:disabled)") || node.options.length > 512) return "unsupported";
        for (const option of node.options) option.selected = args.values.includes(option.value);
        emit(node, ["input", "change"]);
        break;
      case "hover":
        if (!node) return "unsupported";
        setTimeout(() => {
          if (node.isConnected) node.dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
        }, 0);
        break;
      case "scroll": (args.target ? node : window).scrollBy(args.dx, args.dy); break;
      default: return "unsupported";
    }
    return "ok";
  }});
})();
