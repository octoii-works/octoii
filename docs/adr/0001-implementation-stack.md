# ADR-0001：核心实现技术栈选型与组装架构

- **状态**：Accepted（可随技术演进替换的工程实现决策，非协议契约）
- **关联规范**：[RFC-0000](../rfcs/0000-open-terminal-protocols.md) · [RFC-0001](../rfcs/0001-terminal-semantics-and-message-protocol.md) · [RFC-0002](../rfcs/0002-microkernel.md) · [RFC-0003](../rfcs/0003-userland-cli-and-agents.md) · [RFC-0004](../rfcs/0004-services-and-extensibility.md) · [RFC-0005](../rfcs/0005-clients-and-native-shells.md)
- **为什么放在 `docs/adr/`**：`docs/rfcs/` 严格保存零第三方库绑定的长期架构与协议规范；所有具体第三方库、Rust crate、构建工具链与可替换后端选型统一沉淀在 `docs/adr/`。

---

## 1. 全栈选型映射表（抽象契约 ↔ 实现选型）

| 层级与职责 | RFC 抽象边界 | 首选实现库 / Crate（最新基线 2026-12） | 可替换备选 | 隔离红线 |
|---|---|---|---|---|
| **前置 OSC 拦截、验签与剥离**（`OSC 7577/3008/7900/7901`、`OSC 52;?` 过滤、Bucket A 本地代答） | [RFC-0000](../rfcs/0000-open-terminal-protocols.md) / [RFC-0001](../rfcs/0001-terminal-semantics-and-message-protocol.md) | **纯 Rust 零依赖 ECMA-48 状态机（`octoii-osc`）** + **`hmac 0.12` / `sha2 0.10` / `subtle 2.6`** | `vte` / `vtparse` | 纯内部流过滤器，100% 原样 UTF-8 透传与 16 KiB 防 OOM 上限 |
| **服务端无头 VT 状态机**（网格、检查点 ANSI、`Mode 2004/2027`、`Alt-Screen`、scrollback 快照） | [RFC-0002](../rfcs/0002-microkernel.md) `Proc(Pty)` | **`libghostty-vt 1.1+`**（MIT 稳定 1.x C ABI，无头零 GPU 依赖，经 `octoii-term` 绑定） | `alacritty_terminal` / `wezterm-term` | 封装在内部 `HeadlessVt` trait 之后，与端侧 100% 同源字宽 |
| **端侧 GPU 终端渲染**（Metal 120Hz、CJK/Emoji `Mode 2027`、`Mode 1006`、`OSC 8/22/66/5522/7501`、`APC`） | [RFC-0005](../rfcs/0005-clients-and-native-shells.md) `TerminalEngine / Pane / View` | **官方 `libghostty-vt 1.1+` Apple XCFramework + 薄 Swift Metal 渲染器**（或完整 **`libghostty`**，隐藏在 `OctoiiKit` 内部 Metal 适配层后） | 完整 `libghostty` / 未来 Vulkan・D3D 后端 | **零 fork 上游源码**；严禁在公共协议、SwiftUI 视图或目录名出现第三方库名 |
| **PTY 与 OS 沙箱/系统调用**（`terminal-holder`、`termios.ECHO`、`pidfd`、`cgroups v2`、`Landlock`/`Seatbelt`） | [RFC-0002](../rfcs/0002-microkernel.md) §4.2 | **`rustix 1.1`** + 平台原生系统调用（消除旧版 `rustix 0.38` 重复依赖） | `nix` / `libc` | 严格限制在 `octoii-sandbox` 与 `terminal-holder` 宿主边界 |
| **跨网多路径 E2EE 传输与转发**（`octoii/v1`、`octoii/sync/v1`、`octoii-tunnel/tcp/v1`、`X25519MLKEM768`） | [RFC-0002](../rfcs/0002-microkernel.md) §1.1 / [RFC-0004](../rfcs/0004-services-and-extensibility.md) §5 | 第一方开源 **`octoii-tunnel`** / **`octoii-relay`** / **`octoii-tunnel-tcp`**（底层 `tokio 1.54` · `quinn 0.11` · `rustls 0.23` · 统一升级 `ed25519-dalek 3.0`） | — | 不抢占 OS VPN/TUN 槽位，纯用户态多路径 |
| **受控浏览器外设**（`UserBrowser` + `Host` + `--control-fd`） | [RFC-0004](../rfcs/0004-services-and-extensibility.md) §2 | 第一方开源 **`octoii-browser`** | — | 以标准 `Pipe` 子进程 + `AF_UNIX` socketpair 控制面接入 |
| **确定性工具聚合沙箱（`CodeMode`）** | [RFC-0004](../rfcs/0004-services-and-extensibility.md) §1.2 | **`QuickJS-ng v0.16.2+`**（`octoii-script` vendored C 同步至最新稳定版） | Wasm 确定性沙箱 | 仅用于工具爆炸治理，绝不演变为通用插件运行时 |
| **线协议、签名与记录编解码**（`octoii/v1`、确定性 `SignedGrant` 签名、`octoii://pair\|join`、`octoii-storage` 记录） | [RFC-0002](../rfcs/0002-microkernel.md) §1.1 / §2.1 | **标准二进制 CBOR（`ciborium 0.2` + `serde_bytes 0.11`，RFC 8949）** + 服务端检索 **`regex 1.13`** | — | 零位置耦合、支持 `#[serde(default)]` 向前演进与原生字节串 |
| **持久化、加密、冷热归档、Blob GC 与分布式同步** | [RFC-0002](../rfcs/0002-microkernel.md) §1.2 / §4.1 | **`octoii-storage` + `siphon-sdk`**（Native Siphon Engine ABI v1：按 `VolumeId` 划界的 `XWing` 后量子 E2EE 卷、`LeaseGuard` + HLC 租约围栏、`ExpectAbsent/ExpectHash(blake3)` CAS、`ArchivePolicy` 冷热分层归档、`BlobRef/StagedBlob` + 自动 GC、多发信人 `InboxStore`、`watch_prefixes`、可插拔 `SyncTransport` + `AuthenticatedHubTransport::pull_replica`、备份/Tombstone 与 iOS `siphon_packaged_static` 静态链接） | 内存 `MemVolumeStore`（单测） | 仅由内核持有卷写租约；桌面动态库强制 `siphon_abi_v1` SHA-256 锁定，iOS 静态打包 |
| **跨语言 FFI 契约**（`Client / Node / Session / Terminal`） | [RFC-0005](../rfcs/0005-clients-and-native-shells.md) §2 | **`UniFFI 0.33`**（一键产出 Swift / 未来 Kotlin & C# 绑定）+ 原始二进制缓冲回调 | C ABI 手写桥接 | 热路径 PTY 字节流直通二进制回调，禁每包转 JSON |
| **流压缩、零轮询监听与原生高亮**（≥512B 压缩、`FSEvents`/`inotify`、零 WebView 源码/Diff 高亮） | [RFC-0002](../rfcs/0002-microkernel.md) / [RFC-0004](../rfcs/0004-services-and-extensibility.md) / [RFC-0005](../rfcs/0005-clients-and-native-shells.md) | **`lz4_flex 0.14`**（纯 Rust 零 C 依赖优先，可选 `zstd 0.14`）· **`notify 9.0`** · **`tree-sitter 0.27`** | `flate2` / 原生系统调用 | 纯内部体验加速细节，绝不泄露进 RFC 公共契约 |

