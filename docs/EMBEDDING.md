# Embedding Octoii (C ABI v3 & WASI)

Octoii exposes its portable `Thread` kernel over a minimal C ABI and WebAssembly WASI reactor so C, Swift, Kotlin, Node.js, and browser hosts can drive identical deterministic sessions without depending on the native CLI or MCP stack.

## Versions

- **C ABI**: `3` (`octoii_abi_version()`)
- **JSON Wire Envelope**: `2` (`octoii_wire_version()`)
- **Storage Format**: `1` (`octoii_storage_version()`)

## Public C Interface (`packages/core/include/octoii.h`)

The static library (`liboctoii.a` / `octoii.lib`) and WASI reactor (`octoii-reactor.wasm`) export 12 symbols:

| Symbol | Purpose |
|---|---|
| `octoii_abi_version`, `octoii_wire_version`, `octoii_storage_version` | Query compiled ABI, wire, and storage versions |
| `octoii_create(abi, json, len, out)` | Create a serialized `octoii_thread` handle from a JSON options envelope (verifying `abi == OCTOII_ABI`) |
| `octoii_step(thread, json, len)` | Submit one JSON input envelope (`prompt`, `loaded`, `committed`, `model_event`, `tool_result`, `restore`, `replace_bindings`, etc.) |
| `octoii_retry_output(thread)` | Retry encoding pending outputs after `OCTOII_OUTPUT_PENDING` without re-running `Thread.step` |
| `octoii_fork(child, parent, timestamp_ms)` | Fork an idle `parent` into a freshly created `child` handle (created beforehand via `octoii_create`) |
| `octoii_data(thread, slot)` / `octoii_len(thread, slot)` | Read the latest output buffer (`slot == 0` is UTF-8 JSON; `slot == index + 1` is binary payload; borrowed until the next mutating call or destroy) |
| `octoii_alloc(len)` / `octoii_free(ptr, len)` | Optional linear-memory allocator helpers for host input buffers |
| `octoii_destroy(thread)` | Release the thread handle and all owned state |

## Host Rules

1. **Single serialized caller**: Never re-enter `octoii_step` while consuming outputs from the previous step.
2. **Copy before advancing**: Buffers returned by `octoii_data(thread, slot)` / `octoii_len(thread, slot)` are valid only until the next mutating call (`octoii_step`, `octoii_retry_output`, `octoii_fork`) or `octoii_destroy`. Under WebAssembly, re-acquire `Uint8Array` views after any call that may grow linear memory.
3. **Ordered consumption**: Process the returned `outputs` array strictly in order (empty, events-only, actions-only, or interleaved); queue immediate host results for subsequent `octoii_step` calls.
4. **Immutable `ExecutionEnv`**: Configure `env` in `octoii_create` options; switch environments by creating a new `octoii_thread` with the target `env` (or forking into one via `octoii_fork`).

## Envelope Format

Every input and output frame carries explicit version headers:

```json
{"wire": 2, "storage": 1, "options": {"id": "00000000000070008000000000000001", "model": "demo/one"}}
{"wire": 2, "storage": 1, "input": {"type": "prompt", "timestamp": 1, "content": [{"type": "text", "text": "hello"}]}}
{"wire": 2, "storage": 1, "outputs": [{"event": {"type": "input_accepted", "entry": "1", "turn": "1"}}]}
```

## Building Artifacts

```sh
# Standalone core package (liboctoii.a + octoii.h / octoii-reactor.wasm)
(cd packages/core && zig build -Doptimize=ReleaseSafe)
(cd packages/core && zig build -Dtarget=wasm32-wasi -Doptimize=ReleaseSafe)

# Workspace native static library + C probe
zig build embed -Doptimize=ReleaseSafe

# Workspace WASI reactor (wasm32-wasi)
zig build embed -Dtarget=wasm32-wasi -Doptimize=ReleaseSafe

# Cross-compile C SDK for Windows / Linux / macOS
zig build -Dtarget=x86_64-linux-musl -Doptimize=ReleaseSafe
zig build -Dtarget=aarch64-linux-musl -Doptimize=ReleaseSafe
zig build -Dtarget=aarch64-macos -Doptimize=ReleaseSafe
zig build -Dtarget=x86_64-windows-gnu -Doptimize=ReleaseSafe
```

Cross-host equivalence across Zig, strict ISO C11 (`probes/embed.c`), Node WASI (`probes/embed.mjs`), and headless Chrome (`probes/browser.py`) is verified against identical frame traces.
