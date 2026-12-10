# RFC-0018：TUI-First 双端架构（桌面 `octara-tui` + 移动 Expo / Rust `octoii-ffi`）与低侵入 Agent 托管

- **状态**：Superseded by [RFC-0019](0019-ghostty-native-durable-agent-os.md)（已演进为全原生 Apple `GhosttyKit` + 极简 Durable Agent OS 总纲）
- **日期**：2026-12-10
- **前置基线**：
  - [RFC-0001](0001-agent-os-proc-kernel.md) / [RFC-0003](0003-octoii-term-spec.md)（`Proc` 内核、`Gate` 授权与 `octoii-term` 独立终端宿主）
  - [RFC-0011](0011-non-ui-architecture-overhaul.md) / [RFC-0011.1](0011.1-kernel-slimming-and-dewindowing.md)（无头服务分层与全协议 `v1`）
  - [RFC-0013](0013-multi-agent-orchestration-and-mailbox.md) / [RFC-0014](0014-synced-home-and-userland-memory.md)（多 Agent `Mailbox`、`WorktreeDelivery` 与 `Synced Home`）
  - [RFC-0017](0017-headless-ui-host-model-and-protocol-deltas.md)（无头 `crates/octoii-host::app` 应用模型）
- **取代与替换范围**：
  - **彻底取代** [RFC-0016](0016-mobile-ui-and-octara-08-architecture.md) 中“基于 `octara 0.8` 的移动端 UI 与双端 Markdown 富文本聊天渲染方案”；
  - **完全替换并移除** `apps/octoii-ios/`、`crates/octoii-ui/src/mobile/` 以及桌面端 `octara-markdown` / 气泡聊天流 / `RunFold` / `StepInlineDiff` 等重型富文本视图；
  - **核心不变**：Octoii 的护城河是底层的 **结构化 Agent OS 内核**（`octoii-core` / `octoii-daemon` / `octoii-sandbox` / `octoii-tunnel` / `octoii-host`），客户端回归像 Rex 一样极致安静、极薄的 **TUI-First 控制台**。

---

## 0. 核心定位与不可降级铁律

### 0.1 一句话定位
> **底层是 100% 结构化的 Octoii Agent OS；桌面与手机双端不做 Markdown 富文本渲染，统一拥抱 TUI 作为交互画布，外部 CLI Agent 以零阻塞 Hook 的最低侵入方式接入。**

### 0.2 六条铁律
1. **核心精力锁死在 Agent OS**：`Session` / `Proc` / `Gate` / `Sandbox` / `Worktree` / `Mailbox` / `Synced Home` / `Triggers` / E2EE `octoii-tunnel` / `Siphon` 同步是唯一核心资产；客户端只做极薄的观察、终端透传与安全审批壳。
2. **双端拥抱 TUI，零 Markdown 富文本渲染引擎**：
   - 外部 CLI Agent（Claude Code、Codex、OpenCode 等）在 `octoii-term` PTY 里直接跑它们原版最强的 TUI，零 UI 翻译税；
   - 自研 Builtin Agent 由结构化 `ProcEntry` 直接渲染为内置结构化 TUI，走同一套终端帧与状态协议；
   - 桌面与手机端均零 WebView、零重型 Markdown / 代码高亮 / Diff 编辑器。
3. **零阻塞 Hook、零全局配置污染**：
   - **绝不安装 `PreToolUse` / `PermissionRequest` 等阻塞拦截型 Hook**，绝不修改用户全局 `~/.claude/settings.json` 或 `~/.codex/hooks.json`；
   - 状态感知默认完全零 Hook（`OSC 7501` 优先 + 声明式 Screen Manifest 兜底），仅在必要时提供可选的纯观察级、异步非阻塞状态上报（超时/失败静默忽略）；
   - OS 能力统一通过启动期临时进程参数注入 **追加 System Prompt + `octoii` MCP Server + 最小环境变量**，进程退出无痕清理。
