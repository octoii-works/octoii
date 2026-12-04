# RFC-0003：`octoii-term` 独立开源 Crate 详细协议规格

- **状态**：Proposed（配套 [RFC-0001](0001-agent-os-proc-kernel.md) 子规格；独立开源 MIT OR Apache-2.0）
- **日期**：2026-12-04
- **协议基线**：`octoii-term/v1`（零历史包袱，全套初始化 `v1` 基线）

---

## 1. 定位与边界红线

`octoii-term` 是面向所有终端程序、Shell 与 CLI/TUI Agent 的**跨平台持久 PTY 运行时与终端协议引擎**。它既作为 Octoii `ProcKernel` 中 L0 `PtyDriver` 的唯一底层底座，也独立发布到 crates.io 供社区自由复用。

### 架构红线
1. **100% 产品无关**：严禁依赖 `octoii-core`、`siphon*`、`octara*`、`octoii-harness*` 或任何 LLM / MCP / 同步概念。
2. **哑 Holder + 智引擎分离**：将「极简进程持有器（Holder）」与「VT 解析 / 多端分发 / 策略控制库（Engine）」物理拆成两个进程边界，保证上层 Daemon 崩溃、重启或升级时，所有运行中的子进程与 PTY 字节流 **0 丢失**。
3. **绝不猜屏**：进程状态严格来自标准 OSC 协议或显式进程退出码，绝不用正则启发式猜测终端画面内容。

---

## 2. 双层进程架构：哑 Holder + 智 VT 引擎

```text
┌───────────────────────────────────────────────────────────────────────────┐
│ 上层调用方（octoii-daemon / 外部 CLI / 任意嵌入应用）                        │
│   └─ octoii-term 库（VT 状态机 · OSC 解析 · 多 Viewer 调度 · draft_wait）    │
└───────────────────────────────┬───────────────────────────────────────────┘
                                │ 本地 UDS (0600) · octoii-term/holder/v1
                                ▼
┌───────────────────────────────────────────────────────────────────────────┐
│ octoii-term-holder（独立哑常驻进程 · 极小、几乎永不崩溃、支持零宕机热升级）     │
│   只做 5 件事：spawn · pump(+1 MiB 尾环) · resize · signal · reap          │
│   不解析 VT · 不解析 OSC · 不含任何业务逻辑                                  │
└───────┬────────────────────────┬────────────────────────┬─────────────────┘
        ▼                        ▼                        ▼
   [PTY #1: pi]            [PTY #2: nvim]          [PTY #3: cargo watch]
```

### 2.1 `octoii-term-holder` 核心设计（吸收 Herdr `holder` 实战经验）
- **独立写入线程隔离**：每个受管 PTY 拥有独立的 stdin 写入通道；某个子进程卡死不读 stdin 时只阻塞它自己，绝不阻塞主状态锁或其他终端。
- **绝对偏移 + 1 MiB 原始字节尾环**：每个终端持续追踪单调递增的 `raw_offset: u64` 与最近 `1 MiB` 原始字节 `tail`；发往上层引擎的帧队列设 `8 MiB` 有界背压上限（超出时暂缓读取子进程，防 OOM）。
- **Daemon 重启无缝认领（Zero-Loss Reclaim）**：
  - `octoii-daemon` 重启并重连 holder UDS 后，holder 立即返回全量 `HeldTermInfo { term_id, pid, cols, rows, raw_offset, exited }` 及断连期间积压的原始字节尾段；
  - 上层引擎结合本地检查点或尾段重放重建画面，进程 PID、运行态与输出完全不断。
- **零宕机版本热升级（Draining 模式）**：
  - 新版 `octoii-term` 启动新的 holder 进程监听新 socket；旧 holder 收到 `EnterDrain` 指令后停止接收新 `spawn`，继续忠实托管已有终端直到最后一个退出后自动销毁退出。
