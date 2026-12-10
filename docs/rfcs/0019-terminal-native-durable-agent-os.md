# RFC-0019：终端原生双端与微内核 Durable Agent OS 架构总纲

- **状态**：Approved（取代 [RFC-0018](0018-expo-mobile-and-rust-ffi-architecture.md) 的 Expo/RN 与 Octara 混合路线，定稿微内核总纲）
- **基线提交**：`27ad8e24`
- **关联文档**：[ARCHITECTURE.md](../ARCHITECTURE.md) · [RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0003](0003-octoii-term-spec.md) · [RFC-0011](0011-non-ui-architecture-overhaul.md) · [RFC-0014](0014-synced-home-and-userland-memory.md) · [RFC-0018](0018-expo-mobile-and-rust-ffi-architecture.md)（Superseded）

---

## 0. 核心决策摘要

Octoii 的本质是 **Durable Agent OS**，而不是重型 Markdown 聊天应用或自研 GUI 框架试验场。本 RFC 将整套系统收敛到**唯一执行与呈现面（原生 PTY 终端字节流）+ 极简微内核底座 + 全原生客户端**：

1. **全栈终端原生（单一 PTY 字节流协议，终端引擎可替换；当前实现选型 `libghostty`）**
   - **服务端（`octoii-daemon`）**：通过 `octoii-term`（当前后端 `libghostty-vt 1.0`）维护权威无头终端状态机（独立 holder 进程保活、断线重连检查点、scrollback、`OSC 7501 / 133 / 9;4` 解析与屏幕快照）。
   - **客户端（macOS & iOS）**：端侧终端视图消费统一的原始 PTY 字节流（当前渲染库选型 **`GhosttyKit.xcframework` / `libghostty` Metal GPU，External/Host-Managed IO 模式**，封装在 `OctoiiKit` 内部可独立升级或替换）；彻底删除 `octoii-host` 中的 `vt100`/`vte` 二次解析与 Markdown 聊天投影。
2. **全原生端侧（彻底退场 `octara` 与 Expo/RN）**
   - 以统一 Apple 工程 `apps/apple/`（`GhosttyKit` + 共享 `OctoiiKit` + `OctoiiMac` + `OctoiiIOS`）替代 `crates/octoii-ui`、`apps/octoii-desktop`（Rust）、`apps/octoii-ios`（Rust）与全部 9 个 `octara*` 依赖，不再引入 Expo / React Native / Node / Metro。
   - 底层通过极薄的 `crates/octoii-ffi`（UniFFI）导出 4 个平台无关对象，未来扩展 Linux GTK4 / Android Compose / Windows 原生壳时零内核改动。
3. **唯一进程执行面：`PTY Proc`（内置 Agent 也是一等 PTY TUI 公民）**
   - 外部 CLI（Claude Code / Codex / OpenCode）、**内置 Agent（`octoii agent` 原生 Rust TUI，基于 `octoii-ai`）**、普通 Shell **100% 同构为 `PTY Proc`**。
   - 退役 `acp` / `direct` 外部 Harness 协议翻译层与 `StructuredSurface` 双轨架构，彻底消灭双轨 UI。
4. **极简微内核（Ring 0 三对象 × 10 原语 + Ring 3 用户态服务）**
   - **Ring 0 只有 3 个不可再分的内核对象**：`Node`（机器 / E2EE Mesh / Vault / 同步）、`Session`（持久化上下文 / Workspace）、`Proc`（活体 PTY / Sandbox+Worktree / 持久输入队列 / 4 状态机），配 2 条贯穿机制：**无状态 `Capability Token`（超界即 `EPERM`）** + **唯一 `Event Stream`（NDJSON 事件流，含极薄 `Attention` 人工介入）**。
   - **拆解重型 `Gate`**：交互式 PTY（Claude / Codex / `octoii agent`）直接在终端内提问并置为 `blocked`，不再维护三套重型审批状态机；静态硬边界归 `Capability + Budget`，无界面后台人工确认归极薄 `Attention`（`Confirm | Input | Secret`）。
   - **逻辑微内核、单二进制部署**：`Schedule`、`Synced Home`、`Managed MCP & Secret Vault`、`CodeMode` 在代码边界上作为 Ring 3 服务通过 10 个原语与微内核解耦，但编译在同一 `octoii-daemon` 二进制中降低运维成本；`octoii agent`、外部 CLI、`Browser Sidecar` 与外部 MCP 作为独立隔离进程运行。
   - **严格单职责**：编排走极简 `octoii` CLI（`spawn / send [--steer|--wait] / wait / read / events / attach / sync / stop`）；**`CodeMode` 专治外部/MCP 工具数量爆炸**；**`Durable`** 贯穿进程、编排/队列、状态与记忆三层。

