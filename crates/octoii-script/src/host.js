(function () {
  const PromiseType = Promise;
  const ErrorType = Error;
  const then = Function.prototype.call.bind(PromiseType.prototype.then);
  const resolve = PromiseType.resolve.bind(PromiseType);
  const race = PromiseType.race.bind(PromiseType);
  const all = PromiseType.all.bind(PromiseType);
  const allSettled = PromiseType.allSettled.bind(PromiseType);
  const any = PromiseType.any.bind(PromiseType);
  const dependencies = new WeakMap();
  const signals = new WeakMap();
  const signalToken = {};
  let active;

  function abortError() {
    const error = new ErrorType("The operation was aborted");
    error.name = "AbortError";
    return error;
  }

  class AbortSignal {
    constructor(token) {
      if (token !== signalToken) throw new TypeError("Illegal AbortSignal constructor");
      signals.set(this, { aborted: false, reason: undefined, listeners: new Set() });
    }
    get aborted() { return signals.get(this).aborted; }
    get reason() { return signals.get(this).reason; }
    throwIfAborted() { if (this.aborted) throw this.reason; }
    addEventListener(type, listener) {
      if (type === "abort" && typeof listener === "function") signals.get(this).listeners.add(listener);
    }
    removeEventListener(type, listener) {
      if (type === "abort") signals.get(this).listeners.delete(listener);
    }
  }

  class AbortController {
    #signal = new AbortSignal(signalToken);
    get signal() { return this.#signal; }
    abort(reason = abortError()) {
      const record = signals.get(this.#signal);
      if (record.aborted) return;
      record.aborted = true;
      record.reason = reason;
      const event = { type: "abort", target: this.#signal };
      const listeners = [...record.listeners];
      record.listeners.clear();
      for (const listener of listeners) {
        try { listener.call(this.#signal, event); } catch (_) {}
      }
    }
  }

  function follow(target, value) {
    const source = dependencies.get(value);
    if (source && source !== target) target.parents.add(source);
  }

  function record() {
    return { calls: new Set(), parents: new Set(), cancelled: false };
  }

  function track(promise, branch) {
    dependencies.set(promise, branch);
    const clear = () => {
      branch.calls.clear();
      branch.parents.clear();
    };
    then(promise, clear, clear);
    return promise;
  }

  function chain(callback, branch) {
    if (typeof callback !== "function") return callback;
    return function (value) {
      const previous = active;
      active = branch;
      try {
        const next = callback(value);
        follow(branch, next);
        return next;
      } finally {
        active = previous;
      }
    };
  }

  PromiseType.prototype.then = function (onFulfilled, onRejected) {
    const branch = record();
    follow(branch, this);
    return track(then(this, chain(onFulfilled, branch), chain(onRejected, branch)), branch);
  };

  function aggregate(combine, values) {
    let inputs;
    try {
      inputs = [...values];
    } catch (error) {
      return PromiseType.reject(error);
    }
    const branch = record();
    for (const input of inputs) follow(branch, input);
    return track(combine(inputs), branch);
  }

  PromiseType.all = values => aggregate(all, values);
  PromiseType.allSettled = values => aggregate(allSettled, values);
  PromiseType.any = values => aggregate(any, values);

  function callsOf(root) {
    const calls = new Set();
    const visited = new Set();
    const work = root ? [root] : [];
    while (work.length) {
      const branch = work.pop();
      if (visited.has(branch)) continue;
      visited.add(branch);
      for (const call of branch.calls) calls.add(call);
      for (const parent of branch.parents) work.push(parent);
    }
    return calls;
  }

  PromiseType.race = function (values) {
    let inputs;
    try {
      inputs = [...values];
    } catch (error) {
      return PromiseType.reject(error);
    }
    let finished = false;
    function finish(winner) {
      if (finished) return;
      finished = true;
      const winningBranch = dependencies.get(inputs[winner]);
      const winningCalls = callsOf(winningBranch);
      for (let i = 0; i < inputs.length; i++) {
        const branch = dependencies.get(inputs[i]);
        if (i === winner || !branch || branch === winningBranch) continue;
        branch.cancelled = true;
        for (const cancel of callsOf(branch)) {
          if (!winningCalls.has(cancel)) cancel();
        }
      }
    }
    return aggregate(race, inputs.map((input, i) => {
      const result = then(resolve(input), value => {
        finish(i);
        return value;
      }, error => {
        finish(i);
        throw error;
      });
      const branch = record();
      follow(branch, input);
      dependencies.set(result, branch);
      return result;
    }));
  };

  Object.defineProperty(globalThis, "AbortSignal", { value: AbortSignal });
  Object.defineProperty(globalThis, "AbortController", { value: AbortController });

  function wrapTool(nativeTool) {
    return function (argument, options) {
      const signal = options?.signal;
      const controller = signal === undefined ? undefined : signals.get(signal);
      if (signal !== undefined && !controller) throw new TypeError("Tool signal must be an AbortSignal");
      if (controller?.aborted) return PromiseType.reject(controller.reason);
      if (active?.cancelled) return PromiseType.reject(abortError());
      const [promise, nativeCancel] = nativeTool(argument, new ErrorType().stack);
      const branch = record();
      let pending = true;
      function cancel() { if (pending) nativeCancel(); }
      function settled() {
        pending = false;
        branch.calls.delete(cancel);
        controller?.listeners.delete(cancel);
      }
      branch.calls.add(cancel);
      dependencies.set(promise, branch);
      if (active) active.parents.add(branch);
      controller?.listeners.add(cancel);
      then(promise, settled, settled);
      return promise;
    };
  };

  wrapTool.namespace = function wrapNamespace(target, noteMissing, prefix = "") {
    const children = new WeakMap();
    return new Proxy(target, {
      get(target, key) {
        const value = target[key];
        if (typeof key !== "string" || key === "then") return value;
        const path = prefix + key;
        if (value === undefined) noteMissing(path, new ErrorType().stack);
        if (value === null || typeof value !== "object") return value;
        if (!children.has(value)) children.set(value, wrapNamespace(value, noteMissing, path + "."));
        return children.get(value);
      },
    });
  };
  return wrapTool;
})()