- **Unix / Windows 进程树与内核级极端防护（完整继承自原 `siphon-sandbox` 实测实现）**：
  - **安全 PTY 开盘**：macOS 使用 `TIOCPTYGNAME` + `O_NOCTTY | O_CLOEXEC | O_NOFOLLOW`，Linux 使用 `TIOCGPTPEER`，彻底避免 `ptsname` 竞争与符号链接替换攻击。
  - **fork 后全量 `CLOEXEC` 清理**：子进程 `exec` 前在 macOS 通过 `PROC_PIDLISTFDS`、在 Linux 通过 `SYS_close_range(3, u32::MAX, CLOSE_RANGE_CLOEXEC)` 关闭父进程所有继承 FD（同时保留 Rust `std` exec 错误管道），防止子进程偷拿 daemon UDS 或存储文件描述符。
  - **XNU (macOS) PTY 退出防死锁（`release_pty_exit`）**：针对 XNU 在 session-leader 退出（含 `SIGKILL`）时若控制终端有未排空数据会卡死退出态的内核特性，循环执行 `tcflush(TCOFLUSH)` 直至 `waitid(WNOHANG)` 可观测退出。
  - **PID 复用防误杀（`ProcessIdentity`）**：记录 `(pid, start_time, pgid)`，在 `signal` / `attach` / 重启后 `reap_orphan` 前强制核验 OS 进程快照（Linux 正确解析含空格、括号与非 UTF-8 的 `/proc/<pid>/stat`；macOS 走 `proc_pidinfo`），杜绝 PID 回绕误杀系统其他进程。
  - **进程组清理契约**：Unix 启动时 `setsid()` 建独立会话与前台进程组；正常 `kill` 向进程组发 `SIGHUP` / `SIGTERM`，超时（默认 3s）升级 `SIGKILL`，**不追杀用户显式用 `nohup` / `setsid` 脱离的后台服务**；Windows（预留 `platform` Trait）采用 ConPTY + Named Pipe + Job Object。
- **Socket 权限硬约束**：运行目录 `0700`、holder UDS `0600`，校验同 UID（`SO_PEERCRED` / `LOCAL_PEERCRED`）。

---

## 3. VT 状态机与原生 OSC 协议族

`octoii-term` 库在内存中为每个活跃终端维护权威虚拟终端状态（推荐基于成熟纯 Rust VT 内核封装，隔离在内部模块，对外仅暴露稳定抽象）：

### 3.1 Headless 启动零卡死保障
- 许多现代 TUI 程序（Neovim、Claude Code、Codex、Pi、Opencode 等）启动时会发出终端查询（如 `DA1/DA2`、`DSR` 光标位置、`OSC 10/11/12` 前景/背景/光标色、`CSI 16t` 单元格像素尺寸）。
- 当进程以 `--bg` 无头启动、尚无任何 Viewer 接入时，`octoii-term` 根据启动参数中的默认 `PtySize`（如 `200×120`）与 `DisplayMetrics { fg, bg, cursor, cell_px }` **即时自动应答查询**，绝不让 TUI 启动超时卡死。

### 3.2 原生 OSC 协议解析表

| 协议 | 解析内容 | 对外事件 / 行为 |
| --- | --- | --- |
| **OSC 7501**（Program Status Protocol） | `working` / `blocked` / `idle` / `done` / `error` / `clear` + 可选简短文本 | 发出 `TermEvent::StatusChanged(ProgramStatus)`；Unix 检测到前台进程回到交互式 root shell 时自动清零状态 |
| **OSC 7577**（Program Resume Protocol） | 程序自报的恢复命令行与工作目录 | 记录在 `TermMeta::resume_hint`，供宿主机重启或崩溃后按策略原地恢复会话 |
| **OSC 7** | 当前工作目录 URI | 更新 `TermMeta::cwd` 并发出 `TermEvent::CwdChanged` |
| **OSC 0 / 2** | 窗口 / 图标标题 | 更新 `TermMeta::title` 并发出 `TermEvent::TitleChanged` |
| **OSC 52** | 剪贴板读写请求 | **默认拦截隔离**；仅在 Viewer 显式授权策略允许时转发，禁止后台无头进程静默读写系统剪贴板 |

---

## 4. 多客户端接入：Rex 式三层分层调度 + `attach` / `detach` / `set_owner`

