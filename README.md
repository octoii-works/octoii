# Octoii

Octoii is a portable coding agent under development. The design puts one Zig core behind a native CLI, an embedded library and a WebAssembly host. Each host supplies its own workspace and model access.

**Current status** — The library runs a recoverable Thread with fixed model responses, six built-in workspace and process tools, and QuickJS-ng Code Mode. It supports disk journals, structured compaction through an injected model callback, and scoped instructions and skills. The CLI currently supports help and version output. Live providers, a native workspace executor, interactive terminal and public C ABI are planned for Phase 3.

## Build

Use Zig 0.17.1. Zig fetches pinned QuickJS-ng, stb, stb_image_resize and libwebp sources. The resulting library needs no external image commands.

```sh
zig build test
zig build -Doptimize=ReleaseSafe
./zig-out/bin/octoii --help
./zig-out/bin/octoii --version
```

## In-memory tool calls

Use `Thread.initWithOptions` with `.before_tool_call = true` to receive a `run_hook` effect before each call. Return `hook_resolved` with the same ticket and a decision. Only `invoke_tool` authorizes the host to execute the action. A pending decision leaves the call suspended in memory. The host must enforce its current restrictions when performing the operation.

The in-memory `write` action requires `path`, `content` and `version`. Version zero requires a new file. To replace a file, supply the positive version returned by `read`. A stale version fails without changing the file.

### File and search conventions

- `read` uses a one-based line offset. A page contains at most 2,000 lines and 64 KiB, with the original line endings. Continue at `Result.next_offset`. A single line larger than the byte budget returns `LineTooLong`.
- For PNG, JPEG, GIF, WebP and BMP, `read` detects the format from the file contents. Omit line ranges. The attachment in `Result.image` carries the returned bytes, dimensions and MIME type. Text-only models (`.image_input = false`) receive a paired tool error.
- Upright images within 1,568 pixels on the long edge and 3.75 MiB pass through unchanged. Larger images are fitted to that edge without upscaling and encoded as PNG. The host samples the first frame, preserves aspect ratio and alpha, and halves the target edge until the PNG fits the byte budget. The workspace file and its version stay unchanged.
- Source limits are 20 MiB, 32,768 pixels per axis and 33,554,432 pixels total. The host checks headers before decoding. For JPEG, PNG and WebP, the host reads EXIF orientation before deciding whether to convert. All eight orientations are supported, including mirrored layouts. When correction is needed, the host transforms the first frame after fitting and returns an upright PNG without the orientation tag, even for small inputs. Missing or invalid orientation metadata leaves pixel order unchanged.
- `edit` requires the current version and one exact, nonempty match. It rejects ambiguous matches, including overlapping occurrences. Bytes outside the replacement are unchanged.
- `glob` supports `*`, `?`, entire `**` segments and flat alternatives such as `src/**/*.{ts,zig}`. Square brackets in paths are literal. Patterns without a slash match basenames at any depth.
- `grep` searches text lines, skips invalid UTF-8 and NUL-containing files, and accepts an optional `include` glob. Use `literal: true` for exact text or `ignoreCase: true` for ASCII case folding. The bounded regex subset includes anchors, dot, grouping, alternation, ASCII ranges, `\d`, `\w`, `\s` and the quantifiers `*`, `+`, `?`. Counted repeats, lookaround and backreferences are unsupported.
- Both searches accept a workspace-relative `path`, skip hidden descendants unless `hidden` is true, and return JSON with `matches` and an optional `nextOffset`. Offsets count matches from zero. Results sort by path then line. The default limit is 100 rows, with a maximum of 200 and a 64 KiB page budget. Use the same workspace contents across pages.
- The in-memory prototype limits searches to workspaces with at most 16,384 files, 8 MiB of scanned file content per grep request and a shared matcher work budget. Exceeding a budget fails the request instead of claiming a complete search.

### Trusted shell host

Shell is disabled by default. To enable it, set `tools.shell` on the Thread and route an authorized shell invocation to `octoii.shell.run` on macOS or Linux. The host supplies an open working directory and environment map. The in-memory executor never launches processes. Keep the returned output alive through `thread.step`, then call `deinit`.

For trusted commands, `run` invokes `/bin/sh -c`. Use `runWithPolicy` to deny execution or supply an absolute isolation launcher and its arguments. The launcher must enforce the desired OS restrictions before starting the shell. A failed launcher never falls back to trusted execution.

The deadline covers capture and process exit, even after both pipes close. The default is 120 seconds and the maximum is 600 seconds via `timeoutMs`. Capture is capped at 1 MiB per stream. Previews keep the last 16 KiB of each stream. Run in an `std.Io` concurrent task to support cancellation. Cancellation and timeout kill the process group. Descendants that create another session require host containment. Reconcile possible side effects before retrying.

