# RFC-0005：全仓架构精简、协议统一与命名收口规格（Phase 5A M2.5）

- **状态**：Approved（Phase 5A M2.5 实施基线，位于 M2 `6f27856` 之后、M3A 原生单壳 UI 之前）
- **日期**：2026-12-05
- **协议基线**：`octoii/v1`（统一本地控制与窗口协议）· `octoii/exec/v1`（远端围栏执行）
- **关联文档**：[RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0002](0002-siphon-slimming-and-state-store.md) · [RFC-0003](0003-octoii-term-spec.md) · [RFC-0004](0004-octara-display-server.md)

---

## 0. 铁律：零兼容、零遗留、零垫片

Octoii 当前处于 `0.0.1` 架构定型期。本 RFC 旨在面向长期演进，一次性把前四轮切片累积的套娃目录、双轨流、重复协议、上帝文件与不一致命名彻底收口，为 M3A–M4 及后续跨端扩展奠定极简且高弹性的长期底座。

**严格执行以下三条铁律（重复强调三次，不得打折）：**
1. **零兼容、零遗留、零垫片**：不得为了减少改动量而保留 `#[deprecated]` 过渡类型、`pub use New as Old` 别名垫片或 `legacy` 分支。
2. **零兼容、零遗留、零垫片**：旧模块、旧协议路径、旧转译桥与未接入模块树的死代码必须直接删除，并在全仓一次性切换所有调用方、测试与文档。
3. **零兼容、零遗留、零垫片**：每个概念在全仓只允许存在**唯一真源**与**唯一规范名称**；安全与分层红线（`check_layers.py --slice3-exit`、Zone A–C、`Gate`、`SecuritySurface` + `.sensitive()`、`PaintedCapture`、持久化键语义）不得有任何降级。

---

## 1. 收敛后的 4 层极简架构

```text
Layer 4 · 薄宿主壳（apps/，零核心业务逻辑）
  ├── octoii-desktop（原生 Metal 窗口 · SecuritySurface · WebView · 通知 · init.ts Review）
  └── octoii-cli    （锋利 CLI · Inline TUI 伴侣 · macOS launchd 管理 · --skill）

Layer 3 · 统一 UI 引擎（crates/octoii-ui，零 OS 依赖，macOS / iOS 共享）
  ├── workbench_model（单棵 SplitTree · ChromeMode · Overlay · 纯函数 Radar · Action）
  └── M3A 单窗口壳 + 3 渲染基元（VT 终端 / Agent·Markdown·Directive / WebView）

Layer 2 · 纯轻客户端与嵌入式运行时（严格分治）
  ├── octoii-client （唯一 octoii/v1 RPC 客户端 · 只读卷投影 · ScopedReader）
  └── octoii-runtime（唯一 Profile 真源 · DeviceApprover · HttpsHub · BuiltinModel · HostClock）

Layer 1 · 无头常驻内核与基础库
  ├── octoii-core   （平铺领域原语：kernel / entry / block / driver / gate / approval / syscall / llm）
  ├── octoii-daemon （平铺四子系统：manager(统一 ProcDriver) · ledger · hub · rpc）
  ├── octoii-storage（Siphon 卷适配，StoreKey）
  └── octoii-term / octoii-sandbox / octoii-script / siphon-sdk
```

---

## 2. 全仓命名与模块树收口清单

### 2.1 `octoii-core`：取消 `proc_kernel/` 套娃、消灭 `stream.rs` 双轨

- **模块扁平化**：移除 `crates/octoii-core/src/proc_kernel/` 嵌套目录，将核心领域模块直接平铺到 `crates/octoii-core/src/`：
  - `approval.rs`、`block.rs`、`driver.rs`（含 `driver/context.rs`、`driver/profiles.rs`）、`entry.rs`、`gate.rs`、`kernel.rs`、`remote.rs`、`syscall.rs`、`llm.rs`、`secrets.rs`、`declarations.rs`、`verify.rs`。
  - 根模块不再存在 `octoii_core::proc_kernel::*` 路径，全仓统一通过 `octoii_core::{kernel, entry, block, driver, gate, approval, syscall, llm, secrets, ...}` 或根重导出访问。
- **彻底删除旧聊天流转译桥 `crates/octoii-core/src/stream.rs`**：
  - 删除 `LiveEvent`、`LiveSnapshot`、`LiveSubscription`、`LiveEventBus`、`LiveEnvelope`、`LiveReceiver`、`LiveRecvError`；
  - `octoii-runtime/src/builtin_model.rs` 与 `Builtin` 驱动不再经由 `LiveSnapshot` 中转，直接通过 `RunBuffer` 输出 `EntryDelta` 与 `ProcEntry`，与 `Direct` / `Acp` 走 100% 同一条结构化条目管线。