---

## 1. 全栈架构总览

```mermaid
flowchart TB
    subgraph Apple["Layer 4 · 全原生端壳 (apps/apple/)"]
        MAC["OctoiiMac (SwiftUI/AppKit)<br/>Rex 极简风: 侧栏树 / 自由分屏 / ⌘K / 审批 / 设置"]
        IOS["OctoiiIOS (SwiftUI)<br/>会话列表 / 全屏 Metal 终端 / 快捷条 / ActionDock / Live Activity"]
        KIT["OctoiiKit (Swift 共享层)<br/>UniFFI 绑定 + GhosttySurfaceView (Metal External IO)"]
        MAC --> KIT
        IOS --> KIT
    end

    subgraph FFI["Layer 3 · 极简跨端边界"]
        U["crates/octoii-ffi (UniFFI · 4 对象)<br/>OverviewStore · TerminalChannel · ActionAttention · CommandSurface"]
        HOST["crates/octoii-host (瘦身后)<br/>直吐 TerminalByteStream · 零 vt100 · 零 timeline/diff"]
        KIT --> U --> HOST
    end

    subgraph Daemon["Layer 2 · 逻辑微内核与单二进制宿主 (octoii-daemon)"]
        K["Ring 0 微内核 (3 对象 · 10 原语)<br/>Node(Mesh/Sync/Vault) · Session · Proc(octoii-term/Sandbox/Worktree/Queue)<br/>+ Capability Token(EPERM) + Event Stream(4-State/Attention)"]
        CLI["octoii CLI / UDS 控制面<br/>spawn · send [--steer|--wait] · wait · read · events · attach · sync · stop"]
        R3["Ring 3 内置用户态服务 (通过 10 原语解耦)<br/>CodeMode(工具爆炸治理) · Schedule · Managed MCP(Secret 代注/Browser) · 文本文件同步"]
        STORE["octoii-storage + siphon-sdk<br/>E2EE 持久日志 · Durable 检查点 · 会话与队列存储"]
        HOST <-->|"E2EE QUIC / UDS"| K
        CLI --> K
        R3 --> K
        K --> STORE
    end

    subgraph Procs["Layer 1 · 100% 同构的 Ring 3 PTY 进程 (全部运行在 octoii-term)"]
        B["octoii agent (内置 Rust TUI · octoii-ai)<br/>原生 OSC 7501 · 经内核代理密钥/MCP/存储"]
        EXT["外部 CLI Agent (Claude Code / Codex / OpenCode)<br/>声明式 AgentProfile + SKILL.md · 零阻塞 Hook"]
        SH["普通 Shell / 构建测试命令"]
        K --- B
        K --- EXT
        K --- SH
    end
```

---

## 2. 微内核分层与核心抽象（Ring 0 × Ring 3）

### 2.0 微内核边界：3 对象 + 2 机制 + 10 原语（从 51 个 Syscall 收敛）

遵循 L4 微内核原则——**只有搬出内核就无法保证安全、隔离或身份不可伪造的能力，才留在 Ring 0**。整套内核从历史累积的 51 个冗余 Syscall 收敛为 **3 个核心对象** 与 **10 个正交操作**：

- **3 个不可再分对象**：
  1. **`Node`**：本机与配对的 E2EE 远端机器（`octoii-tunnel` Peer Mesh + 跨节点同步 + OS Keychain 密钥 Vault）；
  2. **`Session`**：跨进程生命周期的持久容器（绑定 Workspace、加密历史、持久化队列、Worktree 产出）；
  3. **`Proc`**：唯一活体执行对象（`octoii-term` PTY 字节流 + `Sandbox/Worktree` 挂载隔离 + 持久输入队列 + 4 状态 `Activity`）。
- **2 条贯穿机制（取代重型 `Gate`）**：
  - **`Capability Token`（静态硬边界）**：每个进程持有不可伪造的能力位图与 `ProcBudget`；越权直接返回 `EPERM`，零弹窗状态机；
  - **`Event Stream` + 极薄 `Attention`**：统一 NDJSON 事件流承载状态变化、退出、队列与无界面后台的通用人工请求 `Attention { id, proc, kind: Confirm | Input | Secret, summary, choices }`；交互式 PTY 直接在终端内提问并标为 `blocked`。