## Code Mode

The seventh tool, `execute`, accepts a JavaScript async function body. The core evaluates the script in QuickJS-ng. An approved parent script does not approve its children. Each child has a separate ticket and a parent operation ID.

```js
const file = await tools.read({ path: "config.json" })
return JSON.parse(file.structuredContent.text).model
```

Register external tools in `Options.bindings`. Keep the bindings immutable for the lifetime of the Thread. Each has a name, nonzero version, description and JSON object schema. The supported subset includes typed properties, required fields, nested arrays, string enums and boolean `additionalProperties`. Unsupported constraints fail admission. `Options.external` is a name-only shorthand for version 1. Only mark read-only, retry-safe bindings as `parallel`. The host enforces permissions and provides MCP connections.

Use `tools.search()`, `tools.describe("repo.lookup")` and `tools["repo.lookup"]({ q: 3 })` for discovery and invocation. Call `image((await tools.read({path:"photo.jpg"})).structuredContent)` to return one selected attachment. A script may issue up to 32 calls. Compatible reads run together. Direct results enter history in declaration order. Script promises settle in delivery order, preserved by replay in a fresh VM with the original clock and seed. QuickJS has a 16 MiB heap limit, a 256 KiB stack limit, an interrupt budget and a pending-job limit.

A before hook can supply replacement JSON in `hook_resolved.arguments` with an allow decision. The core validates it and asks for fresh approval on a new attempt. Only the latest ticket can authorize execution.

Enable `after_tool_call` to receive `run_after` for completed host actions. Reply with `transformed` using the same ticket. The hook can replace displayed text without changing execution status.

## Recovery and request planning

Use `journal.Journal.init` in memory or `Journal.open` with a dedicated native directory per Thread. Drive the Thread exclusively through `Journal.step`. It holds dependent effects until commit succeeds. On a lost acknowledgement, retry `publish` on the same instance without resubmitting the event. The single-writer journal stores a CBOR checkpoint, segmented JSONL history and content-addressed attachments. Use `collect` to reclaim unreachable blobs.

After reopening, call `restore` with matching options for full history or `restoreWindow` for the pinned messages and recent context. Window recovery keeps placeholders for covered positions, so memory usage still grows with the number of messages. Call `hydrate` before accessing older messages directly. Journal-backed history tools load them automatically. Scripts can use `tools.history.search(query, offset, limit)` and read a returned `history://` reference.

Send `resume_pending` once after restore to re-present hooks and retry outstanding model requests and eligible reads. The attempt number changes on retries. Inspect `pending()` for unresolved mutations and supply their reconciled result on the original ticket. The core never automatically repeats an uncertain write, shell command or ordinary external call.

Use `preparation.Material.discoverNative` with directory handles for scoped instructions and a skill index. Skill metadata currently supports single-line fields. Check `changedNative` before writes and reload changed material. Pass a request effect, token counter and summary callback to `compaction.prepareCommitted` to obtain the model conversation. It selects complete batches, validates the structured summary and commits the new projection before release.

Run the cross-target suite using Node.js with WASI Preview 1:

```sh
zig build test -Dtarget=wasm32-wasi
```

## QuickJS-ng feasibility probe

```sh
zig build probe -Dquickjs-probe=true
```

This opt-in step uses QuickJS-ng 0.18.0 and Node.js with WASI Preview 1 (tested on Node 26.15.1). Zig fetches the pinned sources on demand. The same [probe](probes/quickjs.zig) runs as a native executable and as a wasm32-wasi command. Node runs the test harness, while QuickJS-ng executes the script in both targets.

The fixture suspends two reads, resolves B, disposes the VM, replays B in a fresh VM and then resolves A. It checks Promise ordering, loop interruption, memory limits and allocator cleanup. Only fixed test code runs. The probe measures the engine separately from the in-memory Thread integration. See the [measurements and scope](docs/ROADMAP.md).

## Design

Start with the [approved RFCs](docs/rfcs/0000-architecture.md) and [implementation roadmap](docs/ROADMAP.md), both in Chinese. See the [engineering guide](AGENTS.md) for development and verification rules.

## Earlier terminal runtime

The previous source, build files, headers and documentation are preserved at commit [c6abb679](https://github.com/octoii-works/octoii/tree/c6abb679b883fe4c2a95729366a114a60f2f5cc5), tagged `archive/terminal-runtime-v1`. To inspect its build requirements without switching branches, run:

```sh
git show c6abb679:README.md
```

[MIT license](LICENSE)