- **合并双份 LLM Provider trait**：
  - `crates/octoii-core/src/llm.rs` 中同义并存的 `AiProvider` 与 `LlmProvider` 收口为唯一 **`ModelProvider`**（同步清理冗余转接层）。
- **细粒度领域词统一**：
  - `entry::Exploration` → **`InspectOp`**（`Read` / `Search`，与 `Command` / `FileEdit` / `ToolCall` 画风一致）；
  - 逻辑会话定位类型统一命名为 **`SessionAddr { host: HostId, session: SessionId }`**（同步用于 `octoii-ui::workbench_model` 及需要跨机定位会话之处）。

### 2.2 `octoii-storage`：`SessionKey` → `StoreKey`

- 将 [crates/octoii-storage/src/octoii_store.rs](../../crates/octoii-storage/src/octoii_store.rs) 中的 `pub enum SessionKey` 更名为 **`pub enum StoreKey`**，彻底消除与逻辑会话定位的撞名。
- **持久化字节前缀保持完全不变**（仅改 Rust 符号名，确保存储键编码与既有金标准校验不发生静默漂移）。

### 2.3 `octoii-client` 与 `octoii-runtime` 职责清晰分治

| 改动项 | 当前位置 / 名称 | 收口目标位置 / 名称 | 理由 |
|---|---|---|---|
| 端无关只读读取器 | `octoii-client/src/desktop_reader.rs`<br>`DesktopReader` / `DesktopVolume` / `DesktopReadGrant` | `octoii-client/src/scoped_reader.rs`<br>**`ScopedReader`** / **`ScopedVolume`** / **`ReadGrant`** | 桌面、CLI、iOS 共用，消除端型绑定 |
| 唯一 Profile 真源 | `octoii-client/src/profile.rs` + `profile/keys.rs`（`ProfileRootStore`）与 `octoii-runtime/src/profile.rs` 割裂 | 统一迁入 **`octoii-runtime/src/profile/`**（删除 `octoii-client/src/profile*`） | `Profile` 只保留一份真源 |
| macOS 服务管理 | `octoii-client/src/launchd.rs` | 迁入 **`apps/octoii-cli/src/launchd.rs`** | `octoii-client` 保持纯轻客户端，不含 OS 守护管理 |
| 未接入死代码 | `crates/octoii-client/src/reactive/`（`entry.rs`, `events.rs`） | **直接删除** | 旧模型残留死代码，零保留 |

### 2.4 Window 主链命名收口（对齐 `Workspace → Session → Proc → Block → Pane → Window`）

| 旧名字 | 新名字 | 位置 |
|---|---|---|
| `DisplayMode` | **`WindowMode`** | `octoii-client::rpc` / `octoii-ui` / `octoii-daemon` |
| `DisplayStatus` | **`WindowStatus`** | 同上 |
| `DisplayMount` | **`WindowMount`** | `octoii-ui` / `octoii-desktop` |
| `ControlledBlock` | **`MountedBlock`** | `octoii-client::rpc` / `octoii-ui` / `octoii-daemon` |
| `DisplayCredential` | **`WindowCredential`** | `octoii-client::rpc` / `octoii-desktop` |
| `DisplayRequest` / `DisplayResponse` / `DisplayCommand` | **`WindowRequest`** / **`WindowResponse`** / **`WindowCommand`** | `octoii-client::rpc` / `octoii-daemon` / `octoii-desktop` |
| `ui_os::UiCommand` | **`WindowAction`**（与 `workbench_model::Action` 语义对齐） | `octoii-client::rpc` / `octoii-daemon` / `octoii-cli` |
| `display_blocks.rs` / `display_previews.rs` / `display_scenes.rs` | **`window_blocks.rs`** / **`window_previews.rs`** / **`window_scenes.rs`** | `octoii-daemon/src/rpc/` |

### 2.5 历史 RFC 清理（全仓零参考产品名）

- 清理 [RFC-0001](0001-agent-os-proc-kernel.md)、[RFC-0003](0003-octoii-term-spec.md)、[RFC-0004](0004-octara-display-server.md) 中残留的 3 处参考产品名称，替换为中性技术表述（如“三层增量接入调度”“外部终端复用方案”）。

---

## 3. 统一单协议 `octoii/v1`（彻底合并 `proc_os` 与 `ui_os`）

### 3.1 现状问题
`octoii-client` 存在 `proc_os.rs`（`Request / Frame`）与 `ui_os.rs`（`UiRequest / UiFrame`）两套独立 UDS 协议，各自重复包装连接握手、错误编解码、`ObserveTerminal`、`ObserveEntries` 与帧转发。