4. **清晰的安全分工（比拦截 Hook 更牢靠）**：
   - **本地执行爆炸半径** → 由 OS 外层 `octoii-sandbox`（Seatbelt / Landlock）+ `Worktree` 物理兜底；
   - **Agent 原版 TUI 内部确认框** → `OSC 7501` / Screen Manifest 亮灯标为 `Blocked` 并提醒，用户在桌面或手机 TUI 里直接按 `y / n / ⏎` 确认；
   - **跨边界高危操作与 OS 编排**（合并 Worktree、远程派生、秘钥注入、外部动作）→ 全走注入的 **`octoii` MCP Server**，在 `octoii-daemon` 内核天然过 **`Gate` 签名审批**（移动端支持 Face ID）。
5. **手机端零多窗格分屏 + 显式全出血盒模型**：
   - 手机端只做极简 3 页（首页分组列表 / 终端与审批详情 / 设置与远程配对），仅保留 Phone Stack 与宽屏 Master-Detail 两种无分屏版式；
   - Home 与 Detail 各自全出血铺满物理四边（Status Bar 与 Home Indicator 零色差断层），iPhone Duo 横屏保持 1:1 上下对称边距（`14pt / 14pt`）与 `42pt` 跨栏顶栏基线对齐。
6. **彻底替换，不留双套包袱**：Stage T2/T3 验收通过后直接删除旧 `apps/octoii-ios/`、`crates/octoii-ui/src/mobile/` 与 `octara-markdown` 依赖，iOS 编译图实现**零 `octara` 依赖**。

---

## 1. 低侵入 Agent 托管协议（对标 Rex & Herdr 最佳实践）

由 `octoii-daemon` 作为 `Proc` 的 Spawner 亲自拉起进程（[crates/octoii-daemon/src/exec/drivers/pty.rs](/Users/devxiyang/code/devxiyang/octoii/crates/octoii-daemon/src/exec/drivers/pty.rs)），通过以下 **4 个极轻通道** 实现低侵入托管：

### 1.1 启动期临时参数注入（进程级、退出即删、零全局污染）
| 注入项 | Claude Code | Codex CLI | 用途 |
| :--- | :--- | :--- | :--- |
| **追加 System Prompt** | `--append-system-prompt <text>` | `-c developer_instructions=...` | 注入 Octoii OS 协作规则 + 冻结的 `Synced Home` `MEMORY.md`（首 150 行 / 8 KiB） |
| **注入 `octoii` MCP** | `--mcp-config <ephemeral.json>` | `-c mcp_servers.octoii=...` | 暴露 `Mailbox`、`proc.spawn`、`Worktree`、`session.search` 及需过 `Gate` 审批的高危工具 |
| **最小环境变量** | `$OCTOII_PROC` / `$OCTOII_SESSION` | `$OCTOII_PROC` / `$OCTOII_SESSION` | 标识当前 `ProcInstance` 与所属 `SessionId` |
| **会话恢复 ID** | `--session-id <uuid>`（重启后 `--resume <uuid>`） | 上游会话映射 | 零全局 Hook 实现跨重启恢复 |
| **外层 OS 隔离** | `octoii-sandbox` + `Worktree` | `octoii-sandbox` + `Worktree` | 物理锁定目录、凭据与网络边界 |

### 1.2 零阻塞状态感知（接入 `ActivityHub`）
直接扩展 [crates/octoii-daemon/src/exec/terminal_activity.rs](/Users/devxiyang/code/devxiyang/octoii/crates/octoii-daemon/src/exec/terminal_activity.rs) 中已有的 `ActivityHub`（无 viewer 附着时仍持续只读追踪本地 PTY），按优先级融合三级信号，统一投影出 `working | blocked | idle | done` + 简短 `summary`：

1. **P0 · `OSC 7501`（Program Status Protocol，开放标准）**：
   - 解析 `\x1b]7501;state=<state>[:msg=<base64>]\x1b\\`（兼容 `BEL` 终止符）；
   - 同时保留既有 `OSC 9 / 99 / 777` 通知与 `ShellBoundary` 信号；
   - 任何支持 `OSC 7501` 的新版 CLI（含 Claude Code 与我们的 Builtin TUI）天然零配置精准上报。
2. **P1 · 声明式 Screen Manifest（兜底未知/未发 `OSC 7501` 的 CLI）**：
   - 轻量规则检查 `octoii-term` 实时虚拟屏幕底部若干行（spinner 动效、等待确认菜单、空输入提示符），零 Hook 即可准确点亮 `working` / `blocked` / `idle`。
