# RFC-0007：双端协作浏览器、常驻无头运维与 Proc 弹性编排规格（Phase 5B）

> 主仓内置浏览器设计已由外置 MCP 接入方式取代。见 [RFC-0011.1](0011.1-kernel-slimming-and-dewindowing.md)。

> 当前 BrowserService、PeerIngressRouter 与宿主连接边界见 [RFC-0011](0011-non-ui-architecture-overhaul.md)。

- **状态**：Draft（架构对齐中，待 M3B / M4 收口后分里程碑落地）
- **日期**：2026-12-06
- **前置基线**：`main` `2a11590`（PQC-3 + M3A `octara 0.7.0` 单壳）
- **关联文档**：[RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0003](0003-octoii-term-spec.md) · [RFC-0004](0004-octara-display-server.md) · [RFC-0005](0005-architecture-simplification-and-unification.md) · [RFC-0006](0006-unified-shell-and-directives.md)

---

## 0. 核心铁律

1. **零兼容、零遗留、零垫片**：所有新增模块直接接入 `octoii/v1`、`Gate`、`StateStore` 与 `octoii-ui` 单壳，不保留旧静态预览垫片或双轨协议分支。
2. **绝不打包重型浏览器内核**：端上原生 100% 走 `octara-modules 0.7.0::webview`（0 MB 额外打包体积）；Server 无头侧只写极薄纯 Rust CDP 客户端直连目标机系统已安装的 `chrome / chromium`，不打包 CEF、不依赖 Node.js / Playwright 运行时。
3. **默认轻量授权**：Touch ID / Face ID 默认关闭，任何桌面（含合盖外接键盘）、CLI 与 Linux VPS 场景开箱即用，不以强弹窗阻塞日常工作流。

---

## 1. 双端协作浏览器架构（`Host` 无头 × `Client` 端上）

### 1.1 显式位置二分（严格对齐 Daemon-owned vs Client-local）
浏览器不混为一团，按运行位置、网络视界与身份边界显式分为两类：

| 维度 | `BrowserLocation::Host`（Server 无头） | `BrowserLocation::Client`（端上原生） |
|---|---|---|
| **运行位置与所有权** | 目标 `Host` 的 `octoii-daemon` 侧（**Daemon-owned**），随 `Session / Proc` 生命周期自动回收，无孤儿浏览器进程 | 桌面/移动端 `octara-modules 0.7.0::webview`（macOS/iOS `WKWebView`、Linux `WebKitGTK`，**Client-local**），随窗口 Pane 存在 |
| **驱动实现** | 纯 Rust CDP JSON 客户端，通过私有调试管道连接本机或 VPS 系统 `chrome / chromium` | `octara-modules 0.7.0::webview`（`NativeSlot::Underlay` + `DocumentStart` 桥接脚本 + 类型化 `Rpc`） |
| **网络与身份视界** | 目标机沙箱视界：直连远端 `127.0.0.1:<port>`，默认 `Ephemeral`，**绝不触碰用户本机 Cookie/登录态** | 用户真实视界：支持命名 `Persistent(name)` Profile（用户手动登录）；访问远端 Host 端口经 **`octoii-tunnel`（`X25519MLKEM768`）** 按需拉起加密回环穿透 |
| **核心场景** | Agent 自主验证、远端无 GUI Linux VPS、笔记本合盖后后台跑完闭环、跨源 iframe 深度自动化 | 人眼实时看 Dev Server 效果、真实登录态调试、**Element Picker（`Cite → AnchoredDraft`）** 给 Agent 指问题 |

### 1.2 统一 3 原语契约（`open / observe / act`）
不论底层是 `Host`（CDP）还是 `Client`（WKWebView），CLI、`octoii-script` 与 Agent 只面对同一套极简 3 原语接口：

1. **`browser.open(location, target, profile, viewport?) -> BrowserHandle`**
   - `location`：`Host(HostId)` | `Client`；
   - `target`：`Url(String)` | `HostPort { host: HostId, port: u16, path: String }`；
   - `profile`：默认 `Ephemeral`；仅 `Client` 允许选用用户显式创建的命名 `Persistent(String)`。
2. **`browser.observe(handle, opts) -> PageView`**（唯一只读入口）
   - 一次往返聚合返回：`url`、`title`、`loading`、精简可访问性/交互元素树（含稳定 `ref`）、增量诊断（`console`、`pageerror`、失败的 `fetch/xhr` 请求）；
   - `opts.screenshot = true` 需要 `preview:capture`。Host 用 CDP 抓取有界 PNG，Session 签名保存制品地址与交接目标。Client 截图继续受 RFC-0004 `PaintedCapture` 逐 Block 权限交集约束。
