# Octoii

Octoii is a portable coding agent under development. The design puts one Zig core behind a native CLI, an embedded library and a WebAssembly host. Each host supplies its own workspace and model access.

**Current status** — The Zig project builds a CLI and a static library. The CLI supports help and version output. The library defines the seven reserved tool names. Model calls, tool execution, persistent Threads and the public C ABI are still planned.

## Build

Use Zig 0.17.1. The current build has no third-party dependencies.

```sh
zig build test
zig build -Doptimize=ReleaseSafe
./zig-out/bin/octoii --help
./zig-out/bin/octoii --version
```

## Design

Start with the [approved RFCs](docs/rfcs/0000-architecture.md) and [implementation roadmap](docs/ROADMAP.md), both in Chinese. See the [engineering guide](AGENTS.md) for development and verification rules.

## Earlier terminal runtime

The previous source, build files, headers and documentation are preserved at commit [c6abb679](https://github.com/octoii-works/octoii/tree/c6abb679b883fe4c2a95729366a114a60f2f5cc5), tagged `archive/terminal-runtime-v1`. To inspect its build requirements without switching branches, run:

```sh
git show c6abb679:README.md
```

[MIT license](LICENSE)
