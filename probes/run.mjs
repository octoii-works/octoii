// Node hosts the WASI command only. All fixtures run inside QuickJS-ng.
import { spawnSync } from "node:child_process";
import { readFileSync, statSync } from "node:fs";

const [artifact, mode] = process.argv.slice(2);
const wasm = artifact.endsWith(".wasm");
if (mode === "--wasi") {
  const { WASI } = await import("node:wasi");
  const wasi = new WASI({ version: "preview1", args: ["quickjs-probe"], returnOnExit: true });
  const { instance } = await WebAssembly.instantiate(readFileSync(artifact), wasi.getImportObject());
  process.exitCode = wasi.start(instance);
} else {
  // A broken interrupt handler must fail the probe rather than hang the build.
  const child = spawnSync(wasm ? process.execPath : artifact,
    wasm ? [process.argv[1], artifact, "--wasi"] : [],
    { timeout: 15000, encoding: "utf8", killSignal: "SIGKILL" });
  if (child.error) throw child.error;
  const target = wasm ? "wasi" : "native";
  if (child.status !== 0 || !child.stdout.startsWith(target + ":") ||
      !child.stdout.includes("live_bytes=0 result=212 limits=ok")) {
    throw new Error(`${target} probe failed (${child.signal ?? child.status})\n${child.stderr}\n${child.stdout}`);
  }
  console.log(`${child.stdout.trim()} artifact_bytes=${statSync(artifact).size}`);
}