| 归属 | 10 个核心微内核操作 | 取代的冗余旧接口 |
|---|---|---|
| **`node` (2)** | `node.pair` · `node.sync`（CLI：`octoii sync`，统一同步跨机文本目录与加密 Session 状态） | 取代分散的 `Peer` / `SyncedHome` / `HostStatus` |
| **`session` (1)** | `session.open / list` | 收敛 Session 生命周期管理 |
| **`proc` (5)** | `proc.spawn` · `proc.send` · `proc.attach` · `proc.read` · `proc.stop` | 取代 4 套 Spawn + 4 套 Send/Mailbox + 4 套 Stop + 3 套 Read |
| **横切 (2)** | `events.watch` · `attention.reply` + 受控出口 `tool.call` | 取代三套重型 `Gate` 审批状态机，统一事件流与受控 MCP/CodeMode/Browser 代理 |

> **工程部署策略**：代码与 Crate 边界严格执行 Ring 0 / Ring 3 隔离（Ring 3 模块只能经 10 原语与内核交互），但 `Schedule`、`Managed MCP`、`CodeMode` 与文本同步编译在单二进制 `octoii-daemon` 中避免多守护进程运维复杂度；所有 Agent、`octoii-term` holder、`Browser Sidecar` 与外部 MCP 作为独立隔离进程运行。

### 2.1 唯一进程模型：`PTY Proc` + 4 状态机

无论运行内置 `octoii agent`、外部 CLI 还是普通 Shell，在内核里都是同一种 `PTY Proc`：

- **统一身份与边界**：`ProcInstance`、血缘树 `spawned_by`、`ProcBudget`（并发/深度/总派生/空闲 TTL）、`ProcIsolation::{Shared, Worktree}` + `octoii-sandbox`、每进程短期凭证 `OCTOII_SOCK` + `OCTOII_TOKEN`。
- **统一 4 状态观测（`ActivityHub`）**：所有活进程归并输出 4 个状态——`idle` / `working` / `blocked` / `done`（附一行可选 `summary`），通过事件流实时推送，零轮询：
  1. **主通道（精准）**：`OSC 7501`（`octoii agent` 与支持协议的 CLI 原生直报）+ `OSC 133`（Shell 命令边界）+ `OSC 9;4`（进度）。
  2. **兜底通道（通用）**：基于 daemon `libghostty-vt` 屏幕快照与前台进程名的**声明式 `ScreenManifest`**（节流触发，仅在无 `OSC 7501` 时生效），识别主流外部 CLI 的 `working` / `blocked`（等待确认或输入）/ `idle`。
- **零侵入原则**：绝不安装阻塞式 `PreToolUse` / `PermissionRequest` Hook，绝不修改用户全局 `~/.claude/settings.json` 或 `~/.codex/hooks.json`。

### 2.2 极简编排与跨 Session 异步通信（Rex × Herdr × Durable 投递队列）

所有 Agent（内置与外部）与人类脚本共用一套极简 `octoii` CLI（全部支持 `--json`），通过 `OCTOII_SOCK` + `OCTOII_TOKEN` 鉴权。**不需要复杂的收件箱/确认协议**——跨 Proc 与跨 Session 通信本质就是**打进对方的持久化输入队列，带上发送者署名，并支持可选 `--steer`**：

