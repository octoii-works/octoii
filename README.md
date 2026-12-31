# Octoii

Octoii is a portable coding agent kernel in Zig. The [RFCs](docs/rfcs/0000-architecture.md) define the target behavior. The [roadmap](docs/ROADMAP.md) tracks implementation and acceptance.

The native CLI, Zig library, [C ABI and WASI reactor](docs/EMBEDDING.md) drive the same Thread kernel. The [previous runtime](https://github.com/octoii-works/octoii/tree/archive/agent-runtime-v1) remains available at the Git tag `archive/agent-runtime-v1`.

## Build and verify

Use Zig 0.17.1. The build links libc, QuickJS-ng and the pinned image codecs. On Linux and macOS the library also includes a process status helper. Node.js runs the optional WASI tests and QuickJS-ng probe.

```sh
zig fmt --check build.zig src
zig build test
zig build test -Doptimize=ReleaseSafe
zig build -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi
zig build probe -Dquickjs-probe=true
zig build embed -Doptimize=ReleaseSafe
zig build embed -Dtarget=wasm32-wasi -Doptimize=ReleaseSafe
node probes/embed.mjs zig-out/bin/octoii-native-probe zig-out/bin/octoii-c-probe zig-out/bin/octoii-reactor.wasm
```

The [public consumer test](probes/kernel.zig) imports `octoii` through the build module. The core tests include [image handling](src/env/image.zig) and [pattern matching](src/tools/pattern.zig). The [QuickJS-ng probe](probes/quickjs.zig) checks fixed scripts on native and WASI. Other probes that depend on the previous runtime remain as migration fixtures.

For [browser parity](docs/EMBEDDING.md#browser-host), run `python3 probes/browser.py` after both embed builds. The fixture starts Chrome in a temporary profile and compares the WASI output with native C.

To exercise OAuth on macOS or Linux, run `zig build oauth-bin` and `python3 probes/oauth.py`. The probe uses Python 3, the OpenSSL command line, a loopback HTTPS issuer and a temporary credential directory. It tests Provider and MCP discovery, PKCE, concurrent refresh, logout and revoked grants. The issuer simulates the authorization redirect. The probe does not open a real login page or change system trust.

## Native CLI

Build on macOS or Linux with `zig build -Doptimize=ReleaseSafe`. The executable is `zig-out/bin/octoii`. For development, `zig build run -- --help` forwards arguments to the same entry point.

Run `octoii --list-providers` to print the built-in connection presets as tab-separated provider IDs, protocols and base URLs. It works offline before configuration and lists no model IDs or capacities.

Run `octoii --check-config` to validate both user and project settings offline. This also checks project MCP declarations without enabling them. The check uses the CLI parsers, verifies the selected model if present and checks the combined server limit. It does not read credentials, contact a provider, start commands or create a Thread. Invalid settings return exit status 2 with a file label and a schema path when available.

A native install includes four [Draft 2020-12 schemas](docs/config.schema.json) under `share/octoii/`. Keep the files together for relative references. Set the optional `$schema` field to the appropriate file URI in your editor. Octoii treats this field as an editor hint and never fetches it.

| Settings file | Schema |
| --- | --- |
| `~/.octoii/config.json` | [config.schema.json](docs/config.schema.json) |
| `.octoii/config.json` | [project-config.schema.json](docs/project-config.schema.json) |
| `~/.octoii/mcp.json` | [mcp.schema.json](docs/mcp.schema.json) |
| `.octoii/mcp.json` | [project-mcp.schema.json](docs/project-mcp.schema.json) |

Create a private `~/.octoii` directory with mode 0700. Put a model selection and the model's documented window in `~/.octoii/config.json`. Replace the example model ID and window below with your actual deployment.

```json
{
  "model": "openrouter/example/model",
  "providers": {
    "openrouter": {
      "models": {
        "example/model": { "contextWindow": 128000 }
      }
    }
  }
}
```

For the OpenRouter preset, supply `OPENROUTER_API_KEY` through your environment or use a private `~/.octoii/auth.json` file with mode 0600. Each API key entry in that file has `baseUrl` and `apiKey`. A file entry must match the exact HTTPS endpoint. Preset environment keys are used only when that entry is missing and the endpoint matches the preset. Custom endpoints accept `protocol`, `baseUrl`, `stream` and `auth`. Use `"auth": "none"` for an unauthenticated local endpoint. The CLI reads project settings from the Git root or the current directory. A project can add model definitions, but cannot override provider endpoints or remove user tool exclusions.

```sh
zig-out/bin/octoii
zig-out/bin/octoii -p "Read README.md and summarize the build steps."
git diff | zig-out/bin/octoii -p --json "Review these changes."
zig-out/bin/octoii -c
zig-out/bin/octoii -p -r THREAD_ID "Check the earlier change."
```

File tools run with the current user's permissions and can change files without confirmation. Shell is off by default. Pass `--shell` to enable it. Use `-m provider/model` to select a configured model. In print mode stdout carries the final answer, or versioned JSONL with a single final `result` when using `--json`. Failures return exit status 2. If a tool is temporarily offline before dispatch, print mode can exit with status 3 and a resumable Thread ID. JSONL reports `status: waiting`, `code: ToolBindingUnavailable`, the tool name in `text`, `threadId` and `turnId`. Run `octoii -p -r <id>` after restoring the connection. The CLI stores threads under `~/.octoii/threads/<id>/`. Both resume options check the working directory.

If a commit receipt is lost, the native driver checks the published bytes before releasing dependent actions. If verification fails, the CLI reports `CommitUnconfirmed` and exits with status 2. Inspect the thread and any external changes before retrying. Run `zig build publication-bin` followed by `python3 probes/publication.py` to exercise both outcomes in an isolated test process.

The line-oriented terminal supports `/new`, `/resume [id]`, `/fork`, `/gc`, `/context`, `/compact`, `/unprocessed`, `/reload`, `/help` and `/exit`. Use Tab for command completion, Up and Down for input history, and Shift+Enter for a newline on terminals that report it. Bracketed paste is treated as prompt text, even when it begins with a slash.

Press Enter during a model request, retry delay or tool call to add guidance. The [native driver](src/native/driver.zig) confirms acceptance after the storage commit. The current request stays frozen and the next model step receives the guidance. During standalone compaction, the first submission starts a turn that waits for the summary. Further submissions steer that turn. Use `/compact` while busy to request compaction at a step boundary.

Esc cancels the current turn or standalone compaction. Ctrl+C clears a draft first. Ctrl+D on empty input cancels active work and exits. Cancellation cannot undo external changes. Use `/unprocessed` for ten previews of unused guidance, `/unprocessed next` for the next page and `/unprocessed ID` to inspect a specific entry. These commands read committed history across compaction boundaries. Newer turns appear first. Within a turn, guidance stays in acceptance order. A new commit invalidates the page cursor. Interrupting an MCP call retires its connection.

The native driver runs up to eight independent `read`, `grep` and `glob` calls concurrently. A top-level batch containing a sequential call runs in declaration order. Code Mode may issue independent reads together between serial barriers. Workers report completion as it happens. The next model request always pairs top-level results in the original order. Interactive mode uses worker tasks for model requests, retry delays and tools. Only the foreground driver advances the Thread. Tool reports show a bounded argument preview, status, duration, a short edit preview and child counts for `execute`. Press Ctrl+O to toggle details and expand up to four recent results. Use `--verbose` to start with details visible.

### Models and credentials

- `/model` lists configured models. `/model provider/model` saves a Thread preference even during a turn. The current request and its retries keep their original binding. The next logical request uses the selected model. Switches require matching tool capabilities.
- `/model default` clears the preference and uses the configured default. `-m` temporarily overrides the preference. A model selection commits the new config revision without adding messages to history. `/context` shows the effective selection.
- `/reasoning` shows the current level and whether it is inherited. On supported models use `/reasoning high` to save a Thread override, or `/reasoning default` to return to the inherited value. The terminal accepts this command while idle.
- `/login [provider]` starts OAuth when configured. For API key providers it prompts for a hidden key and shows its HTTPS destination. Omitting the provider targets the current selection. Keys are stored in plaintext in the private user file `~/.octoii/auth.json` (0600). Login validates the format and binding locally. The provider verifies the key on the next request.
- `/logout [provider]` removes the stored entry. An existing environment key may still apply. Updates take a cross-process lock and atomically replace the file. Neither command runs in print mode.

SDK hosts can send `Input.configure` or call `NativeDriver.configure` with a `ConfigPatch`. A single commit can change a resolved model binding, reasoning, reserve tokens and recent context budget. Set `inherit` with the resolved default binding to clear the stored model preference. Use `clear` to remove other overrides. The host owns provider and capability validation. A request keeps its original model, options and configuration revision across retries. On restart, read `State.config` under the writer lock and resolve the next binding. If a request is pending, initialize the Thread with its verified original binding and use `restoreWithNext` to supply the next one. Hosts using multiple providers can set `NativeDriver.models` to resolve each request by model reference.

### OAuth and background refresh

For a pre-registered public client, add the following fields to a user provider in `~/.octoii/config.json`. Use the issuer and client ID assigned to your application. The Anthropic preset uses an API key.

```json
{
  "auth": "oauth",
  "oauth": {
    "issuer": "https://id.example.com",
    "clientId": "registered-native-client",
    "scope": "read offline_access"
  }
}
```

Use `/login provider` and follow the printed URL in a browser on the same machine. Register a [native loopback callback](https://www.rfc-editor.org/rfc/rfc8252#section-7.3) at `http://127.0.0.1:{port}/oauth/callback` with a dynamic port. Esc cancels the wait. The client checks the state and issuer and uses [PKCE S256](https://www.rfc-editor.org/rfc/rfc7636). The issuer must advertise the code flow, S256 and same-origin HTTPS authorization and token endpoints. Token responses need Bearer and a positive integer `expires_in`. Request a refresh token using the scopes required by the issuer.

Background OAuth refresh is **off by default**. Expiring credentials are still refreshed on demand before a request. To enable idle renewal for configured providers and enabled HTTP MCP servers, set `"oauthBackgroundRefresh": true` at the top level of `~/.octoii/config.json`, then run `/reload`. Project settings cannot change this option.

When enabled, a host worker runs for the lifetime of the CLI session. It schedules renewal before expiry by 20% of the original lifetime, capped at 60 seconds. It checks for changes from other processes at least every 30 seconds when idle. Login and configuration reload update the schedule. Each request also checks the binding and expiry. Concurrent processes share a file lock and reuse a completed rotation. Transient background failures retry after 15 seconds. A revoked grant requires a new login. Check `/model` or `/mcp` for refresh status. Print mode can refresh existing credentials. Login requires a terminal. Closing Octoii stops the worker.

For an HTTPS MCP server, add only the `oauth` object to its user `mcpServers` entry. Use `/mcp login NAME` and `/mcp logout NAME`. During login the client sends an anonymous `server/discover` without custom headers or session IDs. It uses [MCP protected resource discovery](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/authorization-server-discovery) to read `resource_metadata` from a 401 Bearer challenge. Without a hint it tries the resource-specific well-known path and then the origin. Octoii accepts metadata URLs only on the server or configured issuer origin over HTTPS. Redirects are disabled. The document must identify the exact MCP URL and list the configured issuer.

If a configured scope would omit a required challenge scope, login stops before opening the authorization link. With no configured scope, Octoii requests the challenge scopes or, if absent, the resource's `scopes_supported`. Review the requested scopes in your browser. OAuth cannot be combined with custom Authorization headers. Dynamic registration and incremental authorization after a 403 are unsupported.

Provider and MCP credentials are stored in separate plaintext files, `~/.octoii/auth.json` and `~/.octoii/mcp-auth.json`, both mode 0600. Endpoint, issuer, client ID and scope must match. Logout removes the local record. Remote grants are managed by the issuer.

### MCP tools

The native host starts enabled servers from the user file `~/.octoii/mcp.json` when Code Mode is available. Register only trusted commands and endpoints. Example entries for the two transports follow.

```json
{
  "mcpServers": {
    "local": { "command": "/path/to/server", "args": ["--stdio"] },
    "docs": { "url": "https://example.com/mcp", "description": "Search product documentation" }
  }
}
```

To load `.octoii/mcp.json` from a trusted project, review its commands and URLs, then run `octoii --project-mcp`. The flag also works with `-p`. Project commands run with your user permissions, independently of `--shell`. The flag applies only to this invocation. Without it the CLI ignores project servers, including on resume.

- The project root is the Git root or the launch directory. Relative project `cwd` values resolve there and default to that root.
- Both files use `mcpServers`. A project entry replaces a same-named user entry in full, including any arguments, environment and headers. OAuth declarations are user-only. The effective limit is 16 servers.
- `/mcp` marks project servers. User settings can be reloaded as usual. The flag accepts the project file as read at startup. If its bytes change, `/reload` keeps the previous session. Review the updated file and restart with the flag to load it. This check covers the configuration file only. It does not pin the programs it invokes.

SDK hosts can pass an accepted project document and its absolute root to `McpClient.initLayers`. Both layers are validated before any server starts. Frozen Code Mode calls check the original launch target on recovery. Switching between user and project declarations or changing an endpoint invalidates the old binding even if the tool name and schemas match.

The [MCP client](src/mcp.zig) starts connections concurrently. The CLI waits up to two seconds for the group at startup. On later turns, failed connections retry in the background without repeating that wait. Explicit reconnects and attempts to recover a missing binding still use the shared grace period for new connections. Slower connections continue in the background with a 30-second deadline. A tool-list change starts a paginated refresh, including while the terminal is idle. The previous catalog stays visible while the connection is live and a replacement is pending. Disconnecting withdraws the catalog and discards late results. A failing refresh withdraws that server's tools. The terminal keeps the current draft and shows `refreshing` in `/mcp`. Catalog changes do not start a model turn.

The client starts with [server discovery](https://modelcontextprotocol.io/specification/2026-07-28/server/discover). It sends `server/discover` before any operations. A legacy probe rejection or a one-second stdio probe timeout selects the session handshake. An incompatible modern version stops discovery. Protocol fallback is confined to discovery.

- **2026-07-28** uses per-request metadata, [HTTP routing headers](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http) and [subscriptions/listen](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/subscriptions) for tool-list changes. Notifications must match the acknowledged subscription. The client omits HTTP tools with invalid `x-mcp-header` annotations.
- **Session-based servers** use `initialize` and the negotiated protocol version. The HTTP client opens a [standalone SSE stream](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports) for tool-list changes or enabled session logging and reconnects with the last completed event ID when available. Servers can decline the stream with HTTP 405 and continue using POST responses. Both session transports answer pings.

Two optional settings on each server control workspace sharing and logging. Both are off by default.

- `"roots": true` lets a trusted server request the workspace root, including in print mode. The reply contains one absolute `file://` URI for the Git root or launch directory. It exposes the local path. It does not restrict filesystem access. The host answers [session requests](https://modelcontextprotocol.io/specification/2025-11-25/client/roots) associated with a client operation and [stateless input requests](https://modelcontextprotocol.io/specification/2026-07-28/client/roots) by their original keys. A roots request can share a round with a form. Print mode cannot submit forms.
- `"logLevel": "warning"` requests warnings and higher severities when the server advertises logging. The eight levels run from `debug` to `emergency`. The CLI shows the count and highest severity in `/mcp`. Log text and logger names stay out of CLI output and Thread records. Session servers use [logging/setLevel](https://modelcontextprotocol.io/specification/2025-11-25/server/utilities/logging). For [2026-07-28 logging](https://modelcontextprotocol.io/specification/2026-07-28/server/utilities/logging), which is deprecated in that revision, Octoii requests logs only during tool and resource operations.

SDK hosts set `McpClient.workspace_root` to an absolute POSIX path before connecting and keep it alive until client deinit. `McpClient.log_sink` optionally receives structured `McpClient.Log` values on transport workers. Callbacks can overlap and must copy borrowed fields before returning. Treat messages as untrusted. The client skips payloads over 16 KiB and forwards up to 32 messages per second per connection. The aggregate count includes messages suppressed by that rate limit.

Each stdio connection has a single reader. Tool calls, resource reads and subscriptions keep separate request identities.

If a script needs a previously declared tool that went offline, the CLI tries to reconnect once before waiting. Use `/mcp reconnect` to continue, `/mcp disable NAME` to reject the pending call, or `/cancel` to end the turn. Checking `/mcp` alone does not dispatch a waiting call.

Use `/mcp` for status, `/mcp disable NAME` or `/mcp enable NAME` to change the current session, and `/mcp reconnect` to retry disconnected servers. The next task also retries unavailable servers. Healthy connections stay open. Within the current session, `/reload` reuses unchanged connections, including their enabled state, and rebuilds changed declarations. Invalid configuration leaves the previous session intact. Each call has a 30-second deadline including user interaction. The CLI displays numeric progress when available. Cancellation closes the response stream for stateless HTTP. Other transports send a best-effort cancellation notification. The client retires the interrupted connection. The host never retries an uncertain operation automatically.

The adapter reserves the `mcp` namespace. When a connected server advertises resources, scripts can discover three helpers using `search({namespace: "mcp"})`. Each list call returns a single page. Pass its opaque `nextCursor` to the same method and server. The host forwards a resource URI to the named server without opening it locally.

```js
const page = await tools.mcp.list_resources({server: "docs"});
const templates = await tools.mcp.list_resource_templates({server: "docs"});
if (page.resources.length) {
  const result = await tools.mcp.read_resource({server: "docs", uri: page.resources[0].uri});
  for (const item of result.contents) {
    if (item.text !== undefined) text(item.text);
    if (item.blob && item.mimeType?.startsWith("image/")) {
      image({type: "image", mimeType: item.mimeType, data: item.blob});
    }
  }
}
```

A tool can return text, a structured value, or a single image handle for `image(handle)`. Mixed image and text, multiple images or images combined with structured results are rejected. Resource pages and reads share the 512 KiB script delivery limit.

The terminal handles [session-based elicitation](https://modelcontextprotocol.io/specification/2025-11-25/client/elicitation) and [stateless multi-round requests](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/mrtr) for `tools/call` and `resources/read`. An explicit `input_required` result can continue the operation with a fresh RPC ID, the original arguments and only the latest responses and opaque state. The host accepts at most eight continuations and eight questions in total within the original call deadline. It validates an entire batch before asking the first question. A lost response or malformed result stops the call. Continuation state and answers are never checkpointed.

 A form accepts a flat JSON object with supported primitive fields and enumerated choices. Review it and type `send`, `edit` or `decline`. Esc cancels the question. Unsupported constraints are rejected. Sensitive-field detection is heuristic. Never enter secrets or payment details. When a system URL opener is available, the CLI shows the requesting server and HTTPS destination host. Type `open` to navigate. The URL query and raw answers stay outside Thread and script history.

For a noninteractive SDK host, `McpClient.Shared` serializes calls over one client within a single workspace and credential scope. Bind each Thread separately. Releasing a binding leaves the transport available to other Threads. Use separate clients for interactive callbacks and progress reporting.

SDK hosts can supply `McpClient.handler` before connecting. A callback runs on the operation worker and receives the original ticket, server identity, RPC ID, question and cancellable I/O. Use `pollIdle()` on the serial caller to collect ready connections and start background refreshes. Before dispatch, use `poll()` to join any pending catalog refreshes, then install the updated definitions. An SDK host reloading an idle session in the same environment can call `prepareReload(&previous)` on the fresh client before `connect`. Release the failed candidate or the replaced client before dispatching through the survivor. Without a handler, including in `-p`, the client advertises no elicitation capability. An unexpected input request fails with `input_required`. SDK hosts using OAuth can supply an open private directory in `McpClient.auth_dir` and keep it open until the client is deinitialized.

The [schema probe](probes/schemas.py) uses `jsonschema==4.23.0` in a separate test environment. After installing that test dependency, run `python3 probes/schemas.py zig-out/bin/octoii zig-out/share/octoii` to compare the installed schemas and CLI on the same examples. Runtime checks also cover UTF-8 byte limits, duplicate keys, selected model resolution and cross-file constraints.

Run `python3 probes/cli.py` after building to exercise the terminal, durable resume, file tools and both MCP transports against local fixtures. The [stateless fixture](probes/stateless_mcp.py) covers multi-round input, missing replies and subscription routing. The tests use an isolated home directory and require no provider credentials.

## In-memory Thread

The [consumer test](probes/kernel.zig) shows a complete two-turn driver. Create a Thread with a host-generated UUIDv7 and a ModelRef, then call `step` with one input at a time.

1. Submit a `prompt` with a timestamp in milliseconds, content blocks and an optional request ID. After any required discovery or request ID lookup, a fresh turn emits `committed`, `input_accepted`, `turn_start`, `step_start` and a model effect in that order.
2. Consume the entire output slice before calling `step` again. A model effect carries the ticket, instructions and ordered conversation items. Copy any output needed across calls. The slice and its nested data are borrowed until the next step or deinitialization.
3. Return `model_event` inputs with the same ticket. Send either a complete snapshot in `finished` or indexed `began`, `delta` and `ended` events followed by `finished`. Only a complete successful response enters history. For calls, supply a complete assistant snapshot with tool_call blocks. The kernel assigns fresh CallIds regardless of provider identifiers.
4. A prompt during generation adds guidance to the current turn. The next request consumes it after the complete response. An identical request ID and input returns the original receipt. A conflicting input is rejected.
5. Cancel by the turn's initial entry ID. Dispatch the cancellation effect for the matching model ticket. The kernel closes the stream locally and ignores late events. Unprocessed guidance remains in history and is excluded from subsequent requests.

In-memory commits track a logical JSONL position. They do not survive process exit. The host owns the model operation and should stop it when disposing the Thread. The Thread owns the current history window. Compaction replaces that window. If `Thread.step` returns `OutOfMemory`, retry the same input before sending another one. A confirmed script prefix stays committed while its continuation is retried. The embedding API uses `OutputPending` for an already consumed input whose output still needs encoding. Call `Session.retry` in that case.

Current in-memory limits are 1,024 content blocks per prompt, 1,024 bytes per request ID, 128 queued guidance messages totaling at most 4 MiB of encoded messages, and 128 output items per response. The message codec limits below also apply.

## Models and HTTP

The host can implement [Provider.generate](src/model/provider.zig) directly or use [HttpProvider](src/native/http.zig) with an explicit Zig HTTP client. Bind a list of ModelDefinition values to a provider, specify each model's context window and select the model with a ModelRef. A model's protocol overrides its provider default. The offline presets follow the documented endpoints for [OpenAI](https://developers.openai.com/api/docs/quickstart), [OpenRouter](https://openrouter.ai/docs/api/reference/responses/overview), [DeepSeek](https://api-docs.deepseek.com/) and [Anthropic](https://platform.claude.com/docs/en/api/overview). Presets contain no models or secrets.

1. Pass the HTTP adapter's source fingerprint in ThreadOptions.source. The adapter verifies the fingerprint and the credential's exact HTTPS base URL before sending. Store credentials only in the host. Automatic redirects are disabled.
2. For a model effect, call the provider once with the request and a per-attempt arena. Supply an optional text observer for transient display. Feed the returned ModelResponse back as one finished model event. Keep the response alive until step returns. An observer should never re-enter the Thread.
3. Treat timer effects as absolute Unix millisecond deadlines. Send wake with the matching ticket at or after the deadline. The default policy retries transient failures up to five times with delays of 2, 4, 8, 16 and 32 seconds. Server minimum waits above 60 seconds stop the attempt. Restarting during backoff preserves the deadline, cutoff, attempt and options.
4. Set image_input and provide an ImageResolver for multimodal input. The adapter checks the digest, MIME type and dimensions before encoding. Chat Completions tool results currently require text. Unsupported projections fail before the HTTP request.

Pass a known model output capacity as `ThreadOptions.max_output_tokens` and keep it on each `ModelBinding.max_output_tokens` when switching models. Set the requested generation limit separately in `ThreadOptions.model_options.max_output_tokens` or `ModelBinding.options.max_output_tokens`. The kernel rejects an explicit limit above a declared capacity. The HTTP encoder checks the final wire budget. Messages currently rejects explicit reasoning levels. Supported Responses and Completions models encode `off` as `none`.

External providers can attach opaque `providerData` to reasoning or tool-call blocks in the final snapshot. Use a stable, non-secret `source` fingerprint that distinguishes endpoints, protocols and implementations. Octoii retains this data only for a bound source and projects it only to a matching model and source. Ordinary events and summaries omit it. Raw history and storage commits contain the original data. Treat them as private. The built-in HTTP encoders never forward arbitrary provider JSON.

Run `python3 probes/messages_retry.py` against the installed CLI to test interrupted streams, replay after a model switch, and usage accounting on a local Messages endpoint.

### Host credential sources

With the native SDK, resolve credentials in the model resolver for every attempt, including retries and recovery. Use the [parsed provider choice](src/host/config.zig) and the same endpoint that produced the request fingerprint.

```zig
const choice = try config.lookup(ref);
adapter.credentials = try choice.resolveCredentials(arena, runtime, &vault, env);
```

Pass `null` for an unused source. The order is an explicit `?oct.Credentials`, the host store and the preset environment key. The store implements `pub fn lookup(self: *Vault, arena: std.mem.Allocator, choice: oct.native_config.Choice) !?oct.Credentials`. Keep returned bytes alive through the attempt. For OAuth, the host store owns grant binding and renewal. The CLI explicitly passes `oct.native_config.FileCredentials`. Supplying your own store requires no access to the CLI files. See the [working host](probes/credentials.zig).

Only a missing value permits another lookup. A read error, empty key, wrong endpoint or rejected request ends the attempt without switching credentials. Only exact preset endpoints can inherit an environment key. OAuth never falls back to a preset key. With `auth: "none"` the resolver skips all sources and returns null.

The [protocol tests](src/model/tests.zig) cover fragmented SSE, final snapshots, tool pairing, image validation and incomplete streams. Model usage separates ordinary input from cache reads and writes. Reported and estimated dollar totals remain separate. The adapter uses the previous compatible model measurement plus estimated new text and image tiles. It estimates the complete projection when the baseline changes or measurements are missing. `ContextBudget` calculates reserve thresholds and protocol output limits.

For live replies, `NativeDriver` forwards normalized fragments to the foreground Thread over a bounded queue. A registered provider can call `observer.emit` with `ModelFragment` values when a fragment handler is installed, or use `observer.text` for a single plain text item. Use one delivery mode per attempt and return the final response from `generate`. The driver checks the streamed prefix against that response. A `message_update` is provisional. The CLI exposes visible text and refusal updates as JSONL progress with `-p --json`. Only the final result signals success.

The [native driver](src/native/driver.zig) uses 16 slots for model fragments. The producer waits for space. Storage confirmations and reconciliation go directly through the foreground driver. They never need a free fragment slot.

To accept input during a stream, supply `Controls.wait` and optionally `Controls.poll`. The CLI uses both. The driver calls `wait` when no fragment is ready. It calls `poll` after each full buffer and after the final partial buffer, before accepting the terminal snapshot. Return one queued command or null immediately from `poll`. Keep its payload alive until the next control callback. Both callbacks should draw from the same host queue.

If the additional prompt passed to `NativeDriver.drive` is rejected during an active turn, the observer receives one `input_rejected` event. The driver continues the original task and returns `InputRejected` once it finishes successfully. A failure of the original task takes precedence.

An observer can enqueue a command for those callbacks. Calling `drive`, `configure` or `replaceEnv` on the same driver from its observer returns `error.Busy`. Do not call `Thread.step` or release the Thread inside a callback. The driver joins its own workers before returning. A provider must stop using its observer before returning from `generate`.

### Opt-in live check

`zig build live-bin` compiles the [DeepSeek probe](probes/live.zig) without sending requests. The following commands incur provider charges. They require the configured OpenRouter endpoint, an endpoint-bound API key in the user credential file and the model selected by the probe. Each run uses only a synthetic memory filesystem, exposes no Shell and limits requests to ten.

```sh
zig build live-deepseek
OCTOII_LIVE_CASE=completions zig build live-deepseek
OCTOII_LIVE_CASE=snapshot zig build live-deepseek
OCTOII_LIVE_CASE=compact zig build live-deepseek
OCTOII_LIVE_CASE=code zig build live-deepseek
OCTOII_LIVE_CASE=native zig build live-deepseek
```

The native case checks live driver updates and a tool round trip. The first and third cases check read, edit, readback and recall. The second checks glob, grep, write and recall. The compact case submits a new task and guidance before delivering the summary. The second turn must recover the code from the summary without reading files again. The code case uses a synthetic external tool, saves its response, then reads and deletes it in a second script. CI only compiles the probe.

## Execution environment

Provide an optional [ExecutionEnv](src/env.zig) in ThreadOptions. Set cwd to an absolute target directory. Pass a FileSystem from MemoryFS.interface or NativeFS.interface. Reuse the same backing instance and stable file namespace ID across threads. The Thread copies descriptor strings. The host keeps the implementations, mutex and callbacks alive until all operations finish.

- A read-only view exposes read, grep and glob. A writable view also exposes write and edit. Paths follow the target style, including absolute paths and parent directories. A supplied home enables tilde expansion. Native operations run with the host's permissions.
- Add a Shell only when command execution is intended. NativeShell supports Linux and macOS and takes an explicit base environment, log directory and stable execution target binding. It supports direct argv, environment overrides, optional millisecond timeouts, bounded output tails and merged logs. Provide a nonblocking sink when observing raw progress.
- The model effect carries the available tool definitions. Execute each built-in tool effect once outside step using `octoii.executeTool(env, io, arena, invocation, timestamp)`. Submit the returned tool_result with its original ticket. Preserve image_bytes under the returned digest before releasing the arena. Optional tool_progress text is provisional.
- Enable either hook independently using ThreadOptions.hooks. Answer a pre-call hook with hook_resolved and a post-call hook with transformed. Only the former can change arguments. The latter can change the delivered output while preserving status and usage. The hook carries an explicit `phase` and the parent execute CallId for a nested call. Set `NativeDriver.hooks` to a context and the corresponding `before` and `after` callbacks. The driver copies pending requests before invoking handlers. Use the callback allocator for replacement arguments and output. A missing handler returns `MissingHookHandler` with the request still pending. An ordinary handler error fails that phase and withholds untransformed output. The CLI enables neither hook by default.
- On recovery, an unconfirmed write, edit or shell call produces an interrupted result. A read, grep or glob can run again with a new attempt on the same target. An already recorded result waiting for transformation returns to the post-call hook. The [consumer tests](probes/kernel.zig) cover these boundaries, including a real Shell command and a reopened DiskStore.

File and directory readers check for cancellation before opening and between transfers, including the final short read or end of iteration. A blocking backend must still cooperate with cancellation through `std.Io`. Release the underlying reader exactly once after the last in-flight call. Keep shared filesystem state alive until all its users have finished. See the [mixed reader tests](probes/readers.zig).

Pass `disabled_tools` in a Thread configuration patch to hide tools by exact name, including external names such as `demo.find`. This replaces the Thread list. Clear it with `.clear = &.{.disabledTools}`. Host restrictions still apply. Inspect `thread.available()` for current capabilities. While driving, a native controls implementation can return `.configure` from its wait callback. Never step the Thread from a tool handler or provider worker.

A committed disable revokes a pending before hook or pre-write discovery. Late replies cannot execute that call, even after a later re-enable. Already running operations still owe their results. Pending after hooks still transform completed work. A retried model request keeps its original declarations, but dispatch checks the current tool set.

Call `try driver.replaceEnv(&thread, next)` while idle to change directories, switch filesystems or remove the environment with `null`. The driver checks the candidate cwd and discovers its instructions (and skills when `driver.skills` is enabled) before installing the new capabilities. A failure leaves the original environment intact. The next conversation request records the changed sections and tool names. No turn or configuration revision is created by the switch.

Low-level Zig hosts call `thread.replaceEnv(next)`, execute the returned discovery against **next**, then send the matching `discovered` input. Use `thread.cancelEnvChange(request.ticket)` when abandoning discovery. Keep the resource owners alive until replacement succeeds. Replacing with `null` finishes synchronously.

Native Shell drains stdout and stderr independently of the optional progress consumer. A bounded 8 KiB queue can drop progress when full. The callback borrows bytes on a worker and must use cancellable waits. The driver joins that worker before returning. Keep progress handlers short and copy any bytes needed later. The terminal shows a short printable preview. Saved logs preserve the original bytes. The model preview reserves one line for the exit status and reports the visible line range for truncated text. An explicit interpreter must be an executable file at an absolute path.

The executor seals the full log. Before sharing its path, the tool checks the target filesystem for a regular file with the expected size, a readable tail and EOF. It compares up to 4096 trailing bytes for text without downloading the entire file. If saving or verification fails, the result keeps the preview and process status, adds an `output_unavailable` warning and omits the path. Native capture discards incomplete logs when the original file is still identifiable.

The Thread accepts up to 32 tool calls in one complete snapshot. A [read-only batch](src/thread/reads.zig) admits eight at a time and fills freed slots from the remaining declarations. Consume every effect in each output slice and copy borrowed work before stepping again. The native driver requires a filesystem and allocator that support concurrent reads. An embedded host can also service the effects serially.

A hook-free parallel read batch can start before its assistant message is published. A steering, configuration or compaction commit also saves the declaration and current slots. After restart, the Thread reuses saved results and retries outstanding reads with fresh attempts. Without an intervening commit the host may repeat the original model attempt. The completed batch publishes the paired results before queued guidance. A turn with one such batch and a final answer normally takes three commits.

The HTTP adapter assembles argument deltas before passing a completed snapshot to the Thread. When the Thread emits `discover`, call `octoii.discover(env, io, arena, request, timestamp)` and submit its result as `discovered`. Initial discovery loads user and project AGENTS.md files and ancestors of the working directory. Bounded `SKILL.md` metadata discovery is an optional extension (`octoii.extensions.skills.discover`, disabled by default; enable in the CLI with `"skills": true` in `~/.octoii/config.json` or `--skills`). Workspace heuristics are likewise an optional, model-curated delta extension (`octoii.extensions.heuristics`, disabled by default; enable in the CLI with `"heuristics": true` in `~/.octoii/config.json` or `--heuristics`, inspect or clear with `/heuristics`). When skills are enabled, skill bodies are read with the ordinary read tool, the scanner recognizes single-line name and description fields, and returned diagnostics list skipped or shadowed skills. Initial discovery also refreshes the scopes of up to 128 distinct retained file paths on the same filesystem, using the final paths recorded in built-in tool results.

Successful reads can add scoped instructions to the next request. Write and edit check the final path after any hook. New instructions yield a failed tool result before dispatch so the model can review them and issue a new call. Discovery uses the target filesystem and grants no additional capabilities.

## Code Mode

Set `ThreadOptions.code_mode = true` to expose `execute` alongside the available built-ins. Supplying `ThreadOptions.external_tools` also enables it. Initialize the Thread with the complete ready directory. The kernel copies the definitions. External names must have a namespace and a local name separated by a dot. The first dot separates the two, so `my-api.issue.get` is callable as `tools["my-api"]["issue.get"]`. The model sees namespace names and optional single-line descriptions. Set `namespace_description` on a definition or `description` on an MCP server. Labels in one namespace must agree and fit in 512 UTF-8 bytes. The model can use synchronous `search()` inside the script. It cannot invoke an external tool directly or nest another execute.

```zig
const lookup: octoii.ToolDefinition = .{
    .name = "fixture.lookup",
    .namespace_description = "Look up fixture data.",
    .description = "Return a code as text.",
    .input_schema = .{ .object = .empty },
    .execution_mode = .parallel,
    .replay = .safe,
};
var thread = try octoii.Thread.init(gpa, .{
    .id = id,
    .model = model,
    .external_tools = &.{lookup},
});
defer thread.deinit();
```

The `code` argument is an async JavaScript function body. For example, a script can use a registered lookup and save a copy.

```js
const code = await tools.fixture.lookup({})
store("last", code)
return code
```

- Run every returned tool effect once. Route built-ins to `executeTool` and external names to your registered implementations. The kernel runs the parent execute. A batch can contain up to eight child invocations. Keep tickets for asynchronous work and copy borrowed inputs before the next step. The [host tests](probes/kernel.zig) exercise reverse delivery, serial barriers, cancellation and nested hooks.
- Return text content for an external tool without an output schema. With an output schema, provide `structured_output` as a JSON value, including explicit JSON null when applicable. The host validates external argument and result semantics. File tools still check scoped instructions at their ordinary boundaries.
- Use `text(value)`, `image(handle)` and an explicit return for visible output. Console lines follow in one log block. In addition to tool image handles, `image()` accepts a Base64 image data URL or an object with `type: "image"`, `mimeType` and Base64 `data`. Inline images use the same inspection, orientation and resizing logic as read. Remote URLs are unsupported. Use `load(key)` and `keys()` for stored JSON. Use `store(key, undefined)` to delete a key. Failed or cancelled scripts discard local writes.
- Durable stores must append `Commit.execution_log` at its stated offset and persist any `Commit.code_store` bytes before publishing the associated state. Return just the referenced log prefix and Store bytes in `Snapshot`. The [native store](src/native/store.zig) implements both. A confirmed child delivery is replayed in completion order. A safe pending operation can receive a new attempt. An unsafe operation with an unknown outcome rejects its Promise with `interrupted`.
- One QuickJS-ng runtime stays alive across tool calls within each execute. A restart or a discarded VM reconstructs the script from its frozen directory and confirmed delivery prefix. The execution log and state now include a directory snapshot and its digest. Earlier in-flight scripts cannot be resumed.

### Refreshing tools

With Code Mode enabled, call `try thread.replaceExternalTools(ready)` between driver steps with the entire ready list. A validation failure leaves the current list intact. During a pending commit, restore or unfinished script transition the call returns `Busy`. Passing an empty slice withdraws all external tools. The built-in capabilities and the execute entry remain unchanged.

Each script searches the directory frozen at startup, even after a restart. An already dispatched call retains its original result contract. The kernel checks for removal and schema or policy changes before new dispatch, after a pending pre-call hook and before reissuing interrupted work. A withdrawn tool rejects a new call with `unavailable`. An incompatible in-flight operation is reported as `interrupted` on recovery. A changed namespace list produces a system delta on the next new conversation request. Changes within the same namespaces affect the next execute without rewriting the prompt.

### Script attachments

The kernel keeps the beginning and end of text over 50 KiB or 2,000 lines. A full copy and any inline images appear in `Commit.attachments` for durable hosts and in `committed.attachments` for consumers. Save the bytes before releasing the borrowed output. Custom stores must verify each BLAKE3 digest and publish the bytes before state. The aggregate attachment limit is 16 MiB per script result. The runtime also limits text and console output to 1,048,576 JavaScript string units.

DiskStore writes content-addressed files under `images/` and `outputs/`. Use `disk.readAttachment(arena, kind, hex_digest)` to verify and retrieve one. If the execution environment can read the native store directory, set `ThreadOptions.output_directory` to `try disk.outputDirectory(arena)`. This enables a verified absolute `fullOutputPath`. Without this option the preview carries no path. The host still supplies the provider's image resolver and owns attachments received from external tools.

If the optional execute transcript cannot be saved **before publication**, a store may return `error.OutputUnavailable`. The driver asks the kernel for a replacement commit without the text attachment. It retains the bounded preview, any image attachments, the script Store and the original tool status. The host must still publish that replacement. A missing required image, corrupt data or an uncertain publication cannot use this fallback.

DiskStore writes a best-effort `retire.json` record before replacing script storage. The published state digest selects which files can be retired. After a successful commit these are the superseded script Store blob and completed execution log. If a restart finds the old state, only newly created candidate Store blobs and execution logs qualify. Cleanup checks live references, file identity, size, digest and reader locks. Missing or invalid records never block recovery. Untracked files, including attachments without proof of ownership, can remain after a crash.

The native CLI keeps long outputs indefinitely by default. Set `shellLogRetentionDays` in your user config to 1–36500 to give new Shell and execute output files an expiry date. Nested `tools.shell` deliveries retain their original deadlines across replay and appear in `details.shellOutputs` on the parent execute result. Changing the setting leaves existing deadlines intact. Shell discards its temporary capture when the entire result fits in the preview.

Run `/gc` on an idle Thread to remove expired files from summarized history. It scans published segments on demand, keeping active references, shared files with any unexpired reference, names mentioned in the current window or script Store, and files locked by readers. It verifies file identity, size and BLAKE3 before deletion. It preserves images and untracked files in published Threads. A scan exceeding 100,000 distinct managed outputs stops before deletion. A collected file leaves an empty `.expired-<filename>` marker in the output directory. Native `read` reports `OutputExpired` for a missing output with that marker. Missing files without a marker still report `FileNotFound`.

The same command checks for interrupted creations in the current workspace. A fresh Thread lives under `.pending-<id>` until its first durable publication. Closing an unpublished session normally removes that directory. After a process crash, `/gc` checks the creation marker, workspace, locks and directory layout before removal. Unknown entries, links, active writers and locked files prevent cleanup. No background scan runs at startup.

## Durable Thread

Set `ThreadOptions.durable = true` to drive the [Store protocol](src/storage.zig). The [embedded example](probes/kernel.zig) supplies a test backend. For a native host, use `DiskStore.create(io, threads_dir, id)` for a new Thread or fork and `DiskStore.open(io, threads_dir, id)` to resume. Wrap it with `Store.init(&disk)`, and keep the disk object alive at a stable address until all storage calls finish. Close it with `disk.deinit()`. It holds an exclusive writer lock inside the thread's directory.

- Start a fresh Thread with a prompt. For an existing ID, start with `thread.restore(now_ms)` and dispatch its load effect. Return `store.load(arena, request)` as `Input.loaded`. The arena can be released after the input is consumed.
- On a commit effect, queue ordinary inputs. Return the receipt from `store.commit(arena, candidate)` as `Input.committed`. The Thread publishes dependent events and actions only after confirming the ticket, expected position and new position. A cancellation can produce a second commit.
- When publication is uncertain, return `commit_failed` with the matching ticket and `kind = .unknown`. Dispatch the resulting verification load. The native store checks the exact state and appended history bytes. Stop on a conflict or lost writer lock. Only report `.unpublished` when the old state is certain and the writer has stopped. Use `retry = false` to reject a definitively unpublished prompt.
- Recovery of an interrupted model request commits a new attempt before dispatch. The logical call ID stays fixed for up to five retries. A published cancellation only needs terminal cleanup. Restoring an idle Thread emits no old events. Retrying an accepted prompt with the same request ID returns the original receipt.

The [native store](src/native/store.zig) appends whole commits to numbered JSONL segments with an 8 MiB target and atomically publishes `state.json`. Recovery follows the last confirmed compaction marker to its retained suffix. The 64 MiB and 100,000 row bounds apply to the loaded window. A request ID absent from the window may trigger a `load.lookup` for its original JSONL row. Custom stores must answer that query with the row or an explicit miss. Image and output attachments remain host-owned.

## Context and forks

By default summaries follow the current conversation model. Set `compaction.model` to a configured `provider/model` in either settings file to use a dedicated model, including one with tools disabled. A separate provider receives the selected transcript and uses its own credentials. Choose one you trust with that history. Replace the example IDs and capacities with those of your deployment.

```json
{
  "model": "openrouter/example/chat",
  "providers": {
    "openrouter": {
      "models": {
        "example/chat": { "contextWindow": 128000 },
        "example/summary": { "contextWindow": 32000, "maxOutputTokens": 4096, "tools": false }
      }
    }
  },
  "compaction": { "model": "openrouter/example/summary" }
}
```

Use `/reload` after editing the file and `/context` to see the explicit summary target. Setting `compaction.model` to `null` restores inheritance. The conversation window determines when to compact. Each summary uses its own context window, protocol and output cap. The CLI leaves reasoning at the dedicated model's default. Summary requests omit tool declarations, reasoning blocks and provider metadata. Unsupported images become text markers only in the summary input. If a provider rejects the estimated size, Octoii retries a smaller group of complete steps. A single oversized step leaves the previous window intact.

SDK hosts can set `ThreadOptions.compaction_model` to a resolved `ModelBinding` with a context window and optional output limit. Its `images` setting accepts `.none`, `.user` or `.all`. For a restored in-turn summary, initialize with the original target and use `restoreWithModels` to supply the next conversation and compaction bindings. The original request source and capabilities must match. Summary attempts record usage against the actual summary model. Pending summary snapshots from earlier builds lack the new window and image fields and cannot be resumed.

Pass the model's context window to `ThreadOptions.context_window` to enable automatic planning before conversation requests. The portable Thread has no provider registry to consult. Without that value, manual compaction and provider overflow handling are still available. The default `reserve_tokens` is 16,384, capped at a quarter of the window. The default `keep_recent_tokens` is 20,000. The [scheduler](src/thread/schedule.zig) aligns the cut to complete steps, counts queued guidance and checks the hard input limit again after compaction.

Submit `.compact = .{ .timestamp = now_ms, .keep_recent_tokens = 20000 }` to request a summary. Idle requests start immediately. During a turn, repeated requests coalesce at the next complete step boundary. Return model events for each summary request as usual. Each chunk receives complete steps and the previous candidate. Only the final Markdown summary moves the window. Empty, refused, incomplete and tool-bearing replies cannot replace it. A single step that cannot fit is never split.

Keep accepting prompts between commits. The first prompt during a standalone summary starts a turn. Further guidance stays in execution state until the next conversation request. To stop only the standalone summary, send `cancel_compaction` with the original ID from `compaction_start` and a timestamp. Cancelling the turn stops both. On restart an unpublished standalone summary is abandoned, while accepted work resumes. An in-turn summary retries the interrupted chunk with a new attempt. A provider input overflow permits one forced compaction and resend per turn.

Call `child.forkFrom(&parent, now_ms)` with a fresh child and an idle parent. Initialize the child with the desired execution environment and model. Drive all returned commit effects for a durable child. The copied conversation retains entry and call IDs. Only the latest summary and visible messages are copied. Receipts, system declarations, terminal rows and cumulative usage stay with the parent. The child inherits the explicit model preference and a private script Store. For native storage call `child_disk.copyImports(&parent_disk, candidate)` before committing. Custom hosts must transfer the dependencies in `candidate.imports`. The native CLI copies images and live output files including nested Shell captures, rewrites only generated preview markers and paths, and verifies the copies before publication and on receipt recovery. Expired output retains its preview and expiry information. Paths in arbitrary text or script values remain literal.

Custom sources implement `pub fn streamAttachment(self: *Source, item: octoii.AttachmentImport, stream: *octoii.AttachmentStream) !void`. Call `try stream.writeAll(chunk)` for each chunk, propagating errors. Pass this source directly to `child_disk.copyImports(&source, candidate)`. For custom destinations, call `try item.copyTo(&source, writer)` with a provisional `*std.Io.Writer` for each import. A DiskStore can serve as the source. Publish only on success and discard partial bytes on failure. The transfer checks the declared size when available, the BLAKE3 digest and the limit of 16 MiB per image or execute output and 64 MiB per Shell log. The host owns transport and destination durability. See the [chunked source and disk round trip](probes/kernel.zig).

For a fork over 8 MiB, the kernel issues one or more staging commits followed by a single publication. Each `stage = true` commit carries a whole JSONL segment, an empty state and a distinct ticket. Persist and acknowledge the segment without exposing the child. Copy imports from the first effect before starting the sequence. Verify each size and BLAKE3 digest in the final `fork_prefix` before publishing State, including when reconciling a lost receipt. Only the final acknowledgement produces a `committed` event. The existing 64 MiB and 100,000 row limits apply to the complete window. A process crash before publication leaves no resumable child. Restart the fork with a fresh child ID.

The current storage codec requires the new execution fields for active threads. There is no migration for snapshots of earlier in-flight requests. Idle snapshots keep their existing format.

The [window probe](probes/window.zig) seeds 320 synthetic turns in a fresh temporary directory. Measure startup in a separate process on macOS.

```sh
zig build window-bin -Doptimize=ReleaseSafe
export OCTOII_WINDOW_DIR="$(mktemp -d)"
OCTOII_WINDOW_MODE=seed zig-out/bin/octoii-window
/usr/bin/time -l zig-out/bin/octoii-window
```

## Message ownership

```zig
const std = @import("std");
const octoii = @import("octoii");

pub fn example(gpa: std.mem.Allocator) !void {
    const msg: octoii.Message = .{ .user = .{
        .content = &.{.{ .text = .{ .text = "Read README.md" } }},
    } };
    const bytes = try msg.encode(gpa);
    defer gpa.free(bytes);

    const parsed = try octoii.Message.decode(gpa, bytes);
    defer parsed.deinit();
    std.debug.assert(parsed.value == .user);
}
```

Constructed messages borrow their input slices. Decoding owns all nested strings, arrays and JSON values until `deinit()`. The provisional message codec accepts up to 1 MiB, 32 nesting levels and 16,384 structural tokens per message. These limits apply to this codec only. The final storage and embedding formats are still under review.

[Engineering guide](AGENTS.md) · [MIT license](LICENSE)