3. **`browser.act(handle, op) -> PageState`**（唯一写入口，单关口过 `Gate` 与人机所有权锁）
   - `op` 为封闭枚举：`Navigate` / `Back` / `Forward` / `Reload` / `Click { target }` / `Type { target, text, clear }` / `Press { key, modifiers }` / `Select { target, values }` / `Hover { target }` / `Scroll { target?, dx, dy }` / `Upload { target, paths }` / `Resize { preset | width, height, color_scheme? }` / `Dialog { accept, prompt_text? }` / `Eval { expr }`（`Eval` 需独立高权许可）。
4. **`browser.close(handle)`**：显式释放目标会话或交还托管权。

### 1.3 安全红线与人机协作规则
1. **人机所有权锁（Human-First Lease）**：
   - Agent 仅可对“自己创建且未被用户接管”的 `Client` Browser Pane 执行 `act`；一旦用户点击接管或切换至个人 `Persistent` 登录态，Agent 的 `act` 一律返回 `HumanControlled` 拒绝，仅保留只读 `observe`；
   - Agent 创建或更新 `Client` 预览默认强制 `focus = false`，绝不抢焦点。
2. **零 Cookie 泄露**：
   - `GetCookies / SetCookie / DeleteCookie` 永远只属于可信宿主内部，绝不暴露给 Agent、CLI 或 `octoii-script`（沿用 `octara-modules 0.7.0` `<redacted>` 脱敏红线）。
3. **Element Picker → `AnchoredDraft`**：
   - `Client` Browser Pane 头栏提供 `Cite` 拾取按钮：点选网页任意元素，提取 `selector + 精简 outerHTML + bounding rect + 最近 console 报错 + 可选裁切截图（受 `preview:capture` 校验）`，封装为 `AnchoredDraft` 塞入当前 `BlockKind::Agent` Composer。
4. **轻量跨端交接（不引入重型视频串流）**：
   - `Host` 无头页面验收完成后，将关键截图与目标地址落成标准 `Artifact` 附在 `ProcEntry` 中；
   - 用户想亲自交互时，点击引用或证据卡的「在端上打开」。daemon 按确切 Block 从签名 Session 解析记录的 `Url / HostPort`，再以人控 `Client` 窗格打开。远端 HostPort 继续走 `octoii-tunnel`。

---

## 2. 轻量分层授权模型（默认关闭生物识别）

1. **默认模式 `ApprovalAuth::Confirm`（开箱默认，零打断）**：
   - **默认不触发 Touch ID / Face ID**；
   - 桌面端保留宿主独占 `SecuritySurface` + `.sensitive()` 隔离与防误触规则（禁止裸 `Space / Enter` 批准），用户通过**显式点击按钮或 `⌘↩`**即由宿主直接以已解锁会话密钥签发加密 `ApprovalReceipt`；
   - CLI / 移动端通过显式确认（如 `octoii proc approve <ticket>` 或点按批准）完成签发，完美适配合盖外接机械键盘、纯终端与 Linux VPS。
2. **可选强化 `ApprovalAuth::Biometric`（默认 `false`，按需手动开启）**：
   - 仅当用户通过配置（如 `security.require_biometrics` 或启动参数 `--require-biometrics`）显式开启后，才对指定高敏类别（私钥导出、新设备登记、签发跨机 `ExecGrant` 或破坏性操作）要求 Touch ID / Face ID。
3. **跨端异步签批**：
   - VPS 或后台 `Proc` 触发 `Blocked` 时挂起 `ApprovalTicket` 并推送给在线设备；任一已授权端签发 E2EE `ApprovalReceipt` 后，目标 Host 验签立刻恢复执行。

---

## 3. 常驻托管、合盖唤醒与 VPS 7×24 运行

### 3.1 跨平台常驻服务托管
- **macOS**：沿用现有 `octoii daemon install`（per-user LaunchAgent `com.octoii.daemon`）；
- **Linux VPS（补齐）**：
  - `octoii daemon install` 自动生成并启用 `systemd --user` unit（`octoii-daemon.service`，`Restart=on-failure`），并校验 `loginctl show-user` 的 `Linger=yes`（确保退出 SSH 后服务与 PTY 不被 systemd 清理）；
  - **无 Keychain 场景的安全解锁**：支持两种无明文落盘路径：
    1. `systemd-creds` 托管加密解锁凭证（推荐用于无人值守自动重启）；
    2. 人工执行 `octoii daemon unlock` 后解锁密钥仅驻留 `octoii-daemon` 进程内存（重启前免再次输入，绝不将明文密钥写入配置文件或环境变量）。