3. **P2 · 可选纯观察级 Hook（非默认、永不阻塞）**：
   - 仅当用户在外部普通 shell 手动启动 CLI 想反向接入 Octoii，或需补齐旧 CLI 事件时，提供类似 `octoii hook notify` 的单向异步命令——上报完即刻退出，超时/失败静默丢弃，**永不阻塞 Agent 执行**。

### 1.3 自研 Builtin Agent 的统一 TUI 化
- Builtin Agent（用于后台触发器、定时任务、Auto-Dream 记忆整理、无外部 CLI 时的默认助手）继续由 `octoii-core` 结构化 `ProcEntry` 驱动；
- 内置一个轻量结构化 TUI 渲染器将其流式渲染到标准终端格网并主动发射 `OSC 7501`，使其在桌面与手机端走与外部 CLI **完全同一条渲染路径**。

---

## 2. 总体分层与仓库拓扑

```mermaid
flowchart TD
    DESK["apps/octoii-desktop (Pure Desktop Octara + octara-tui, Rex-minimal splits)"]
    MOB["apps/octoii-mobile (Expo New Arch + libghostty Metal TUI + expo-glass-effect, 3 screens)"]
    MOD["modules/octoii-host-native (Expo Modules API Swift/Kotlin + libghostty Metal + ActivityKit)"]
    FFI["crates/octoii-ffi (Layer 3 Headless UniFFI -> OctoiiHostFFI.xcframework)"]
    HOST["crates/octoii-host::app (Layer 2 Headless AppHost, Overview/Session/Terminal/Settings)"]
    DAEMON["crates/octoii-daemon (Agent OS: Proc Kernel, Gate, Sandbox, Worktree, octoii-term, ActivityHub OSC 7501)"]

    DESK --> HOST
    MOB --> MOD --> FFI --> HOST
    HOST --> DAEMON
```

### 2.1 `tools/check_layers.py` 分层门禁演进（T2/T3 收口同步更新）
1. `WORKSPACE_EDGES`：
   - **新增** `"octoii-ffi": {"octoii-core", "octoii-protocol", "octoii-host"}`；
   - **移除** `"octoii-ios"`。
2. `IOS_LIBRARIES`：
   - 收敛为 `("octoii-core", "octoii-protocol", "octoii-storage", "octoii-client", "octoii-runtime", "octoii-host", "octoii-ffi")`；
   - `aarch64-apple-ios` 依赖图彻底实现 **零 `octara` / 零 `naga` / 零渲染器依赖**。
3. `NATIVE_LAUNCHERS`：收敛为 `("octoii-desktop",)`；`octoii-ui` 移除 `octara-markdown` 并新增 `octara-tui`。
4. `octoii-ffi` 纳入严格无头依赖校验（禁止拉入任何 `UI_FRAMEWORKS`、`octoii-daemon`、`octoii-cli`、`octoii-script`）。

---

## 3. 极简 `crates/octoii-ffi`（UniFFI）契约

砍掉所有 Markdown / Timeline / RunFold / Diff DTO 后，FFI 边界收敛为 **5 个极简句柄 + 1 个退订器**（全部采用 `uniffi` proc-macro，零手写 `.udl`）：

| UniFFI 对象 | 对应 `octoii-host::app` | 核心操作 |
| :--- | :--- | :--- |
| **`FfiHost`** | `AppHost` | `new_fixture()`、`connect_remote(config)`、`overview()`、`session(session_id)`、`terminal(proc)`、`settings()`、`create_session(workspace_id, title)`、`project_live_activity(now_ms, hide_titles)` |
| **`FfiOverviewHandle`** | `OverviewStore` | `snapshot()`、`project_groups(query)`（去噪副标题 + 单钴蓝状态点）、`subscribe(listener)`、`set_pinned(session_id, pinned)` |
| **`FfiSessionHandle`** | `SessionHandle` | `snapshot()`（含 `procs` 与活跃 `ActionDockSnapshot`：`Approval` / `WorkspaceConfigReview` / `Question` / `SecretRequest`）、`subscribe(listener)`、`review_approval(ticket)`、`decide_approval(ticket, approved, digest_hex)`、`approve_workspace_config(digest_hex)`、`respond_text(request_id, text)`、`respond_secret(request_id, secret)`、`recover_writer()` |
| **`FfiTerminalHandle`** | `TerminalHandle` / `TerminalFrame` | `attach(listener)`（直接向原生侧推送原始 PTY checkpoint + 增量字节流，在 Swift 侧零拷贝直喂 `libghostty` Metal，**不经过 JS 线程**）、`write_input(bytes)`、`resize(cols, rows)` |
| **`FfiSettingsHandle`** | `SettingsStore` | `snapshot()`、`subscribe(listener)`、`update_preferences(patch)`、`pair_remote_host(uri, sas_confirmed)` |
| **`FfiSubscription`** | `AbortOnDrop` | `cancel()`（Drop 时自动中止监听并释放 `AppHost` 弱引用池订阅） |