| 命令 | 语义 |
|---|---|
| `octoii spawn` | 按声明式 `AgentProfile`（`builtin` / `claude` / `codex` / `opencode` / `shell`）派生 PTY 进程；支持 `--model`、`--effort low\|medium\|high\|max`、`--access read-only\|ask\|auto\|full`、`--worktree`、`--host <peer>`、`--no-focus`、`--oneshot`、`--resume` |
| `octoii send <target> "<text>" [--steer] [--wait]` | 将带署名（`[from: <sender>] <text>`）的消息写入目标 Proc/Session 的持久化队列（经 `Capability` 鉴权）；默认**异步入队**，加 `--steer` 支持运行中实时插队纠偏，加 `--wait` 则事件阻塞至目标完成本轮回到 `idle/done` |
| `octoii wait <target> --until idle\|blocked\|done` | 事件驱动阻塞等待目标状态迁移（零轮询、零 token 浪费） |
| `octoii read <target> [--lines N \| --diff]` | 读取 `libghostty-vt` 屏幕/历史文本或该 Proc 对应 Worktree 的变更 Diff |
| `octoii send-keys <target> ...` | 向目标发送原始按键/控制序列（例如人工接管确认或纠偏） |
| `octoii events [--filter ...]` | 输出统一 NDJSON 状态事件流（`proc.activity` / `proc.exited` / `attention.requested` / `queue.enqueued`）；`octoii wait` 即其消费者，外部脚本/Webhook 无需插件 Hook 即可订阅 |
| `octoii attach <target>` | 在任意本地/SSH 终端附着 PTY，与 `OctoiiMac`/`OctoiiIOS` 走同一套 `TerminalByteStream` + `Observer`/`Controller` 协议 |
| `octoii sync` | 触发/查看跨节点同步（对应内核 `node.sync`，同步 `MEMORY.md`/`skills`/`agents`/`octoii.jsonc` 与加密 Session 状态） |
| `octoii stop <target> [--cascade]` | 按 Profile 的 `StopMode`（标准信号语义）优雅停止或级联终止子树 |

**队列投递规则（极简三态，零接收端心智负担）**：
1. **默认异步入队**：消息持久化进目标队列（`octoii-storage`，跨重启/跨 `PeerMesh` 不丢）；目标 `idle` 时立刻按 `SubmitMode` 打入 PTY（长文本/附件自动落盘并附带路径）；目标 `working` 时安静排队，等 `ActivityHub` 感知转入 `idle` 后自动按序出队注入；目标休眠/无活跃 PTY 时留在队列，下次唤醒或打开自动消费。
2. **可选 `--steer`（实时插队纠偏）**：不等 `idle`，按目标 `AgentProfile` 的 `SteerMode` 立即投递（如 `octoii agent` / Claude Code / Codex 支持运行中输入行插队则直接送入，不支持则按 Profile 走软打断或置顶队首）。

- **复用并轻度扩展 `AgentProfile`**（[profiles.rs](../../crates/octoii-core/src/driver/profiles.rs)）：不另造新类型，直接在现有 `AgentProfile`（已有 `command` / `submit` / `stop` / `model` / `access_mode` / `budget` / `isolation` / `prompt`）上补齐极简可选字段：`steer`（`SteerMode`）、`effort`（`low | medium | high | max`）、CLI 启动参数映射（如 `model_arg` / `effort_arg` / `access_args` / `resume_arg` / `prompt_arg`）与 `screen_manifest`（存放在 `Synced Home/agents/`，内置 `builtin` / `claude` / `codex` 预设模板，新增任意 CLI 零内核代码改动）。
- **模型 / 推理强度 / 权限模式的统一边界**：
  - **启动与编排期（统一透传）**：新建会话面板与 `octoii spawn` 统一接收 `--model` / `--effort` / `--access`；其中 `access_mode`（`ReadOnly | Ask | Auto | Full`）**首先在 OS 层硬执行**（控制 `octoii-sandbox` 写权限与 `Gate` 审批策略），再按 `AgentProfile` 映射给外部 CLI 对应启动参数（如 Claude `--permission-mode`、Codex `--ask-for-approval`），内置 `octoii agent` 直接原样消费。
  - **运行中切换（原生 TUI 优先，不造重复控件）**：模型与推理强度在终端内直接用各自原生交互切换（外部 CLI 用自己的 `/model`、`/effort`、Shift+Tab，内置 `octoii agent` 用自带 `/model`、`/effort`、`/mode`）；OS 层的 `access_mode` 与 `Gate` 策略则始终由 `octoii-daemon` 权威掌控，支持随时从客户端收紧或调整。
- **上层多 Agent 协作**：通过 `Synced Home` 分发极简 `SKILL.md` 教外部 Agent 使用上述 6 条命令，天然支持同 Session 主从委派与跨 Session 异步协作。

### 2.3 内置 Agent：`octoii agent`（一等 PTY TUI 公民）

保留基于 `octoii-ai` 的内置 Agent，但将其从 daemon 内部 `StructuredSurface` 解耦为 `octoii-cli` 的一等子命令 **`octoii agent`**：