### 3.2 笔记本合盖防抖与唤醒秒级恢复
1. **插电活跃防空闲休眠（可选，默认仅插电生效）**：
   - macOS 上当本地存在 `Working` 态 `Proc` 且处于 AC 插电状态时，daemon 持有一把 `IOPMAssertion`（`PreventUserIdleSystemSleep`），全部本地 `Proc` 离开 `Working` 后立即释放；拔电合盖仍尊重系统硬件睡眠。
2. **Wake / 网络切换主动重连**：
   - daemon 监听 OS 唤醒与网络接口变化事件，醒来后立刻主动触发 `octoii-tunnel`（QUIC + ICE 迁移 + Relay 回退）与远端 Peer / Hub 重连，不干等旧连接长超时；
   - 重连后按 `seq` 游标拉取断线期间远端产出的全部 `ProcEntry`、`Artifact` 与 `ApprovalTicket`；本地被硬件休眠打断的 `Direct` LLM 流基于 `RunBuffer` 状态安全标记为中断可续跑，绝不提交半截脏记录。

### 3.3 无人看守反压与资源硬限额
- 当无前端客户端在线、远端 VPS 上某个 PTY 或工具进程产生高频刷屏输出时：
  - `__term-holder` 维持固定上限的环形历史缓冲与限频快照，确保内存有界；
  - `StateStore` 对单条 `ProcEntry` 及单次工具输出执行截断摘要 + 超限转存 `Artifact` 策略，防止失控日志撑爆磁盘或拖垮 Siphon 同步。

---

## 4. `octoii` CLI 与 `Proc` I/O 完整契约

### 4.1 跨机透明寻址与双轨流
- 所有 `octoii proc` 子命令统一接受带 Host 前缀的 `ProcRef`（本地 `p7`、远端 `vps/p7`），经本地 `octoii-daemon` → `octoii-tunnel` 透明路由，本地与 VPS 命令语法完全一致；
- **Agent Proc**：结构化输入排队幂等，输出为持久化 `ProcEntry(seq)` + 实时 `EntryDelta` 双轨广播，支持多桌面窗口、CLI `watch` 与其他 Agent 并发只读订阅；
- **PTY Proc**：原始字节/尺寸/信号输入由显式控制权租约保护，输出为实时 VT 字节流 + holder 屏幕快照 + 标准 OSC 状态。

### 4.2 Unix 管道与自动化契约
为使 `octoii proc` 可被 Shell 脚本、定时任务与其他 Agent 稳定编排，统一以下参数与退出码：
- **`--stdin`**：从标准输入读取消息或数据（如 `git diff | octoii proc send vps/p7 --stdin`）；
  - 远端 PTY 普通输入只提交一条最多 240 字节的 UTF-8 文本行，可带一个结尾换行。执行端要求终端处于开启回显的规范输入模式，并且没有控制者正在附着。无法读取终端模式时拒绝写入。
- **`--since <seq>`**：按单调游标增量拉取新 `ProcEntry`，避免重复吐出全量历史撑爆 Agent 上下文；
- **`--wait`**：阻塞至当前轮次结束或进入 `Blocked`；
- **`--json`**：稳定的机器可读 JSON / NDJSON 输出；
- **统一退出码**：`0` = 正常完成（`Done`）；`1` = 执行或调用错误（`Error`）；`2` = 进入 `Blocked`（等待审批或人工输入，stderr/JSON 返回对应 `ticket_id`）；
- **`octoii proc attach <ref>`**：以 raw mode 附着本机或远端 VPS 的任意活 PTY（复用 PQC `octoii-tunnel`），按 detach 快捷键安全脱离而不杀进程；
- **`octoii proc approve <ticket>` / `deny <ticket>`**：命令行轻量签批入口。

---

## 5. `Proc` 编排、易读短名与弹性配额（彻底解耦计算与屏幕布局）

Octoii 不另造重型 DAG/YAML 工作流引擎：让授权 Agent 通过 `Proc` 自己操作自己，并配合 `octoii exec`（QuickJS-NG + Stripped TS）实现任意口头或确定性工作流编排。核心原则是**后台计算（`Proc`）与屏幕布局（`Pane`）彻底解耦**——AI 编排子进程无需先切分屏格子，子进程默认静默跑在本地或远端 Host 的 `octoii-daemon` 中，在侧栏/雷达中以 `← parent` 轻角标呈现，用户按需点开 `Peek` 查看。

