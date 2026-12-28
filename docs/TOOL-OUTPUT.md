# Tool descriptions and saved output

> Historical reference for the [archived runtime](https://github.com/octoii-works/octoii/tree/archive/agent-runtime-v1). See the [roadmap](ROADMAP.md) for current coverage.

> The examples here describe the implementation at `0d31a773`. See [RFC-0003](rfcs/0003-tools.md) for the revised tool contract.

The model has to make three decisions at different times. [Tool definitions](https://github.com/octoii-works/octoii/blob/fe2673ec6f4c0f774f3d3f56a635d62ff6b5a304/src/tool_spec.zig) explain which operation fits the task. The input schema describes each argument at the point of use. A result describes the data actually returned and how to get the next piece. Keeping data-dependent instructions in the result avoids billing every request for every exceptional case.

## Design references

- [OpenCode Shell](https://github.com/anomalyco/opencode/blob/7f513b15b70eed486ccdfb5c9838a49187656b39/packages/core/src/shell.ts) streams output to disk, counts lines while writing and builds a bounded tail. Its [tool description](https://github.com/anomalyco/opencode/blob/7f513b15b70eed486ccdfb5c9838a49187656b39/packages/core/src/tool/plugin/shell.ts) changes with the execution surface. Octoii follows this approach for Shell. OpenCode's [general tool output](https://github.com/anomalyco/opencode/blob/7f513b15b70eed486ccdfb5c9838a49187656b39/packages/core/src/tool-output.ts) can instead preserve a prefix.
- [Pi's output accumulator](https://github.com/earendil-works/pi/blob/d78a75ecb26d730ad95c407f2e44ce205d5880ce/packages/coding-agent/src/core/tools/output-accumulator.ts) tracks a bounded tail and can spill to a temporary file. Its [Bash tool](https://github.com/earendil-works/pi/blob/d78a75ecb26d730ad95c407f2e44ce205d5880ce/packages/coding-agent/src/core/tools/bash.ts) exposes structured output to programs.
- [Codex output truncation](https://github.com/openai/codex/blob/main/codex-rs/utils/output-truncation/src/lib.rs) supports budgets in bytes and tokens and can retain both ends. For build and test logs, the last diagnostic and exit status usually determine the next action.

## Octoii conventions

| Operation | Description and parameter cues | Follow-up |
| --- | --- | --- |
| read | One-based lines. Omit ranges for images. | Continue at `next_offset`. Reuse the 32-hex `FileVersion` for edits. |
| write | Complete replacement with explicit `condition` (`missing`, `any`, `version`). | Re-read after a conflict. |
| edit | Exactly one verbatim occurrence, including indentation. | Expand surrounding context on ambiguity. |
| glob | Match names and path segments. | Pass `nextOffset` as the next zero-based offset. |
| grep | Match text lines. Distinguish literal text, regex and filename filter. | Search one log by path, then read surrounding lines. |
| shell | Run a command only when the native host enables it. | Use the actual exit code and tail. Follow `output_path` without rerunning the command. |
| execute | Await tool calls and return selected output. | Inspect `tools.search(query)` and `tools.describe(name)`. Handle failed shell calls via `error.exitCode` and `error.outputPath`. |

A 2,502-line fixture prints a random build identifier on line one and exits with code 3. The tail alone cannot answer the question. The [live test](../probes/deepseek.py) checks that the command ran exactly once, the identifier was absent from the model preview, the next file operation used the actual saved path and the final answer contained the identifier. The [local test](../probes/shell.py) separately checks permissions, visibility before process exit, cancellation and preservation of partial diagnostics.

## Storage boundary

The CLI writes one private file for each command under the Thread directory. A single combined stream records bytes in observed read order. Standard output and standard error use different pipes, so their wall-clock ordering is not guaranteed. The model receives the last 2,000 lines within 50 KiB. A line cut by the byte budget is dropped when complete trailing lines fit. A single oversized line keeps its valid UTF-8 suffix. Binary data stays in the file.

The host caps a log at 64 MiB and keeps draining the process after a write failure. The result reports the failed capture without attaching a misleading full-log path. The journal holds the preview and optional host path. A path remains host-local. Moving a Thread between machines does not transfer the file. Logs have no implicit lifetime. A user can set `shellLogRetentionDays` for future commands. The journal records the owner, digest and deadline. A fork copies only its selected window’s live files before publication. See [storage and recovery](rfcs/0004-storage.md).
