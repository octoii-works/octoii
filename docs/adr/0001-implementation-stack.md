# ADR-0001：核心实现技术栈选型与组装架构（Zig 0.17.1）

- **状态**：Accepted（工程实现决策，非协议契约；已随纯 Zig 0.17.1 重写全面生效）
- **关联规范**：[RFC-0000](../rfcs/0000-open-terminal-protocols.md) · [RFC-0001](../rfcs/0001-terminal-semantics-and-message-protocol.md) · [RFC-0002](../rfcs/0002-microkernel.md) · [RFC-0003](../rfcs/0003-userland-cli-and-agents.md) · [RFC-0004](../rfcs/0004-services-and-extensibility.md) · [RFC-0005](../rfcs/0005-clients-and-native-shells.md)
- **为什么放在 `docs/adr/`**：`docs/rfcs/` 严格保存零语言/零第三方库绑定的长期架构与协议规范；所有具体语言工具链、Zig/C 依赖与可替换后端选型统一沉淀在 `docs/adr/`。

---

## 1. 全栈选型映射表（抽象契约 ↔ Zig 0.17.1 实现）

| 层级与职责 | RFC 抽象边界 | 首选实现（Zig 0.17.1 + 成熟工业库） | 可替换备选 | 隔离红线 |
|---|---|---|---|---|
| **核心语言、密码学与运行时**（Ed25519、BLAKE3、SHA-256、HMAC-SHA256、显式 `std.Io`、`SafeAllocator`） | 全栈微内核与 SDK | **Zig 0.17.1 标准库**（`std.crypto`、`std.Io`、`std.testing.Smith` Fuzz） | — | 零隐式全局分配器；纯核心模块零环境时钟/OS I/O |
| **前置 OSC 拦截、验签与剥离**（`OSC 133/7577/7900/7901/7/8/52`、Bucket A 本地代答） | [RFC-0000](../rfcs/0000-open-terminal-protocols.md) / [RFC-0001](../rfcs/0001-terminal-semantics-and-message-protocol.md) | **纯 Zig 零依赖状态机（`src/osc/`）** + `std.crypto` 常量时间 HMAC-SHA256 | — | 100% 原样 UTF-8 透传、16 KiB 防 OOM 上限与 `Smith` Fuzz |
| **服务端无头 VT 状态机**（网格、检查点 ANSI、`Mode 2004/2027`、`Alt-Screen`、scrollback 快照） | [RFC-0002](../rfcs/0002-microkernel.md) `Proc(Pty)` | **原生 Zig `libghostty-vt 1.0.2`**（经 `build.zig.zon` 直接 `@import("ghostty-vt")`，零 C 胶水、无头零 GPU） | 其他 VT 引擎 | 封装在 `src/daemon/pty.zig` 内，与端侧 100% 同源字宽 |
| **端侧 GPU 终端渲染**（Metal 120Hz、CJK/Emoji `Mode 2027`、`Mode 1006`、`OSC 8/22/66/5522/7501`） | [RFC-0005](../rfcs/0005-clients-and-native-shells.md) `TerminalEngine / Pane / View` | **官方 `libghostty-vt` Apple XCFramework + 薄 Swift Metal 渲染器**（隐藏在 `OctoiiKit` 内部） | Vulkan / D3D 后端 | **零 fork 上游源码**；公共协议与 SwiftUI 视图零第三方库泄露 |
| **PTY、OS 沙箱与出口代理**（`Seatbelt`、`Landlock`、SSRF 防护、TLS、流式凭据脱敏） | [RFC-0002](../rfcs/0002-microkernel.md) §4.2 | **纯 Zig `src/sandbox/` + `src/vault_proxy/` + `src/daemon/`**（POSIX/macOS/Linux 系统调用与 `std.http.Client` TLS） | Windows AppContainer / ConPTY | 沙箱与密钥注入严格收口在内核边界；密钥缓冲区强制 `secureZero` |
| **跨网多路径 E2EE 传输**（`octoii/v1`、`X25519MLKEM768`、ICE/Relay） | [RFC-0002](../rfcs/0002-microkernel.md) §1.1 | 第一方 **`octoii-tunnel-ffi`**（薄 C ABI `include/octoii_tunnel.h`，经 `b.addTranslateC` 接入 `src/tunnel/`） | — | 不抢占 OS VPN/TUN 槽位，纯用户态多路径 E2EE QUIC |
| **确定性工具聚合沙箱（`CodeMode`）** | [RFC-0004](../rfcs/0004-services-and-extensibility.md) §1.2 | **官方 C `QuickJS-ng v0.18.0`**（核心 4 个 C 文件经 `zig cc` + `b.addTranslateC` 编译，无 `quickjs-libc`） | Wasm 确定性沙箱 | 仅用于工具聚合；冻结 `Date`/`Math.random` + 不可 `try/catch` 捕获的内存/步数中断 |
| **线协议、签名与检索**（`octoii/v1`、确定性 `SignedGrant`、规范 CBOR、线性 Grep） | [RFC-0002](../rfcs/0002-microkernel.md) §1.1 / §2.1 | **纯 Zig 确定性 RFC 8949 §4.2 CBOR + `comptime` 反射（`src/cbor/` + `src/protocol/`）** + **线性时间 Thompson NFA Grep（`src/daemon/grep.zig`）** | — | 零回溯 ReDoS 风险，全量 `Smith` Fuzz 覆盖 |
| **持久化、加密与分布式同步卷** | [RFC-0002](../rfcs/0002-microkernel.md) §1.2 / §4.1 | **`src/storage/`（`O1` 封包 + `0600` 原子存储 + `VolumeStore`）+ `libsiphon` C ABI（`include/siphon.h` via `b.addTranslateC`）** | `MemVolumeStore`（单测） | 仅由内核持有写租约；所有 C 句柄由 Zig RAII `deinit()` 严格托管 |
| **流帧合批与压缩**（DEC 2026 / 8ms 窗口、≥512B 压缩、2 MiB 防压缩炸弹上限） | [RFC-0002](../rfcs/0002-microkernel.md) | **纯 Zig `FrameBatcher` + 官方 C `lz4 v1.10.0`**（`zig cc` + `b.addTranslateC`） | — | 严格先验解压上限再分配，全量 `Smith` Fuzz |
| **跨语言 FFI 契约**（`Client / Node / Session / Terminal / EventStream`） | [RFC-0005](../rfcs/0005-clients-and-native-shells.md) §2 | **冻结纯 C ABI（`include/octoii.h` + `liboctoii.a`，51 导出符号，`comptime` ABI 布局校验）** | Swift / Kotlin / C# 薄包装 | 热路径 PTY 字节流直通二进制 C 回调，零 JSON 序列化，引用计数支持任意顺序释放 |