### 5.1 唯一 1 组 5 个正交编排动词（`octoii proc`）
无论目标是 Structured Agent（`Direct / Acp / Builtin`）、PTY 终端、远端 VPS（`vps/reviewer`）还是 Host 无头浏览器，全部走同一套 5 动词：

1. **`spawn`（零 UI 耦合创建）**：
   - 支持同 Session 内唯一的**易读短名**（`--name reviewer`，匹配 `[a-z][a-z0-9_-]{0,31}`，同时支持 `host/name` 跨机寻址）；
   - 默认无头后台运行（`focus = false`，不切分屏；显式 `--show` 才挂载分屏）；
   - 原生支持隔离参数 `--isolation shared | worktree` 与弹性预算 `--budget ...`。
2. **`send`（精确 Turn 发送与阻塞保护）**：
   - 精确绑定当前 Turn / `seq`，`--wait` 准确等待本轮进入 `Done` 或 `Blocked`（绝不靠屏幕启发式猜测）；
   - 若目标正处于 `Blocked`（等待审批/人工提问），内核直接返回 `ProcBlocked { ticket_id }` 拒绝写入，防止提示词误覆写审批上下文；
   - 支持 `--stdin` 与引用附件。
3. **`wait`（多进程跨机事件汇聚）**：
   - `octoii proc wait <ref...> --any | --all [--timeout <ms>]`；
   - 基于内核事件零轮询唤醒，支持同时汇聚本机与多台 VPS 上的子 `Proc`，彻底消灭 Agent 写 `sleep` 轮询循环。
4. **`read`（结构化增量读取）**：
   - `octoii proc read <ref> --since <seq> [--json]`；
   - Structured Agent 返回完整 `ProcEntry`（含 Reasoning / Action / Diff / Artifact / 完整回复，永不按屏幕行数截断、无需临时文件中转）；PTY 返回干净快照、OSC 状态与新增输出片段（可选 `--match`）。
5. **`stop`（血缘约束清理）**：
   - `octoii proc stop <ref> [--cascade]`；
   - `Gate` 强制校验血缘所有权：Agent 默认仅允许停止自己派生的子孙树，禁止关闭人类或其他根进程的工作；`--cascade` 沿 `spawned_by` 祖先链递归清理全部活跃子孙进程（不再写死仅限 `depth == 0`）。

### 5.2 两个内核值对象：`ProcBudget` 与 `ProcIsolation`
1. **`ProcBudget`（替代硬编码 `depth <= 1`，受 `Gate` 单调衰减约束）**：
   ```rust
   pub struct ProcBudget {
       pub max_concurrent_children: u16, // 默认 4；0 表示禁止派生
       pub max_depth: u8,                // 默认 1（保持扁平）；用户可放宽至 2，内核硬天花板 3
       pub max_total_spawns: u32,        // 默认 24（父树累计上限，防无限建短命子 Proc）
       pub idle_ttl_secs: Option<u64>,   // 空闲子 Proc 自动回收 TTL（可选）
   }
   ```
   - **单调衰减铁律**：子 Proc 继承的剩余预算强制取 `min(parent_remaining, requested)`，绝不允许自我扩容，同时封死纵向与横向 Fork Bomb；
   - **机制倒逼复用**：当达到并发或总量上限时，`Gate` 返回结构化错误 **`ChildQuotaExceeded { active, limit, reusable_idle: Vec<ProcRef> }`**，引导编排方直接 `octoii proc send <reusable>` 复用已有空闲子 Proc。
2. **`ProcIsolation`（并发写代码零踩踏）**：
   - `Shared`（默认，适合只读研究、审查、跑测）；
   - `Worktree { base_ref: Option<String> }`（由宿主创建并随进程生命周期回收独立 Git Worktree，避免并发写任务互相踩踏工作区）。

### 5.3 与 `octoii exec` 的自然组合
- 简单编排：Agent 直接在会话中调用上述 5 个 `octoii proc` 命令；
- 复杂多阶段/扇出重试流水线：Agent 通过现有 `octoii exec`（QuickJS-NG + `swc_ts_fast_strip`）运行简短 Stripped TS 脚本调用同一组 `proc.*` 原语，兼具代码确定性与零新引擎负担。

