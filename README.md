# Octoii

Octoii is a portable coding agent under development. The design puts one Zig core behind a native CLI, an embedded library and a WebAssembly host. Each host supplies its own workspace and model access.

**Current status** — The Zig project builds a CLI and a static library. The CLI supports help and version output. The in-memory Thread can process fixed model responses, read a file, apply a version-checked edit and verify the result. Run the tests to exercise this path. Live providers, persistent storage, QuickJS-ng integration and the public C ABI are still planned.

## Build

Use Zig 0.17.1. The default build has no third-party dependencies.

```sh
zig build test
zig build -Doptimize=ReleaseSafe
./zig-out/bin/octoii --help
./zig-out/bin/octoii --version
```

## QuickJS-ng feasibility probe

```sh
zig build probe -Dquickjs-probe=true
```

This opt-in step uses QuickJS-ng 0.18.0 and Node.js with WASI Preview 1 (tested on Node 26.15.1). Zig fetches the pinned sources on demand. The same [probe](probes/quickjs.zig) runs as a native executable and as a wasm32-wasi command. Node runs the test harness, while QuickJS-ng executes the script in both targets.

The fixture suspends two reads, resolves B, disposes the VM, replays B in a fresh VM and then resolves A. It checks Promise ordering, loop interruption, memory limits and allocator cleanup. Only fixed test code runs. This standalone probe does not expose an execution API for untrusted scripts. See the [measurements and scope](docs/ROADMAP.md).

## Design

Start with the [approved RFCs](docs/rfcs/0000-architecture.md) and [implementation roadmap](docs/ROADMAP.md), both in Chinese. See the [engineering guide](AGENTS.md) for development and verification rules.

## Earlier terminal runtime

The previous source, build files, headers and documentation are preserved at commit [c6abb679](https://github.com/octoii-works/octoii/tree/c6abb679b883fe4c2a95729366a114a60f2f5cc5), tagged `archive/terminal-runtime-v1`. To inspect its build requirements without switching branches, run:

```sh
git show c6abb679:README.md
```

[MIT license](LICENSE)