### 4.1 Viewer 角色与单所有权裁决
- **两种角色**：
  - `ViewerRole::Controller`：可发送键盘/鼠标输入，并决定 PTY 的 `(cols, rows)`。
  - `ViewerRole::Observer`：只读观察（用于后台 Peek、多窗格同屏监控、CLI `attach --observe`、只读 iOS 预览），**永不触发 PTY resize**。
- **单所有权规则**：
  - 任意时刻可挂载 `0..N` 个 Viewer，但至多 **1 个 Active Owner**；
  - 新 `Controller` 接入或调用 `set_owner(viewer_id)` 时，原子切换所有权并按新 Owner 的尺寸触发一次 `SIGWINCH`；原 Owner 自动平滑降级为 `Observer`（收到 `OwnerChanged` 通知，绝不断连）。
- **`detach(viewer_id)` 硬语义**：
  1. 显式调用、或 `TerminalAttachment` 被 `Drop`、或客户端连接断开时自动触发，保证幂等；
  2. **脱离绝不杀死进程**（即使最后一个 Viewer 脱离，终端继续在 holder 中后台运行）；
  3. 若当前 Owner 脱离，Owner 静默归为 `None`（PTY 保持原尺寸后台运行），**绝不自动把控制权抢交给被动 `Observer`**，避免画面意外抖动 resize。

### 4.2 Rex 式三层独立调度接入（首屏秒开，历史不卡流）

当任意客户端（Ghostty CLI、Octara GUI 窗格、远程 SSH 或在线 iOS）调用 `attach(viewer_id, role)` 时，协议按三个独立阶段交付，避免大历史阻塞首屏操作：

1. **Stage 1 · 首屏状态快照（同步立即返回）**：
   - 包含当前可见屏幕完整单元格状态（字符、属性、颜色）、光标坐标与形态、尺寸 `(cols, rows)`、alternate screen 标志、键盘/鼠标协议模式，以及对应的精确 `snapshot_offset: u64`。
   - 客户端拿到后 **1 帧内即可绘制并开始交互**。
2. **Stage 2 · 实时字节流（从 `snapshot_offset` 无缝续接）**：
   - 推送带绝对 `raw_offset` 的实时 PTY 字节块；
   - 若慢客户端落伍超出引擎内存缓冲，明确下发 `AttachFrame::ResyncRequired`，客户端重新拉取 Stage 1 快照对齐，绝不静默花屏。
3. **Stage 3 · 后台 Scrollback 分页补齐（低优先级按需拉取）**：
   - 客户端通过 `fetch_scrollback(before_line, limit)` 在后台反向补齐历史滚动行（默认有界内存环，如 10,000 行 / 4 MiB），且**每个客户端独立维护自己的滚动位置与文本选区**。

---

## 5. 人机同构输入、`draft_wait` 礼让与安全读屏

### 5.1 输入投递与 `draft_wait` 礼让
- **`send(text, DeliveryMode, SubmitProfile)`**：
  - 使用 Bracketed Paste（若程序已启用 `?2004h`）注入文本，等待可配置的 `paste_gap_ms`（默认 30–100ms，适配缓慢解析粘贴的 TUI），再发送配置声明的 `submit` 键序（默认 `Enter`）。
  - **`draft_wait` 人机礼让（`DeliveryMode::Queue` 默认开启）**：引擎记录人类 `Controller` 最后一次交互式击键时间与行编辑活跃状态；当父 Agent 或脚本调用 `send` 时，若人类正在输入草稿，投递自动挂起等待（默认最长 `60s`，可配置）直到人类提交或清空后再发，绝不把机器消息插进人类打到一半的句子中。