---

## 2. 端到端 PTY 字节流与事件流组装管线

```text
Child Proc (zsh / octoii agent / 外部 CLI)
   │  PTY Slave (/dev/pts/N) + 环境变量 (OCTOII_TOKEN / OSC7577_TOKEN / OSC7901_TOKEN)
   ▼
terminal-holder（独立冻结 v1 ABI 进程：持有 PTY Master + 有界环形缓冲，daemon 热升级不断连）
   │
   ▼
octoii-daemon（微内核）
   ├─ 1. octoii-osc 前置四分桶流过滤器（纯 Rust ECMA-48，零 fork 上游）
   │     · 拦截代答 Bucket A（OSC 4/10/11/12;? · DA1/DA2 · DECRQM/DECRPM · XTVERSION）
   │     · 过滤 Bucket C（丢弃 OSC 52;? 与 >16KiB 畸形帧）
   │     · 解析验签 OSC 7577 / OSC 3008 / OSC 7900 / OSC 7901（常量时间 HMAC-SHA256）
   │     · 将 OSC 7577 与 OSC 7901 从转发字节流与 scrollback 中剥离（防重放与泄露）
   ├─ 2. libghostty-vt 无头状态机（消费剥离后的纯净显示流）
   │     · 维护权威检查点 ANSI、scrollback 文本与 OSC 133/7900 行号切片索引
   │     · 实时提供 Mode 2004 / Mode 2027 / Alt-Screen 状态供队列保护与安全粘贴校验
   ├─ 3. octoii-storage + siphon-sdk（内核持久化与后量子 E2EE 卷引擎）
   │     · 单 Session 独立 VolumeId（XWing E2EE / DeviceRoster v2 / ArchivePolicy 冷热归档）
   │     · Artifact 走 StagedBlob/BlobRef + 自动 GC；持久化队列走 InboxStore；SyncTransport 挂 octoii/sync/v1
   └─ 4. octoii-tunnel（单连接 octoii/v1，三档 QUIC 流优先级 + 后台 octoii/sync/v1）
         · Urgent(1)      ──▶ 控制 RPC / keys / expected_prompt_id / ask / 强类型事件流
         · Interactive(0) ──▶ 纯净 PTY 增量字节流 & Resync 检查点
         · Bulk(-1)       ──▶ Artifact 上传下载 & 历史分页
               │
               ▼
octoii-client + octoii-ffi（Client / Node / Session / Terminal）
   ├─ 二进制缓冲回调直通 ──▶ OctoiiKit TerminalPool / TerminalPane（内部封装 libghostty Metal）
   └─ 强类型不可变视图模型 ──▶ SwiftUI Chrome（微顶栏 badge / prompt 条 / iMessage 气泡视图）
```