---

## 2. 端到端数据面与控制面组装管线

```text
Child Proc (zsh / octoii agent / 外部 CLI)
   │  PTY Slave / Pipe + 环境变量 (OCTOII_SESSION_ID / OCTOII_PROC_ID / OSC7577_TOKEN / OSC7901_TOKEN)
   ▼
octoii daemon（Zig 0.17.1 微内核：src/daemon/）
   ├─ 1. src/osc/ 前置四分桶流过滤器（纯 Zig ECMA-48）
   │     · 本地代答 Bucket A（OSC 4/10/11/12;? · DA1/DA2 · DECRQM · XTVERSION）
   │     · 过滤 Bucket C（丢弃 OSC 52;? 与 >16 KiB 畸形帧）
   │     · 常量时间 HMAC-SHA256 验签 OSC 7577 / 7900 / 7901 并从显示流与 scrollback 剥离
   ├─ 2. ghostty-vt 1.0.2 原生 Zig 无头状态机（消费剥离后的纯净显示流）
   │     · 权威检查点 ANSI、scrollback 快照、线性 NFA Grep 与 Mode 2004/2027/Alt-Screen
   ├─ 3. src/stream/（DEC 2026 / 8ms FrameBatcher + 官方 C lz4 v1.10.0）
   ├─ 4. src/storage/（O1 封包 + 0600 原子落盘 + libsiphon E2EE VolumeStore）
   ├─ 5. src/vault_proxy/（SSRF 校验 + TLS + 凭据注入 + 流式脱敏）
   └─ 6. UDS (0600 + 同 UID 校验) + octoii-tunnel-ffi E2EE QUIC（实时 grant.revoke 断连）
         │
         ▼
src/client/（多路复用 UDS/QUIC SDK）
   ├─ src/cli/ + src/services/（RFC-0003 CLI / Home JSONC / ScheduleEngine / MCP / QuickJS-ng CodeMode）
   └─ src/ffi/（liboctoii.a + include/octoii.h 51 符号冻结 C ABI）──▶ Swift / Apple OctoiiKit
```

---

## 3. 工程守则

1. **零 Fork 上游依赖**：`ghostty-vt`、`lz4`、`quickjs-ng`、`octoii-tunnel-ffi`、`libsiphon` 均通过 `build.zig.zon` 或版本化 C 头文件（`include/*.h` + `b.addTranslateC`）消费，零本地魔改。
2. **ReleaseSafe 与零泄漏门禁**：每次提交必须通过 `zig fmt --check build.zig src`、`zig build test`、`zig build -Doptimize=ReleaseSafe`、`zig build test -Doptimize=ReleaseSafe`。
3. **跨平台边界清晰**：默认使用相对兄弟目录或环境变量（`OCTOII_TUNNEL_LIB_DIR` / `OCTOII_SIPHON_LIB_DIR`）解析外部静态/动态库，构建脚本零个人机器绝对路径硬编码。