---

## 4. 桌面端 TUI 化（`apps/octoii-desktop` — Rex 风格极简多窗格宿主）

基于现有的 `crates/octoii-ui/src/desktop/` 做减法，彻底对齐 Rex 的克制简洁：
1. **删除内容**：移除 `crates/octoii-ui/src/mobile/`、`crates/octoii-ui/src/design/markdown.rs`、`crates/octoii-ui/src/desktop/thread/{timeline,run_fold,composer}.rs` 及 `octara-markdown` 依赖。
2. **保留并精炼的 4 块**：
   - **左侧栏**：结构化 Hosts / Workspaces / Sessions 列表（由 `ActivityHub` `OSC 7501` + Screen Manifest 驱动的精准状态点与一句话摘要、中性选中胶囊）+ `⌘K` 快切 + `👁` 聚焦过滤 + 主题切换 + Settings 入口；
   - **右侧 Rex 自由分屏舞台**：任意横纵分屏 / Zoom / Tab，每个叶子窗格直接渲染 **`octara-tui` GPU 终端**（挂接 `AppHost::terminal(target)`，全键盘直通、自动 resize）；
   - **结构化 `Gate` 审批条**：仅当该 Session 存在 `octoii` MCP 触发的活跃 `ActionDock`（Approval / Secret / Question）时，在窗格底部静默浮出 `.sensitive()` 审批岛（带 `Digest` 展开、中性 `Ghost` 风格 `Deny` 与单色 `Approve`）；
   - **独立 Settings**：Daemon 状态、Remote Hosts（含手机扫码配对）、外观与主题。

---

## 5. 移动端 Expo（`apps/octoii-mobile` — 极简 3 页 + `libghostty` Metal GPU TUI）

彻底替代 `apps/octoii-ios/`，基于 **Expo New Architecture（Prebuild / CNG + `pnpm`）**，**零 WebView、零 Markdown 渲染、零多窗格分屏**：

### 5.1 极简依赖栈
- **本地 Expo Module** `modules/octoii-host-native/`：官方 Expo Modules API（Swift / Kotlin，走 JSI）包装 `OctoiiHostFFI.xcframework`（由 `scripts/build-mobile-ffi.sh` 一键编译生成）、**`libghostty` 原生 Metal 终端视图（`CAMetalLayer`，优先评估 `expo-libghostty` 或直接封装 `GhosttyKit.xcframework` 暴露 `<OctoiiTerminalView />`，Android 侧对应 `libghostty-vt` + Canvas 降级）** 与 `ActivityKit` 灵动岛。
- **核心 UI 库**：`expo-router` + `react-native-screens`（原生右滑返回 + `formSheet`）、`react-native-safe-area-context`、`react-native-keyboard-controller`、`expo-glass-effect`、`expo-symbols`、`expo-haptics`、`expo-local-authentication`（Face ID）、`expo-secure-store`（Keychain）、`expo-camera`（扫码配对）。

### 5.2 仅 3 个页面 + 盒模型铁律
1. **首页（Home）**：
   - 全出血 `GROUPED_CANVAS`（Light `#F2F2F7` / Dark `#000000`）直达 Status Bar 与 Home Indicator；
   - 原生分组卡片列表（单钴蓝状态点 + 去噪一句话摘要 + 原生下拉刷新 + 仅 `Pin` 安全滑动）；
   - 底部悬浮 3 件套 Liquid Glass 拇指区（`[⚙]`、`[🔍|≡]`、`[👁]`）。
