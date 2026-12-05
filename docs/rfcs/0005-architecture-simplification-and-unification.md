# RFC-0005：全仓架构精简、协议统一与命名收口规格（Phase 5A M2.5）

- **状态**：Approved（Phase 5A M2.5 实施基线，位于 M2 `6f27856` 之后、M3A 原生单壳 UI 之前）
- **日期**：2026-12-05
- **协议基线**：`octoii/v1`（统一本地控制与窗口协议）· `octoii/exec/v1`（远端围栏执行）
- **关联文档**：[RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0002](0002-siphon-slimming-and-state-store.md) · [RFC-0003](0003-octoii-term-spec.md) · [RFC-0004](0004-octara-display-server.md)

---

## 0. 铁律：零兼容、零遗留、零垫片

Octoii 当前处于 `0.0.1` 架构定型期。本 RFC 旨在面向长期演进，一次性把前四轮切片累积的套娃目录、双轨流、重复协议、上帝文件与不一致命名彻底收口，为 M3A–M4 及后续跨端扩展奠定极简且高弹性的长期底座。

**严格执行以下三条铁律（重复强调三次，不得打折）：**
1. **零兼容、零遗留、零垫片**：禁止过渡类型、兼容别名和双轨分支。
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

## 2. 规范模块与命名

### 2.1 核心领域

`octoii-core` 在 crate 根直接提供 `approval`、`block`、`driver`、`entry`、`gate`、`kernel`、`syscall`、`llm`、`secrets`、`declarations` 和 `verify`。驱动配置与上下文组装归属 `driver`。远端状态转换由内核负责。

`ModelProvider` 将模型文本增量交给 Builtin 轮次的 `RunBuffer`。Builtin、Direct、ACP 的实时输出均为 `EntryDelta`，提交记录均为 `ProcEntry`。探索操作使用 `InspectOp`（`Read` / `Search`）。

跨主机的逻辑会话位置由 `SessionAddr { host: HostId, session: SessionId }` 表达。`octoii-storage::StoreKey` 负责持久键编码，所有既有前缀和二进制字段布局保持原样。

### 2.2 客户端、嵌入式运行时与 CLI

- `octoii-client::rpc` 持有本地协议和客户端。`scoped_reader` 提供端无关的 `ScopedReader`、`ScopedVolume` 与 `ReadGrant`。
- `octoii-runtime::profile` 持有 Profile 初始化、根密钥保管和宿主凭证。运行时提供 daemon 启动辅助、设备签批、模型连接和 HTTPS Hub 传输。
- `octoii-cli` 持有 macOS LaunchAgent 安装管理和本地命令入口。
- Window 主链使用 `WindowMode`、`WindowStatus`、`WindowMount`、`MountedBlock`、`WindowCredential`、`WindowRequest`、`WindowResponse`、`WindowCommand` 与 `WindowAction`。后者是远程控制面，`workbench_model::Action` 是窗口内的本地操作。

---

## 3. 统一单协议 `octoii/v1`

### 3.1 统一契约（`octoii-client/src/rpc.rs` + `octoii-daemon/src/rpc/`）
在本地 `octoii.sock` 的单一协议 `octoii/v1` 下只保留 **1 套请求信封 + 1 套响应/流帧**：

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
   - `ObserveTerminal { target }` / `ObserveEntries { target, after }`。终端目标为获准 Proc 引用或窗口 Pane，引入输入控制须另过当前所有者校验。客户端与窗口共用同一套流实现。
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
4. **客户端入口 `OctoiiClient`**：
   - 统一封装 `call_syscall(...)`、`window_action(...)`、`attach_window(...)`、`observe_terminal(...)`、`observe_entries(...)`；
   - 远端执行协议 `octoii/exec/v1`（`exec_protocol.rs` / `exec_peer.rs`）保留其密码学围栏（`OriginFence` + `RemoteEffectKey`），并与统一凭证/错误边界对齐，供后续跨主机透明路由演进。

---

## 4. Daemon 子系统

- `manager` 持有 `ProcManager`、内核状态迁移和签批执行边界。`manager/drivers` 通过 `ProcDriver` 执行已获准的启动请求，通过 `StructuredSurface` 驱动结构化轮次，通过 `TerminalSurface` 操作已通过校验的持有器句柄。
- `ledger` 持有 `SessionLedger`。Session 名册、目录与卷授权，冷条目与派发预留，签批、终端快照和远端回执归属各自文件。Siphon 写权、围栏和归档集中于此。
- `hub` 持有 `EventHub` 与本地 `EntryIndex`。实时流和已提交条目投影按实例授权。
- `rpc` 持有单 socket 服务、统一请求分派、订阅转发、窗口连接及受控工具入口。Agent 打开窗口保持 `focus = false`。捕获按 Block 做权限交集，终端和 Browser 分别检查专用授权，采样敏感背景及 `SecuritySurface` 排除在 `PaintedCapture` 之外。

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

1. **源码与结构核验**（排除 `vendor/` 与 `target/`）：
   - 以 RFC 获准版本所在提交 `4799283` 为移除清单基线。检查过渡目录、旧协议、旧符号和参考产品名称在源码与文档中均无残留。
   - 每个领域类型只保留一份定义，无过渡别名或双轨入口。
   - Daemon 的管理、存储、订阅和控制文件按职责拆分，单文件不超过 1,500 行。
2. **全量构建与测试全绿**：
   - `cargo test --workspace --locked` 与 `cargo test --workspace --all-features` 全绿；
   - 两种真实 Hub 签批重连顺序测试通过；
   - `apps/octoii-desktop` `native_smoke` 通过；
   - `aarch64-apple-ios` 交叉编译通过；
   - `python3 tools/check_layers.py --slice3-exit` 全绿（含 Zone A–C 与 `octoii-client` / `octoii-ui` 纯净度检查）；
   - `cargo fmt --check` 与 `cargo clippy --workspace --all-targets` 无新增告警。
3. **文档同步**：
   - 同步更新 `docs/ARCHITECTURE.md`、`docs/UI_DESIGN.md`、`docs/HARNESS.md`、`docs/TOOLS.md` 及 `docs/rfcs/0001`–`0004` 中对应的模块路径、协议名与类型名。
