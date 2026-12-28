# Embedding Octoii

> Historical reference for the [archived runtime](https://github.com/octoii-works/octoii/tree/archive/agent-runtime-v1). See the [roadmap](ROADMAP.md) for current coverage.

> This guide describes the existing ABI v2 at `0d31a773`. The [host RFC](rfcs/0006-host.md) describes the target behavior. Its new wire format is pending.

The native static library (`liboctoii.a`) and the WASI Preview 1 reactor (`octoii-reactor.wasm`) share the exact same [C interface](https://github.com/octoii-works/octoii/blob/fe2673ec6f4c0f774f3d3f56a635d62ff6b5a304/include/octoii.h). **ABI v2** exposes 20 exported C functions (plus Wasm `_initialize` and `memory`), using **UTF-8 JSON** for all structured control/event/batch exchange and dedicated bounded byte buffers for binary attachments (no CBOR).

- `octoii_abi_version()` -> `OCTOII_ABI` (`2`)
- `octoii_wire_version()` -> `OCTOII_WIRE` (`1`)
- `octoii_journal_version()` -> `OCTOII_JOURNAL` (`1`)

## Build and exercise

```sh
zig build embed native-probe -Doptimize=ReleaseSafe
cc -O2 -Wall -Wextra -Iinclude probes/embed.c zig-out/lib/liboctoii.a -o zig-out/bin/octoii-c-probe
zig build embed -Dtarget=wasm32-wasi -Doptimize=ReleaseSafe
node probes/embed.mjs zig-out/bin/octoii-native-probe zig-out/bin/octoii-c-probe zig-out/bin/octoii-reactor.wasm
```

The C fixture and WASI reactor implement an in-memory JSONL batch store driving the incremental `commit` -> `committed` loop. The native reference uses a real temporary file and `Disk` journal (`journal/000001.jsonl` + `checkpoint.json`). The Node.js driver supplies identical model replies, timestamps, seed and 32-hex `FileVersion`s to all three hosts and asserts deep trace equality across Native, C, and WASI for:

- Direct and QuickJS-ng scripted `read` -> conditional `edit` -> verification (success, concurrent modification conflict, cancellation after mutation dispatch, reconciliation on restart).
- Retry timer backoff, stale response rejection and queued guidance preservation.
- Offline before-hook recovery and explicit tool policy revocation.
- Simulated authorized `shell` dispatch and post-cancel reconciliation across restarts.
- Parallel reads with out-of-order completion, steering commit boundary, `TurnId == InputId`, and single-slot retry on restart.
- `after_tool_call` hook cancellation and nested `history://<seq>` script transformations.
- 128-job QuickJS-ng slice yielding, stale timer rejection, recovery and cancellation.
- Fragment retransmission, repeated text at distinct sequence numbers and identical serial edits across a hook restart.
- Deferred model switch (`Model` with `ProviderBinding`), frozen retry, and cross-provider encrypted reasoning isolation.

## Platform requirements

Use Zig 0.17.1 and a matching target for host and library. Native clients need a C11 compiler and libc. The WASI reactor requires wasm32 linear memory and WASI Preview 1 `_initialize`, with no JSPI and no preopened directories. Only `_initialize`, `memory`, and the 20 `octoii_*` ABI symbols are exported.

## Drive one Thread

1. Call `octoii_create(OCTOII_ABI, setup_json, len, &handle)`. `setup_json` is UTF-8 JSON with `v: 1`, 32-char lowercase hex `threadId`, `model` (with `provider` and `capabilities`), optional `workspace` (`null` for pure chat), `durable` (`true` for incremental Store commits, `false` for immediate in-memory confirmation), hook scopes (`beforeToolCall`, `afterToolCall`), `tools`, and optional external tool `bindings`.
2. Call `octoii_step(handle, OCTOII_WIRE, delivery_json, len)` with a `StepInput` (`{ "v": 1, "delivery": { "now_ms": ..., "data": { "command": ... } | { "result": ... } } }`). Read the resulting `BatchOutput` JSON via `octoii_data(handle, OCTOII_BATCH)` / `octoii_size(handle, OCTOII_BATCH)`. Copy any needed bytes before the next call.
3. In durable mode (`durable: true`), when `effects` contains a `commit` effect:
   - Read any binary blobs attached to this commit via `octoii_blob_count`, `octoii_blob_digest`, `octoii_blob_data`, and `octoii_blob_size` and persist them first.
   - Persist `commit.jsonl` atomically at `expected_seq` -> `end_seq` under single-writer exclusion.
   - Deliver `{ "result": { "committed": { "ticket", "expected_seq", "end_seq", "digest" } } }` to `octoii_step` (or `commit_failed` with `outcome: "unpublished" | "unknown"` on failure; on `"unknown"`, answer the subsequent `load: { target: "head" }` effect).
   - Execute dependent operational effects (`model`, `tool`, `hook`, `timer`, `cancel`, `emit`) only after confirmation.
4. Optionally call `octoii_checkpoint(handle)` while no commit is pending to export a rebuildable `checkpoint.json` cache via `octoii_data(handle, OCTOII_CHECKPOINT)` / `octoii_size(handle, OCTOII_CHECKPOINT)`.
5. To restore on a fresh handle: load any referenced binary blobs with `octoii_put_blob(handle, bytes, len, digest_hex64_out)`, then call `octoii_restore(handle, OCTOII_WIRE, restore_json, len)` with `{ "v": 1, "checkpoint": optional_json_string, "checkpointPrefix": trusted_hex_prefix, "batches": [jsonl_line, ...] }`. Corrupt or stale checkpoints are rejected (or discarded when authoritative `batches` cover from Seq 1). Drive any resumed effects (including `tool` with `reconcile: true` on the original ticket for uncertain mutations).
6. Call `octoii_destroy(handle)` once after stopping callbacks.

A checkpoint is eligible only with an independently retained prefix at its boundary. Start with 32 zero bytes. For each confirmed batch, hash the concatenated raw prefix and raw batch digest using BLAKE3 to produce the next 32-byte prefix. Supply the 64-character lowercase hex prefix with a checkpoint or provide complete batches from Seq 1. For an unknown commit, return the actual last batch digest with the end Seq. A response at the old head requires the previous prefix. The host must never derive the expected prefix from the checkpoint being checked. See [storage](STORAGE-AUDIT.md) for the chain calculation.

Normalized `model_stream` deliveries carry a Ticket, a zero-based `sequence` per attempt and an `event`. Retransmissions are ignored. A gap interrupts that attempt before emitting its text. A final serialization allocation failure preserves the previous output buffers. Retry the identical input bytes before sending a different event.

## Identity & Wire examples

- `ThreadId`: 32-character lowercase hex (`u128`), e.g. `"00000000000000000000000000000007"`.
- `InputId`, `TurnId`, `OperationId`, `Seq`: unsigned 64-bit integers encoded as decimal strings (`"1"`, `"2"`). `TurnId` equals the `InputId` that opened the Turn.
- `Ticket`: `{ "thread": "<32-hex>", "operation": "<decimal>", "attempt": 1 }` (no `turn` field).
- `FileVersion`: 32-character lowercase hex (`16` opaque bytes). `write` specifies `"condition": "missing" | "any" | "version"`.

Setup example (pure chat without Workspace or Store):

```json
{"v":1,"threadId":"00000000000000000000000000000007","model":{"name":"local/chat","provider":{"name":"local","version":1,"protocol":"external"}},"workspace":null,"durable":false}
```

Step examples:

```jsonl
{"v":1,"delivery":{"now_ms":1,"data":{"command":{"prompt":{"id":"1","text":"Hello"}}}}}
{"v":1,"delivery":{"now_ms":2,"data":{"result":{"model_response":{"ticket":{"thread":"00000000000000000000000000000007","operation":"1","attempt":1},"value":{"text":"Hello!"}}}}}}
```

## Reactor measurements

Earlier measurements before prefix and location tracking on macOS arm64 with Zig 0.17.1 `ReleaseSafe` and Node.js 26.15.1 via `OCTOII_MEASURE=1 node probes/embed.mjs ...`:

| Scenario | Startup | JSONL restore | Linear memory | Peak JSON checkpoint |
| --- | ---: | ---: | ---: | ---: |
| Direct edit | ~4.4–5.3 ms | 0.14–1.83 ms | 5,177,344 bytes | 1,828–1,842 bytes |
| QuickJS-ng script | ~5.9–9.2 ms | 1.42–3.44 ms | 5,636,096–5,701,632 bytes | 7,515–7,529 bytes |

## Browser fixture

Build `zig build embed -Dtarget=wasm32-wasi -Doptimize=ReleaseSafe` and run `python3 probes/browser.py`. It serves [browser.html](../probes/browser.html) and `octoii-reactor.wasm` over loopback in headless Chrome/Chromium without Node.js or JSPI, driving a QuickJS-ng scripted `read` + conditional `edit`, incremental JSONL commits, memory growth, instance teardown, and fresh-instance JSONL restore.