- **零双轨呈现**：运行在 `octoii-term` 真实 PTY 中，使用 24-bit TrueColor 原生 TUI 渲染流式输出、代码高亮、紧凑工具摘要与 Diff，在 Mac/iOS `GhosttyKit` Metal 中与其他 CLI 完全同构。
- **OS 模范公民**：
  - 原生发射精确 `OSC 7501`（`working / blocked / idle / done`）与 `OSC 9;4`；
  - 通过 `OCTOII_SOCK` + `OCTOII_TOKEN` 走 daemon 代理访问模型凭证、`Managed MCP & Secret Vault`、`CodeMode`、`Gate` 审批与 `octoii-storage` 上下文持久化；**API Key 与第三方 Secret 永不进入 Agent 沙箱进程**；
  - 支持交互式常驻 TUI 与 `--oneshot "<prompt>"`（供 `Schedule` 和批处理使用）双模式。

### 2.4 `CodeMode` 的精准边界（治理外部/MCP 工具爆炸）

保留 `crates/octoii-script` 与 `codemode.rs`，并明确其**唯一核心职责**：

- **解决什么问题**：当工作区或用户接入大量外部 MCP Server（几十至数百个工具）时，全量注入 tool schema 会迅速撑爆上下文并降低模型工具选择准确率。
- **如何工作**：将外部/托管 MCP 工具目录收敛为两个元入口——**`search_tools(query)`**（按需检索授权工具 schema）与 **`execute(js)`**（在有界确定性 JS 沙箱中批量调用、过滤、聚合工具返回），经 `octoii exec`（CLI）与 `octoii exec --proc-mcp`（stdio MCP 桥）统一提供给 `octoii agent` 与外部 CLI。
- **审批断点续跑**：脚本内任意受控工具触发 `Gate` 审批时，由 `CodeModeJournal` 持久化挂起，人类在 Mac/iPhone 裁决后幂等重放恢复，不重复执行已结算工具调用。

### 2.5 三层 `Durable` 持久可恢复基座

`Durable` 是整个 Agent OS 的贯穿性基础属性，分为三层：

1. **进程 Durable（Process Durability）**
   - `octoii-term` 独立 holder 进程承载全部 PTY；客户端关闭、网络抖动、笔记本休眠或 `octoii-daemon` 升级重启，所有 `octoii agent` / Claude / Codex / Shell 进程不断流，重连即由 `libghostty-vt` 检查点秒级还原画面。
2. **任务与编排 Durable（Execution & Workflow Durability）**
   - 跨 Session/Proc 持久化投递队列、定时触发（`Schedule`）、长时挂起等待（`wait`）、跨设备人工审批票据（`Gate`）与 `CodeMode` 执行日志（`CodeModeJournal`）全部落盘 `octoii-storage`；即使审批等待数小时、目标 Session 休眠或经历 daemon 重启，仍能幂等恢复、绝不丢失队列消息或重复产生副作用。
3. **状态与记忆 Durable（State & Context Durability）**
   - `octoii-storage`（+ `siphon-sdk` E2EE 日志）、`Synced Home`（`MEMORY.md` / `skills/` / `profiles/`）以及 `ProviderBinding`（外部 CLI `--session-id/--resume` 与 `octoii agent` 会话历史）确保持久可追溯、跨 Mac/VPS/iPhone 加密同步。

### 2.6 正交 OS 系统服务（完整保留）

| 服务 | 现有位置 | 新架构定位 |
|---|---|---|
| **`Schedule`** | `octoii-daemon/src/automation/schedule/` | OS 级定时与事件触发器；触发动作收敛为 `spawn` / `send`（支持 `octoii agent --oneshot` 或向指定 Session 异步投递），不再背负 `StructuredProc` 分支。 |
| **`Synced Home`** | `octoii-daemon/src/synced_home/` | 跨设备 E2EE `$HOME` 同步盘，统一分发 `MEMORY.md`、`skills/`、声明式 `profiles/` 与配置。 |
| **`Managed MCP & Secret Vault`** | `octoii-daemon/src/mcp/` | 统一托管第三方 MCP 与凭证注入（防密钥回显、沙箱启动），经 `ToolRegistry` + `CodeMode` + `--proc-mcp` 服务所有 Agent，真实密钥永不泄露进 Agent 进程。 |
| **`Browser Sidecar`** | `octoii-daemon/src/exec/sidecar.rs` + `mcp/managed.rs` | 独立受管浏览器外设进程，保留租约与人类独占控制边界，对外通过 `octoii browser` / `Managed MCP` 暴露，零内核耦合。 |
| **`Worktree + Sandbox`** | `octoii-daemon/src/worktree/` + `octoii-sandbox` | 解除对 PTY Agent 委派 Worktree 的限制，允许任意 PTY Agent 在隔离 Worktree + 保留 `xterm-256color` 交互能力的沙箱中并发运行，产出确定性 Diff。 |
| **`Peer Mesh`** | `octoii-daemon/src/peer_mesh/` + `octoii-tunnel` | E2EE QUIC 零配置跨机互联，本机 Mac、远程 Linux/VPS 与 iPhone 透明共享同一套 `spawn / send / wait / attach / Gate` 语义。 |