### 3.2 统一契约（`octoii-client/src/rpc.rs` + `octoii-daemon/src/rpc/`）
在单一本地 UDS 协议 `octoii/v1` 下只保留 **1 套请求信封 + 1 套响应/流帧**，彻底删除 `proc_os.rs`、`ui_os.rs` 与双套帧包装：

1. **凭证枚举 `RpcCredential`**（严守原有权限隔离，绝不混用）：
   ```rust
   pub enum RpcCredential {
       Host([u8; 32]),
       Proc(ProcToken),
       Window([u8; 32]),
   }
   ```
   - `Host`：本机人类根凭证（CLI / 宿主初始化）；
   - `Proc`：受控子进程令牌（每次调用过 `Gate`）；
   - `Window`：经 `IssueWindowTicket → AttachWindow` 签发的单窗口受限凭证（绝不可提升为 `Host`）。
2. **统一请求信封 `RpcRequest`**：
   ```rust
   pub struct RpcRequest {
       pub protocol: String, // "octoii/v1"
       pub credential: RpcCredential,
       pub call: RpcCall,
   }
   ```
   `RpcCall` 按清晰命名空间收口：
   - `Syscall(Syscall)`（涵盖 `Workspace / Session / Proc / Approval / Peer / Remote` 全部内核调用）
   - `WindowAction(WindowAction)`（CLI / Agent 驱动当前活跃窗口，继续强制 Agent `focus = false` 焦点礼仪）
   - `WindowIssueTicket` / `WindowAttach { ticket }`
   - `WindowOpenBlock { session, target, place }`
   - `WindowSendDraft { draft }`
   - `WindowControlTerminal { pane }` / `WindowTerminalHistory { pane, before_line, limit }`
   - `ObserveTerminal { pane }` / `ObserveEntries { target, after }`（**唯一**终端与条目观察入口，客户端与窗口共用同一套流实现）
3. **统一帧 `RpcFrame`**：
   ```rust
   pub enum RpcFrame {
       Reply(Box<Result<RpcReply, RpcError>>),
       WindowAttached { draft_token: [u8; 32] },
       WindowRequest(Box<WindowRequest>),
       WindowResponse(Box<WindowResponse>),
       Terminal(TerminalFrame),
       Entry(EntryFrame),
   }
   ```
4. **客户端入口 `OctoiiClient`**（取代旧 `ProcClient` + `ui_os` 零散自由函数）：
   - 统一封装 `call_syscall(...)`、`window_action(...)`、`attach_window(...)`、`observe_terminal(...)`、`observe_entries(...)`；
   - 远端执行协议 `octoii/exec/v1`（`exec_protocol.rs` / `exec_peer.rs`）保留其密码学围栏（`OriginFence` + `RemoteEffectKey`），并与统一凭证/错误边界对齐，供后续跨主机透明路由演进。

---

## 4. `octoii-daemon` 架构拆解与统一 `ProcDriver`

彻底移除 `crates/octoii-daemon/src/proc_os/` 嵌套目录，将 3,167 行的 `runtime.rs` 与 1,369 行的 `store.rs` 按正交职责拆解为 4 个清晰子系统，单文件控制可读体量：

1. **`manager/`（`ProcManager` + `drivers/`）**
   - 统一驱动目录：`drivers/{direct.rs, acp.rs, acp_entry.rs, builtin.rs, pty.rs, remote_origin.rs, remote_receiver.rs, profiles.rs}`；
   - 所有执行后端统一经 `octoii_core::driver::ProcDriver`（及 `StructuredSurface` / `TerminalSurface`）契约接入 `ProcManager`，消除 `runtime.rs` 中庞大的按驱动硬编码分支；
   - 保持 `octoii-term` 独立驻留、`Gate` 鉴权、派发预留（dispatch reservation）与 `Unknown` 诚实状态语义不降级。
2. **`ledger/`（`SessionLedger`）**
   - 拆分 `store.rs` 与其子模块为高内聚文件：`ledger/{mod.rs, sessions.rs, entries.rs, approvals.rs, pty_snapshots.rs, exec_authority.rs, exec_receipts.rs, hub_endpoints.rs, relocate_workspace.rs, window_scenes.rs}`；
   - 唯一持有 Siphon 写权、Lease 围栏、Approval 消费与冷日志归档。
3. **`hub/`（`EventHub`）**
   - 聚合 `entry_stream.rs`（`Sources / EntryTail / Publisher`）、`search.rs`（`EntryIndex`）与实时事件扇出，统一服务本地订阅与 Window 观察流。
4. **`rpc/`（`octoii/v1` 服务端 + Window 桥接）**
   - `rpc/{mod.rs, dispatch.rs, stream.rs, window.rs, window_blocks.rs, window_previews.rs, window_scenes.rs, tool_gateway.rs}`；
   - 保持 `octoii/ui` 全部安全硬约束：Agent `focus = false`、`ui shot` 逐 Block 权限交集 + `PaintedCapture`、Browser `preview:capture` 核验、`SecuritySurface` 严禁导出。

