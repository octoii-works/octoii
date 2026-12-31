# Octoii

Octoii is a deterministic, portable coding agent kernel and native CLI written in **Zig 0.17.1**.

The core runtime is a single pure state machine (`Thread`) with zero ambient I/O, clocks, randomness, or mutable global state. Hosts supply storage, HTTP, filesystem, shell, MCP, and UI outside `Thread.step`, allowing the same standalone kernel (`packages/core`) to run natively on macOS and Linux, through C ABI v3 (`liboctoii.a` + `packages/core/include/octoii.h`), and as a WebAssembly WASI reactor (`octoii-reactor.wasm`) in Node.js and browsers.

## Architecture

- **Standalone Portable Core** (`packages/core/`): Pure `Thread.step(Input) -> []const Output` transitions, 6 built-in tools (`read`, `write`, `edit`, `grep`, `glob`, `shell`), QuickJS-ng Code Mode (`execute`), three model protocols (`responses`, `completions`, `messages`), synchronous Markdown compaction, durable recovery, and C ABI v3 / WASI reactor exports (`packages/core/src/abi.zig`, `packages/core/include/octoii.h`). Zero internal workspace dependencies; independently buildable and distributable.
- **Optional Extensions** (`packages/extensions/`): Strictly opt-in modules depending only on `octoii_core` (`skills.zig` for `SKILL.md` discovery; `heuristics.zig` for model-curated workspace heuristics).
- **Native Host Runtime** (`packages/host/`): Headless `std.Io` runtime depending on `octoii_core` + `octoii_extensions` (`DiskStore`, `Driver`, `NativeFS`, `NativeShell`, HTTP/SSE provider, OAuth/API-key credential store, config parser, and config JSON Schemas).
- **Optional MCP Client** (`packages/mcp/`): Standalone MCP client (`2025-11-25` stateful & `2026-07-28` stateless) depending on `octoii_core` + `octoii_host`, with MCP JSON Schemas.
- **Bidirectional ACP v2 Layer** (`packages/acp/`): Pure portable ACP v2 wire/framing/projection module (`octoii_acp_wire`, tested on Native & WASI) plus bidirectional `Client` and `Agent` (`octoii_acp`, depending only on `octoii_core` + `octoii_extensions` + `octoii_host`). Official ACP v2 schemas live in `packages/acp/schemas/`.
- **Terminal CLI & ACP Entry** (`apps/cli/`): Interactive terminal frontend, `octoii --acp` stdio ACP v2 agent (with optional `--approval` permission gate and session-level MCP passthrough), and `octoii --connect` terminal ACP v2 client assembling `core`, `extensions`, `host`, `mcp`, and `acp`.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/SPEC.md](docs/SPEC.md), [docs/EMBEDDING.md](docs/EMBEDDING.md), and [docs/ROADMAP.md](docs/ROADMAP.md).

## Build and Verify

Requires **Zig 0.17.1** (and **Node.js 24+** for WASI tests).

```sh
zig fmt --check build.zig build.zig.zon packages apps probes/*.zig
zig build test --summary all
zig build -Doptimize=ReleaseSafe
```

Standalone `packages/core` build and tests (Native + WASI):

```sh
(
  cd packages/core
  zig build -Doptimize=ReleaseSafe
  zig build test --summary all
  zig build -Dtarget=wasm32-wasi -Doptimize=ReleaseSafe
  zig build test -Dtarget=wasm32-wasi --summary all
)
```

Cross-host embedding and WASI verification (from the repository root):

```sh
zig build embed -Doptimize=ReleaseSafe
zig build embed -Dtarget=wasm32-wasi -Doptimize=ReleaseSafe
zig build test -Dtarget=wasm32-wasi --summary all
cc -std=c11 -Wall -Wextra -Werror -Izig-out/include probes/embed.c zig-out/lib/liboctoii.a -lm -o zig-out/bin/c-host
node probes/embed.mjs zig-out/bin/octoii-native-probe zig-out/bin/c-host zig-out/bin/octoii-reactor.wasm
```

## CLI Quickstart

```sh
# Inspect presets and validate configuration offline (zero network/process I/O)
octoii --list-providers
octoii --check-config

# Interactive session (shell, project MCP, skills, heuristics are all opt-in)
octoii
octoii --shell --project-mcp --heuristics

# Run as a stdio ACP v2 agent (NDJSON over stdin/stdout)
octoii --acp
octoii --acp --approval --shell --skills --heuristics

# Connect as a terminal ACP v2 client to any ACP v2 agent subprocess
octoii --connect -- octoii --acp --approval
octoii --connect -p "Summarize build.zig" -- octoii --acp

# One-shot prompt / JSONL output / continue latest thread in cwd
octoii -p "Summarize build.zig"
octoii -p --json "List all public exports in packages/core/src/root.zig"
octoii -c
```

### User Configuration (`~/.octoii/config.json`)

```json
{
  "model": "anthropic/claude-sonnet-4-20250514",
  "heuristics": false,
  "skills": false,
  "providers": {
    "anthropic": {
      "models": {
        "claude-sonnet-4-20250514": {
          "contextWindow": 200000
        }
      }
    }
  }
}
```

### MCP Servers (`~/.octoii/mcp.json`)

```json
{
  "mcpServers": {
    "docs": {
      "command": "/usr/local/bin/docs-mcp",
      "args": ["--stdio"],
      "description": "Local documentation lookup"
    }
  }
}
```

JSON Schemas are installed to `share/octoii/` (`config.schema.json`, `project-config.schema.json`, `mcp.schema.json`, `project-mcp.schema.json`).

## License

MIT — see [LICENSE](LICENSE). Bundled third-party licenses are installed under `share/licenses/octoii/`.