### 2.7 零私有 SDK 扩展体系（对齐 [RFC-0012](0012-three-layer-extensibility-and-plugins.md) × Rex × Herdr）

坚决拒绝自造私有插件 SDK 或引入第二套脚本引擎（**不引入 Lua / Node / Bun 运行时**），全部扩展复用现有原语：

1. **本地可覆盖的声明式 Manifest（借鉴 Herdr）**：`AgentProfile`（含启动参数映射、`SteerMode` 与 `ScreenManifest`）与 `Skill` 按 **本地覆盖 > `Synced Home` 同步 > 内置预设** 三层加载，用户改几行文本即可扩展新 CLI 或微调状态检测，无需重编 daemon。
2. **CLI / Socket 即插件 API（借鉴 Herdr）**：外部工具或脚本可用任意语言编写，统一通过 `octoii` CLI / `ToolRegistry`（MCP / CLI）接入，强制过 `octoii-sandbox`、`Gate` 与 `Secret Vault`。
3. **声明式快捷键与 `⌘K` 自定义 Action（借鉴 Rex，仅限端侧配置）**：允许在配置中声明轻量快捷键和 `⌘K` 命令条目，动作仅绑定端侧布局指令或调用 `octoii spawn / send / exec`，零脚本引擎包袱。
4. **未来扩展包形态（零新概念）**：任何可分享的扩展包（`octoii ext install`）本质只是一个目录，打包标准的 `skills/*.md` + `agents/*.md` + `mcp`/CLI 声明 + `triggers` + 可选 `⌘K` Action，完全复用 RFC-0012 既有安全与加载模型。

### 2.8 全局 Unix 路线约束

1. **统一 NDJSON 事件流（`octoii events --json`）**：所有状态变更（进程活动、退出、审批请求、队列入队）统一输出为可管道订阅的 NDJSON 流，不另造私有插件 Event Hook 框架。
2. **管道友好与标准退出码**：核心 CLI 命令支持 `stdin` 管道喂入（如 `git diff | octoii send reviewer --wait`、`octoii read worker --diff | octoii send lead`）、`--json` 结构化输出与标准退出码（`0` 成功、`1` 失败、`2` 拒绝/超时、`130` 中断）。
3. **人类意图 vs 运行时状态严格分离**：人读/改的声明（`octoii.jsonc`、`agents/*.md`、`skills/*.md`、`MEMORY.md`）全部是 `Synced Home` 纯文本文件；密钥、身份私钥、Durable `CodeModeJournal`、持久化投递队列与审计日志全部留在 `Keychain` + `octoii-storage`。
4. **用户态能力进程化**：微内核只保留 3 对象（`Node` / `Session` / `Proc`）与 10 个核心操作；Git 合并/PR、代码搜索、Lint、浏览器自动化与第三方 SaaS 留在用户态进程/MCP/CLI，绝不把业务客户端写进内核。
5. **挂载即隔离**：带 `--worktree` 派生的 PTY 进程，其 `$PWD` 与 `octoii-sandbox` 可写根目录物理锁定为独立 Worktree（主工作树不可写），不依赖提示词自觉。
6. **客户端平等化**：纯终端 `octoii attach` 与原生 `OctoiiMac` / `OctoiiIOS` 走同一套 `TerminalByteStream` 与 `Observer`/`Controller` 仲裁协议。

---

## 3. 客户端内核瘦身与 `octoii-ffi` 4 对象契约

### 3.1 `octoii-host` 瘦身原则

- **新增一等 `TerminalByteStream`**：直接透传 `octoii-client::observe_terminal` 的原始帧（`Attach { size, ansi, stream_offset }` / `Data { bytes }` / `Metadata(TerminalMetadata)` / `ResyncRequired`），彻底绕过中间 VT 解码。
- **多端并发 Resize 仲裁**：
  - 默认以 **`TerminalRole::Observer`** 接入（不发 `resize`，移动端按原列宽配合手势缩放/横屏浏览，绝不把桌面 140 列 TUI 挤乱）；
  - 仅在用户显式“接管输入 / 适配当前屏幕”升级为独占 **`TerminalRole::Controller`**（带 `owner_epoch`）时触发 `resize`；切后台自动释放控制席位。