- **`send_keys(keys)` & `interrupt(stop_key)`**：
  - 统一键位语法（`enter`、`tab`、`esc`、`up`/`down`/`left`/`right`、`ctrl+c`、`ctrl+\`、`shift+enter` 等），按当前 VT 键盘模式（标准 xterm / Kitty keyboard protocol）准确编码。

### 5.2 结构化读屏（`read_screen`）
- 供上层 `proc.read` 与 Octoii L0 停稳冷快照使用：
  ```rust
  pub struct ScreenSnapshot {
      pub cols: u16,
      pub rows: u16,
      pub alt_screen: bool,
      pub raw_offset: u64,
      pub visible_text: String,       // 剥离控制序列、去除行尾空白的干净纯文本可见屏
      pub history_tail: Option<String>, // 可选附带最近 N 行主屏滚动历史
      pub incomplete_reason: Option<IncompleteReason>, // 如 AltScreen / Gap / Busy
  }
  ```
- **安全读屏约束**：当程序处于 `working` / `blocked` / `error` 或位于 alternate screen 时，默认只读当前内存可见屏，**绝不向程序发送翻页键来“偷读”滚动历史**，防止破坏交互现场。

---

## 6. 核心公共 Rust API 概览（`octoii-term` Crate）

```rust
pub struct TermManager { /* 连接 holder UDS + 管理所有 TermState */ }

impl TermManager {
    pub async fn connect_or_spawn_holder(socket: PathBuf) -> Result<Self, TermError>;
    pub async fn spawn(&self, spec: TermSpawnSpec) -> Result<TermId, TermError>;
    pub async fn list(&self) -> Vec<TermSummary>;
    pub async fn get(&self, id: TermId) -> Option<TermHandle>;
}

impl TermHandle {
    pub async fn attach(&self, viewer: ViewerId, role: ViewerRole) -> Result<TerminalAttachment, TermError>;
    pub async fn detach(&self, viewer: ViewerId) -> Result<(), TermError>;
    pub async fn set_owner(&self, viewer: ViewerId) -> Result<(), TermError>;
    pub async fn resize(&self, viewer: ViewerId, size: PtySize) -> Result<(), TermError>;

    pub async fn send(&self, text: &str, mode: DeliveryMode) -> Result<SendReceipt, TermError>;
    pub async fn send_keys(&self, viewer: Option<ViewerId>, keys: &[KeyInput]) -> Result<(), TermError>;
    pub async fn interrupt(&self) -> Result<(), TermError>;
    pub async fn kill(&self, grace: Duration) -> Result<(), TermError>;

    pub async fn read_screen(&self, history_lines: usize) -> Result<ScreenSnapshot, TermError>;
    pub async fn fetch_scrollback(&self, before_line: u64, limit: usize) -> Result<ScrollbackPage, TermError>;
    pub fn subscribe_events(&self) -> TermEventStream; // StatusChanged / CwdChanged / TitleChanged / Exited
}
```

---

## 7. 验证与验收标准

1. **Daemon 崩溃/重启零丢失测试**：在 holder 托管下运行交互式长任务（含持续输出 + OSC 7501 状态），强制 `SIGKILL` 上层引擎并重启重连，验证子进程 PID 不变、重启期间输出通过 1 MiB 尾环无损补齐、OSC 状态与尺寸完好。
2. **热升级 Draining 测试**：启动新版本 holder 后，旧 holder 拒绝新 `spawn` 且继续维持旧终端正常运行；旧终端全部退出后旧 holder 自动退出并清理旧 socket。
3. **多 Viewer 与 `detach` 语义测试**：`Controller A` + `Observer B` 同看一终端，`B` 发 resize 被拒绝；`A` 显式 `detach` 或异常断连后，进程继续存活、Owner 归 `None` 且不误切给 `B`；`B` 显式 `set_owner` 后接管输入与尺寸。
4. **`draft_wait` 礼让测试**：模拟人类敲入半句未回车时，并发调用 `send(Queue)` 阻塞等待直至人类提交后才投递，无字符交错。
5. **全屏 TUI 与 Headless 启动测试**：在无 Viewer 状态下启动发出颜色/尺寸查询的 TUI 夹具，验证毫秒级自动应答不卡死，随后 `attach` 立即渲染正确首屏并支持 Neovim / 模拟 Agent 完整键盘交互。
6. **跨平台基线**：Slice 1 通过 macOS (Apple Silicon) + Linux (x86_64/aarch64) 全套测试；严格验证零依赖 Siphon / Octara / Octoii 闭源 crate。