---

## 3. 零 Fork 与可替换性守则

1. **绝不 fork 或魔改 `libghostty` 上游源码**：所有自定义协议（`OSC 7900 / 7901`）与安全过滤全部落在 `octoii-daemon` 前置 `vte` 层，端侧仅消费 `libghostty` 官方 `runtime_config` + `action_cb` 与剪贴板回调门禁，确保上游发版零冲突升级。
2. **双层剪贴板门禁**：服务端 `vte` 层直接拦截远端 `OSC 52 ; ?`；端侧 `OctoiiKit` 接入 `libghostty` 的 `OSC 52 / 5522` 剪贴板回调时，强制拒绝静默读取，仅放行人类主动粘贴事件与 `active_client` 受限写入。
3. **单一解析源**：所有 `OSC 7501 / 7900 / 7901` 解析与验签逻辑打包为独立无依赖 Rust crate（未来可直接开源发布为 `RFC-0001` 参考实现），端侧 Swift / Kotlin / C# 零重复解析。

---

## 4. 已有第一方基础设施的前置升级与极小增强清单

以下增强均保持各库通用开源定位，不引入任何业务耦合，也不破坏现有线协议：

1. **`octoii-term`**：将底层绑定升级至 **`libghostty-vt 1.1+`**（同步消费稳定 1.x C ABI 与最新 `OSC 133`/`Mode 2027`/快照修复）。
2. **`octoii-e2ee` & `octoii-tunnel`**：统一对齐 **`ed25519-dalek 3.0`**（消除与 `iroh-base` 的 `2.2 / 3.0` 双版本重复）；其中 **`octoii-tunnel-tcp`** 增补两处极小增强：
   - `TargetLookup::lookup` 透传调用方 `peer: PeerId`，支撑基于 `Actor` / `Capability Grant` 的端口白名单门禁；
   - 目标类型扩展为 `Tcp(SocketAddr) | Unix(PathBuf)`（线上 `octoii-tunnel/tcp/v1` 只传 `service_name`，线协议零改动）。
3. **`octoii-relay` 客户端拨号**：确保 WebSocket/HTTPS 拨号遵循系统 HTTP/SOCKS5 代理与 OS 原生 CA 信任库。
4. **`octoii-browser`（`Host` 后端 `egress.rs`）**：增加可选 `--upstream-proxy <url>`（`CONNECT` / `SOCKS5h`），在校验完 Origin 策略后经宿主机代理出网（`UserBrowser` 后端零改动）。

---

## 5. 分阶段工程落地路线图（参考顺序）

- **Phase 1（协议与微内核底座）**：实现独立的 `RFC-0001` 解析/验签 crate + `vte` 拦截层 + 冻结 v1 `terminal-holder` + `libghostty-vt 1.1+` 无头状态机 + 基于 `octoii-storage` / `siphon-sdk` 的 `Node / Session / Proc` 持久化与同步闭环 + `vault.proxy` + 三级压力守卫 + `Actor/Capability Grant`。
- **Phase 2（用户态 CLI 与 Agent 闭环）**：`octoii` CLI 全矩阵（含零污染 Shell 集成、`--last-cmd`、`inbox`、`top/stats`、`reply`、`doctor`）、服务端逻辑布局（`Session → Tab → SplitTree`）与内置 `octoii agent`。
- **Phase 3（用户态系统服务）**：托管 MCP 池化 + 确定性 `CodeMode`、接入 `octoii-browser`（`--control-fd`）、`Schedule`、`Home`（`~/.octoii/home/`）+ `local.jsonc`、`octoii forward`、`octoii share` 与 Telegram / Discord / Slack 纯出站 Channel Bridge。
- **Phase 4（全原生客户端与端壳）**：`octoii-client` + `octoii-ffi`（4 对象 UniFFI）+ `OctoiiKit`（`TerminalEngine/Pane/View/Pool` 内部适配 `libghostty` Metal）+ `Octoii`（macOS / iOS / iPadOS）+ Blind E2EE Push（NSE < 8 MB + Face ID）。