- **删减清单**：移除 `vt100`、`vte` 依赖与 `TerminalPresentation`/`TerminalGrid`，移除 `app/timeline.rs`、`app/diff.rs` 与重型 Markdown `fixture_backend`。

### 3.2 `crates/octoii-ffi`（UniFFI 极简 4 对象边界）

所有原生壳（`OctoiiMac`、`OctoiiIOS` 及未来非 Apple 端）只通过 UniFFI 访问 4 个对象：

1. **`OverviewStore`**：订阅 `Node` / Workspace / `Session` / `Proc` 树、4 状态灯（`idle/working/blocked/done`）、未决 `Attention` 计数与连接状态。
2. **`TerminalChannel`**：
   - `subscribe_bytes(listener)` → 原生回调 `on_attach(cols, rows, ansi)` / `on_data(bytes)` / `on_metadata(meta)` / `on_resync()`（零拷贝直喂 `GhosttyKit`）；
   - `acquire_control()` / `release_control()` / `send_keys(keys)` / `send_raw(bytes)` / `resize(cols, rows)` / `read_history(before_line, limit)`。
3. **`ActionAttention`**：读取与回复无界面后台任务触发的 `Attention` 请求（`Confirm` / `Input` / `Secret`）。
4. **`CommandSurface`**：`open_session`、`spawn_proc`、`send_proc`、`stop_proc`、`pair_node`、`sync_node`、`settings`。

> **分层铁律**：Rust 内核与 `octoii-ffi` **零 UI 概念**（无 Theme、布局、分屏、Markdown 块）；原生端壳 **零 OS 状态机逻辑**（不管重连退避、E2EE、权限校验与持久化）。

---

## 4. 全原生 Apple 端工程结构（`apps/apple/`）

```text
apps/apple/
├── GhosttyKit/              # 锁版本 Zig 构建脚本产出的 GhosttyKit.xcframework
│                            # 含 External/Host-Managed IO 补丁（macos-arm64 + ios-arm64 + ios-arm64-sim）
├── OctoiiKit/               # Swift 共享模块（macOS & iOS 100% 复用）
│   ├── FfiBridge/           # UniFFI 生成绑定 + Swift async/Observation 包装
│   ├── Terminal/            # GhosttySurfaceView（NSView / UIView 承载 CAMetalLayer + External IO 桥）
│   └── Models/              # Overview / Gate / Pairing 状态绑定
├── OctoiiMac/               # macOS 原生薄壳（AppKit + SwiftUI）
│   └── 左侧状态分组树（Rex 极简风）· 无限制自由分屏/Zoom/Tabs · ⌘K 命令面板 · 审批抽屉 · 设置
└── OctoiiIOS/               # iOS 原生薄壳（SwiftUI + ActivityKit）
    └── 会话状态列表 · 全屏 Metal 终端（手势缩放/快捷键盘栏 Esc·Tab·Ctrl·方向·语音）· ActionDock · 扫码配对 · Live Activity
```

**`GhosttyKit` External IO 构建约束**：
- 锁死上游 Ghostty commit，使用 Zig 交叉编译（`-Dapp-runtime=none -Demit-exe=false`）产出统一 `GhosttyKit.xcframework`；
- 禁用客户端本地 `forkpty`，输出经 `ghostty_surface_write_output(bytes)` 直灌，用户输入/快捷键/DSR 响应经写回调回传 `TerminalChannel`；
- 无论连接本机 `octoii-daemon` 还是远程 VPS，macOS 与 iOS 走完全相同的 External IO 字节流路径。

---

## 5. 全仓「保留 / 瘦身 / 退场」精确对照