### 5.4 Agent Session 复用、分叉与安全续接
充分利用 `StateStore`（Siphon）保存厂商中立 `ProcEntry` 真源的优势，以 **2 个轻量值对象 + 1 个重置参数** 统一覆盖热复用、重启冷续接、并行分叉与跨模型/跨机交接：

1. **持久化安全锚点 `ProviderBinding`（挂在 `StateStore` 的 `ProcRecord` 上）**：
   ```rust
   pub struct ProviderBinding {
       pub driver: DriverKind,
       pub native_session_id: Option<String>, // Codex / Claude / ACP 原生会话句柄
       pub last_clean_seq: u64,               // 最近一次干净终结的 ProcEntry seq
       pub tainted: bool,                     // 超时/崩溃/断联副作用未知时置 true
   }
   ```
   - **安全铁律**：仅当 `tainted == false` 时允许自动走原生 `Resume`；一旦上次异常中断无法确认外部副作用（`tainted == true`），禁止静默自动复用，必须显式确认或切 `Handoff / Fresh`。
2. **唯一上下文模式 `ContextMode`（挂在 `SpawnRequest` 上）**：
   ```rust
   pub enum ContextMode {
       /// 全新空白上下文（默认）
       Fresh,
       /// 续接已有 Proc：同厂商同机且 !tainted → 原生 Resume；否则降级为结构化 Handoff
       Resume { from: ProcRef },
       /// 从指定 seq 锚点只读分叉（Builtin 原生零成本；不支持原生 fork 的驱动降级为 Handoff）
       Fork { from: ProcRef, at_seq: Option<u64> },
       /// 轻量交接包：仅注入目标、结论摘要与关键 Diff/Artifact 引用（跨模型/跨机最省 token）
       Handoff { from: ProcRef, include_artifacts: bool },
   }
   ```
3. **活子 Proc 槽位软重置 `octoii proc send <ref> --fresh "..."`**：
   - 同类任务后续迭代直接 `send`（原地热复用上下文与 KV-Cache）；
   - 借同一空闲子 Proc 槽位转做全新无关任务时加 `--fresh`：清空 provider 上下文并在 `StateStore` 记入边界，但保留该 `Proc` 槽位、短名与隔离 Worktree，且**不额外扣减 `ProcBudget.max_total_spawns`**。
4. **不可变审计日志下的 `Builtin` 上下文压缩**：
   - `Direct`（Codex / Claude）由厂商处理内部 compaction；
   - `Builtin` 压缩时绝不删改历史 `ProcEntry`，仅追加不可变 `EntryBody::Checkpoint { summary, covers_up_to_seq }`，后续拼装 prompt 从最新 Checkpoint 起步，兼顾省 token 与审计可回溯。

---

## 6. 分步实施里程碑（排在 Phase 5A M3B / M4 之后）

- **5B-1（`Proc` 编排原语 + Session 复用 + VPS 常驻托管 + 合盖唤醒 + CLI 管道契约）**：
  - `octoii-core` 落地 `ProcBudget`（含 `ChildQuotaExceeded { reusable_idle }`）、`ProcIsolation`、`ProviderBinding(tainted)`、`ContextMode::{Fresh, Resume, Fork, Handoff}`、易读短名、祖先链递归 `Cascade` 与血缘停止校验；
  - `octoii-daemon` + `octoii-cli` 落地统一 5 动词（含 `send --fresh`、`wait --any|--all`、`read --since`、`--stdin / --json / exit 2 / attach / approve`）、`Direct / Acp / Builtin` 持久化 Resume 与 `Checkpoint` 压缩、Linux `systemd --user` + `linger` + `systemd-creds / daemon unlock`、macOS 插电 `IOPMAssertion` + Wake 快连 + 无人看守反压限额。
- **5B-2（端上协作浏览器 `Client` 完整能力）**：
  - 基于 `octara-modules 0.7.0::webview` 落地 `octoii-browser-bridge.js`（`observe` 交互 ref 树 + `console/fetch` 诊断 + `act` + `Cite` Element Picker → `AnchoredDraft`）+ 命名 `Persistent` Profile + 人机所有权锁 + `octoii-tunnel` 远端端口穿透。
- **5B-3（Server 无头浏览器 `Host` 纯 Rust CDP）**：
  - 纯 Rust 极薄 CDP 客户端接入系统 `chrome / chromium`，实现同一套 `open / observe / act / close` 契约与 `Artifact` 跨端交接，在无 GUI Linux VPS 上跑通端到端验收。