2. **终端详情页（Terminal & Gate）**：
   - 全出血 `Canvas`（Light `#FFFFFF` / Dark `#141416`）直达 Status Bar 与 Home Indicator（**零色差断层**）；
   - 顶栏：圆形 Liquid Glass 返回钮 + 会话标题与状态 + Proc 切换/更多菜单；
   - 主体：**`libghostty` 原生 Metal 终端视图**，PTY 原始字节流走 `octoii-daemon → octoii-ffi (Rust) → Swift → libghostty (Metal)` **全原生零 JS 线程拷贝**，120fps 原生支持 CJK 宽字符、Emoji、连字、平滑回滚、双指缩放与原生拖选复制；
   - 底部跟手键盘区（`KeyboardStickyView`）：
     - 有 `octoii` MCP 触发的 `Gate` 审批时，浮出极简 **`Approve / Deny`（含 Face ID）** / Secret 掩码输入卡；
     - 常态提供 **快捷终端按键条（`Esc` `Tab` `Ctrl` `↑` `↓` `y` `n` `⏎`）** + 简洁文本/语音输入行（发送直接写入 PTY），在手机上回应原版 TUI 确认框一指搞定。
3. **设置页（Settings）**：Remote Hosts（扫码配对 + 6 位 SAS 核验）、Daemon 状态、外观主题与安全开关。
- **宽屏移动端（iPhone Duo 横屏 / iPad）**：Master-Detail 双栏（**零多窗格分屏**），保持 `14pt / 14pt` 严格上下 1:1 对称外边距与 `42pt` 跨栏顶栏基线对齐。

---

## 6. 三阶段实施路线与验收门禁

### Stage T1：Agent OS 低侵入接入（`octoii-daemon`）
- **交付**：
  1. [terminal_activity.rs](/Users/devxiyang/code/devxiyang/octoii/crates/octoii-daemon/src/exec/terminal_activity.rs) 支持 **`OSC 7501`** 解析与声明式 **Screen Manifest** 兜底，向 `OverviewStore` 实时投影 `working / blocked / idle / done` 与简短摘要；
  2. `octoii-daemon` 托管拉起外部 CLI（Claude Code / Codex）时，支持进程级临时注入 **追加 System Prompt（含冻结 `MEMORY.md`）+ `octoii` MCP Server + `$OCTOII_PROC`/`$OCTOII_SESSION`**（退出自动清理，零全局写入）；
  3. 补充 `octoii-daemon` 单元测试（OSC 7501 解析、Screen Manifest 判定、临时参数清理与零全局污染断言）并在本机实测拉起真实 CLI 进程。

### Stage T2：桌面端 TUI 化 & 清理旧移动 UI（`octoii-ui` / `octoii-desktop`）
- **交付**：
  1. 清理 `crates/octoii-ui/src/mobile/` 与 `octara-markdown` 对话视图，叶子窗格接通 **`octara-tui`** 绑定 `AppHost::terminal(target)`；
  2. 保留 Rex 侧栏、多窗格自由分屏/Zoom/Tab、`⌘K`、Settings 与底部 `.sensitive()` `Gate` 审批条；
  3. 全门禁通过 + 桌面 2× Metal 实拍复核（真实分屏 TUI + 审批条）。

### Stage T3：Expo 移动端落地 & 彻底替换 `apps/octoii-ios`
- **交付**：
  1. 新建 `crates/octoii-ffi`（UniFFI）+ `scripts/build-mobile-ffi.sh`（编 `OctoiiHostFFI.xcframework`）；
  2. 新建 `apps/octoii-mobile/`（Expo + `modules/octoii-host-native` + 3 页 + `libghostty` Metal 终端 + 快捷按键条 + `Gate` 审批 + Face ID + 扫码远程连接）；
  3. 验收通过后删除 `apps/octoii-ios/`，更新 `Cargo.toml`、`tools/check_layers.py`（验证 iOS 编译图零 `octara`）与 [docs/ARCHITECTURE.md](/Users/devxiyang/code/devxiyang/octoii/docs/ARCHITECTURE.md)；
  4. `iPhone 18 Pro Max` 与 `iPhone Duo` 真 iOS 27.2 模拟器实拍验收（Home + `libghostty` Metal TUI 详情 + 审批 + 横屏对称 Master-Detail）。