| 类别 | 具体模块与依赖 | 处置说明 |
|---|---|---|
| **完整保留** | `octoii-core`、`octoii-protocol`、`octoii-exec-proto`、`octoii-storage`、`siphon-sdk`、`octoii-runtime`、`octoii-client`、`octoii-sandbox`、`octoii-script`、`octoii-term`（`libghostty-vt 1.0`）、`octoii-ai`、`octoii-tunnel`、`octoii-e2ee` | Agent OS 核心内核与 Durable 底座 |
| **服务保留并对齐** | `octoii-daemon/src/{worktree, peer_mesh, automation/schedule, synced_home, mcp, exec/mailbox.rs, exec/codemode.rs, exec/sidecar.rs, exec/terminal_activity.rs}` | `mailbox` 简化为持久化投递队列（带 `[from: ...]` 署名、空闲自动出队注入、可选 `--steer`）；`schedule` 触发收口至 `spawn`/`send`；`terminal_activity` 增加 `ScreenManifest` 兜底；`worktree` 放开 PTY Agent 沙箱隔离 |
| **重构升级** | `apps/octoii-cli`（新增 `octoii agent` TUI 与统一 `spawn/send/wait/read/send-keys/stop` 命令）、`crates/octoii-host`（直吐 `TerminalByteStream`）、新增 `crates/octoii-ffi` + `apps/apple/` | 统一 PTY 执行面与全原生 Ghostty 双端 |
| **彻底退场（~1.5 万行）** | `crates/octoii-ui`、`apps/octoii-desktop`（Rust）、`apps/octoii-ios`（Rust）、全部 9 个 `octara*` 依赖；`octoii-host` 的 `vt100`/`vte`/`timeline.rs`/`diff.rs`；`octoii-daemon` 的 `exec/drivers/{acp.rs, acp/, acp_stdio.rs, direct.rs}`、4 个 `octoii-harness-*`/`agent-client-protocol` 依赖、`StructuredSurface` 双轨 | 清除自研 GUI 框架、重复 VT 解析、脆弱上游 CLI 协议翻译与双轨聊天模型 |

---

## 6. 分阶段落地路线与门禁

- **Phase 1 · 微内核收口与 10 原语闭环（纯 Rust，全自动化单测护航）**
  1. `octoii-host` 新增 `TerminalByteStream`，剥离 `vt100`/`vte`/`timeline`/`diff`；
  2. `octoii-daemon` 按 Ring 0 / Ring 3 收口：扩展 `AgentProfile`（`SteerMode` / `effort` / 参数映射 / `ScreenManifest`）、将重型 `Gate` 拆为无状态 `Capability` + 极薄 `Attention`、将 `Mailbox` 简化为持久化 PTY 投递队列（署名入队 + 空闲自动出队 + 可选 `--steer`）、放开 PTY Agent `Worktree + octoii-sandbox` 隔离与 `ProviderBinding` 续跑、`Schedule` 对齐 `spawn`/`send`、退役 `acp`/`direct` harness，并按 10 原语逐步收敛 `Syscall`（含 `node.sync` 与 `events.watch`）；
  3. `apps/octoii-cli` 落地 `octoii agent`（基于 `octoii-ai` 的 PTY TUI + `OSC 7501` + daemon 代理密钥/MCP/存储）与 `spawn / send / wait / read / events / attach / sync / stop` 管道友好 CLI；
  4. 新增 `crates/octoii-ffi`（4 对象 UniFFI 导出），更新 `docs/ARCHITECTURE.md` 与 `tools/check_layers.py`，验证 `cargo check --target aarch64-apple-ios` 与全仓测试绿通。

- **Phase 2 · `GhosttyKit.xcframework` + `OctoiiKit` 端到端垂直切片**
  1. 建立锁版本 Zig 构建 `GhosttyKit.xcframework`（External IO，覆盖 macOS + iOS 模拟器/真机）；
  2. 落地 `OctoiiKit`（UniFFI Swift 包装 + `GhosttySurfaceView` Metal 视图），在 macOS 与 iOS 27.2 模拟器跑通真交互：`octoii-daemon` → `octoii agent` & `Claude Code` 双向实时流 + `OSC 7501` 状态灯 + `Observer`/`Controller` 切换。

- **Phase 3 · 双原生壳完善 + 正式清理旧 UI**
  1. 完善 `OctoiiMac`（侧栏树 + 自由分屏/Zoom/Tabs + ⌘K + 审批抽屉 + 设置）与 `OctoiiIOS`（会话列表 + 全屏 Metal 终端 + 快捷键盘栏 + ActionDock + 扫码配对 + Live Activity）；
  2. 验证通过后，正式从 workspace 删除 `crates/octoii-ui`、`apps/octoii-desktop`、`apps/octoii-ios` 与全部 `octara*` 依赖，完成历史架构退场。