---

## 5. 后量子密码（Post-Quantum）长期演进契约

本轮不更换 `octoii-e2ee 0.0.1` 与 `octoii-tunnel 0.0.2` 既有线协议（避免无故破坏已发布的独立 crate ABI），但确立以下长期演进架构并落好上层边界：

1. **分层演进路线**：
   - **对称层**（`AES-256-GCM-SIV` / `ChaCha20-Poly1305` / `BLAKE3`）：256-bit 天生抗量子，保持不变；
   - **密钥封装与传输层（最高优先，防“先截获后解密”）**：后续在独立仓升级 `octoii-tunnel` 启用 TLS 1.3 **`X25519MLKEM768`**，`octoii-e2ee` 升级 `ScopeKey` 信封至 **Hybrid KEM `X-Wing`（X25519 + ML-KEM-768）**；
   - **身份与签名层**：后续通过协议套件版本号支持 `Ed25519 + ML-DSA-65` 混合签名。
2. **本轮（M2.5）上层解耦纪律**：
   - 在 `octoii-core` 中集中提供 `HostId` 的身份校验/构造抽象方法（如 `HostId::from_verifying_key` / `HostId::matches_verifying_key`），**禁止在 `daemon` / `client` / `runtime` 业务代码里四处散落 `.0 == key.verifying_key().to_bytes()` 裸字节比对**；
   - 这样未来将 `HostId` 升级为定长 32 字节公钥包指纹（`BLAKE3("octoii/v1/host-id", pubkey_bundle)`）时，所有数据库索引、路由表、Approval 键与 UI 层均保持定长 32 字节、零破坏迁移。

---

## 6. 与 M3A–M3B（原生单壳 UI）的无缝衔接

本 RFC（M2.5）完成后，M3A 将直接站在彻底干净的底座上：
- 用 `workbench_model` 驱动的**唯一窗口壳** + **3 类 `BlockRenderer` 基元（VT 终端 / Agent·Markdown·Directive / WebView）** + 统一 `QuickPicker` 一次性彻底替换旧的 `workbench.rs + stage.rs + entry_view.rs` 双壳实现（同样遵循零兼容、零遗留、零垫片）；
- M3B 在同一 `octara-markdown 0.6.1` `BlockSlotRenderer` 上挂载 6 个流式生成式 UI Directive（`metrics / chart / diff / choice / ref / scene`）。

---

## 7. M2.5 验收门禁

1. **零兼容、零遗留、零垫片核验**（排除 `vendor/` 与 `target/`）：
   - `crates/octoii-core/src/proc_kernel/`、`crates/octoii-core/src/stream.rs`、`crates/octoii-client/src/reactive/`、`crates/octoii-client/src/profile*`、`crates/octoii-client/src/launchd.rs`、`crates/octoii-client/src/proc_os.rs`、`crates/octoii-client/src/ui_os.rs`、`crates/octoii-client/src/desktop_reader.rs`、`crates/octoii-daemon/src/proc_os/` 全部移除；
   - 全仓源码与文档扫描不再残留旧符号：`proc_kernel`、`proc_os`、`ui_os`、`DesktopReader`、`DesktopVolume`、`DesktopReadGrant`、`SessionKey`、`AiProvider`、`LlmProvider`、`LiveSnapshot`、`LiveEventBus`、`DisplayMode`、`DisplayStatus`、`DisplayMount`、`ControlledBlock`、`Exploration`（作 `ProcAction` 子项）；
   - `docs/rfcs/0001`、`0003`、`0004` 残留的 3 处参考产品词清零；
   - 无 `#[deprecated]`、无 `pub use New as Old` 兼容垫片；
   - `octoii-daemon` 不再存在单文件超 1,500 行的 `runtime.rs` / `store.rs`。
2. **全量构建与测试全绿**：
   - `cargo test --workspace --locked` 与 `cargo test --workspace --all-features` 全绿；
   - 两种真实 Hub 签批重连顺序测试通过；
   - `apps/octoii-desktop` `native_smoke` 通过；
   - `aarch64-apple-ios` 交叉编译通过；
   - `python3 tools/check_layers.py --slice3-exit` 全绿（含 Zone A–C 与 `octoii-client` / `octoii-ui` 纯净度检查）；
   - `cargo fmt --check` 与 `cargo clippy --workspace --all-targets` 无新增告警。
3. **文档同步**：
   - 同步更新 `docs/ARCHITECTURE.md`、`docs/UI_DESIGN.md`、`docs/HARNESS.md`、`docs/TOOLS.md` 及 `docs/rfcs/0001`–`0004` 中对应的模块路径、协议名与类型名。
