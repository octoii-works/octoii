# RFC-0012：三原语扩展架构与沙箱插件规格（Command · Rule · Surface + 极薄 `octoii.jsonc` 装配表）

- **状态**：Approved（紧接 RFC-0011 非 UI 底座重构后按 Phase E1–E4 推进，严格执行「零兼容、零遗留、零垫片」铁律）
- **日期**：2026-12-08
- **前置基线**：[RFC-0011](0011-non-ui-architecture-overhaul.md)（依赖其 `octoii-protocol`、`octoii-script` 纯叶节点与 `octoii-daemon::automation` 隔离工作池）
- **取代范围**：彻底取代 [RFC-0008 §4.1–§4.2](0008-memory-mesh-mobile-and-extensibility.md) 中的 `scripts/init.ts` 脚本式静态配置注册方案
- **关联文档**：[ARCHITECTURE.md](../ARCHITECTURE.md) · [TOOLS.md](../TOOLS.md) · [RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0005](0005-architecture-simplification-and-unification.md) · [RFC-0008](0008-memory-mesh-mobile-and-extensibility.md) · [RFC-0011](0011-non-ui-architecture-overhaul.md)

---

## 0. 铁律：零兼容、零遗留、零垫片

Octoii 处于 `0.0.1` 架构定型期。本 RFC 严格继承 [RFC-0005 §0](0005-architecture-simplification-and-unification.md) 与 [RFC-0011 §0](0011-non-ui-architecture-overhaul.md)，以最简正交原语一次性确立未来 3–5 年的统一配置、插件与扩展底座。

**严格执行以下三条铁律（重复强调三遍，不得打任何折扣）：**

1. **零兼容、零遗留、零垫片**：严禁为旧 `scripts/init.ts`（`octoii.config.shortcut` / `picker` / `schedule`）保留任何过渡桥接层、兼容别名或双轨加载逻辑；严禁在 daemon 内为 Builtin / Plugin / MCP / Action 维护多套平行分发器。
2. **零兼容、零遗留、零垫片**：Phase E2 落地时直接物理删除 `scripts/init.ts` 加载路径、旧 `config.d.ts` 与相关死测试，全仓一次性收口到唯一 **`CommandRegistry` + `RuleBus` + `SceneRouter` + 极薄 `octoii.jsonc` 装配表**。
3. **零兼容、零遗留、零垫片**：严禁引入 Bun / Node 外部运行时、严禁自动 `npm install`、严禁向插件暴露无沙箱宿主机 shell（如 `$` 或 `rex.exec("bash -c ...")`）；所有编程扩展必须 100% 守住 QuickJS-ng 确定性沙箱、最小能力授权、`Gate` 围栏与人类精确 diff 审批红线。

---

## 1. 第一性原理：从 8 套平行机制收敛为「3 正交原语 + 1 张装配表」

### 1.1 为什么不做功能堆叠，而做正交归约

传统扩展系统容易演化出多套彼此割裂的机制：给人类用的 `actions`、给 Agent 用的 `tools`、给外部服务用的 `mcp`、给定时用的 `schedules`、给风控用的 `before hooks`、给事件用的 `event hooks`、以及 `pickers` / `views` / `status badges` 三套 UI 协议。

剥离表象后，它们本质上只有 **3 个不可再分的正交原语**：

1. **`Command`（一切能力皆命令）**：无论是 Builtin 内核操作、TS 沙箱插件函数，还是 Layer 3 隔离 MCP 工具，都是同一个带 JSON Schema、调用者集合与能力约束的类型化命令，归于唯一 `CommandRegistry`、过唯一 `Gate`。
2. **`Rule`（一切风控与触发皆规则）**：同步策略拦截统一为 `before(pattern, fn)`；异步事件响应与定时巡检统一为 `on(event | cron, fn)`（把时钟视为标准事件源），归于唯一 `RuleBus`。
3. **`Surface`（一切扩展 UI 皆三槽位声明）**：Picker、Sidecar 面板与状态胶囊全部收敛为唯一声明式协议 `octara.scene/1` 挂载在 **`overlay` / `pane` / `strip`** 三个物理槽位，归于唯一 `SceneRouter`。

外加 **1 张极薄静态装配表 `octoii.jsonc`**（只做 Wiring 装配绑定，不做定义与编程）：声明启用哪些提供者（`plugins` / `mcp`）、按键序列绑定到哪些 `Command`（`shortcuts`）以及权限上限（`policy`）。

### 1.2 全局架构图

```text
               ┌───────────────────────────────────────────────────────┐
               │        octoii.jsonc（唯一极薄装配表 · Wiring Only）      │
               │     plugins (启停/参数) · mcp · shortcuts · policy     │
               │   (基础偏好/动态日程/密钥继续存 Siphon StateStore E2EE) │
               └───────────────────────────┬───────────────────────────┘
                                           │ 装配 & 绑定（零脚本执行静态审计）
        ┌──────────────────────────────────┼──────────────────────────────────┐
        ▼                                  ▼                                  ▼
┌─────────────────────┐        ┌───────────────────────┐        ┌───────────────────────┐
│ 1. CommandRegistry  │        │ 2. RuleBus            │        │ 3. SceneRouter        │
│ 唯一类型化能力总线    │        │ 唯一风控与事件/闹钟引擎 │        │ 唯一声明式 UI 三槽位   │
│                     │ 拦截   │                       │ 产出   │ (octara.scene/1)      │
│ • Builtin 内核命令   │◄───────│ • before(pattern)     │───────►│ • overlay (Picker/表单)│
│ • Plugin (TS VM)    │ 触发   │   同步 Fail-Closed    │        │ • pane    (Sidecar)   │
│ • MCP (Sandbox 进程) │        │ • on(event | cron)    │        │ • strip   (状态胶囊)  │
│                     │        │   异步 隔离工作池      │        │                       │
│ 4向投影：Palette /  │        │ 复用事务 Alarm/Outbox │        │ 原生超越 rex-sidecar  │
│ CodeMode / CLI / 键 │        │ 支持 24x7 VPS 托管    │        │ 与 rex-crab-pond      │
└─────────────────────┘        └───────────────────────┘        └───────────────────────┘
```

### 1.3 技术选型结论（吸收 OpenCode 与 Rex 之长，避开两者之短）

| 选型决策 | 结论 | 核心理由 |
| --- | --- | --- |
| **脚本语言** | **TypeScript（QuickJS-ng + `swc_ts_fast_strip`）**，不换 Lua | ① Agent CodeMode 由 LLM 现场写异步并发脚本，JS/TS 准确率、原生 `async/await`、`Promise.all` 与 JSON 处理断层领先 Lua；② `.d.ts` 全编辑器零插件强补全；③ 复用既有确定性步数/内存沙箱 `engine.c`，且按 RFC-0011 彻底关在 `octoii-daemon` 内部 |
| **装配文件格式** | **极薄 JSONC（`octoii.jsonc` + JSON Schema）**，不选 TOML 也不把开关全写进代码 | ① `"$schema"` 全编辑器零插件补全校验；② 与 `serde_json` / MCP / QuickJS 100% 同构；③ 仅留 4 项纯装配元数据，供 Settings UI 无损保注释双向读写且零脚本执行静态审计；④ 用户文件栈收敛为 **Markdown（`agents/*.md`）+ JSONC（`octoii.jsonc`）+ TS（`plugins/*.ts`）** |
| **插件发现方式** | **`plugins/` 目录自动发现（OpenCode 方式）** + **无重型包管理器（Rex 哲学）** | 摒弃 Rex 单入口 `init.lua` 互相拼接 `dofile` 的脆弱模式：一插件一文件/目录天然契合 Agent 协作、精确 Diff 审批与删目录即卸载；同时不造中心化插件市场、零自动 `npm install` |
| **交互与组合心智** | **融合 Rex 工作台精华 + OpenCode 生命周期模型** | Rex 的 `Command` 一处注册多处打通、`>` Key Chords、动态交互 Picker、Sidecar/状态条、`octoii do` + `--skill` 与 OpenCode 的 `before`/`on` 生命周期规则在「3 原语」下彻底合二为一 |

---

## 2. 三大不可约正交原语规格

### 2.1 原语一：`Command`（`CommandRegistry` — 唯一能力总线）

全系统所有可执行能力均注册为统一 `CommandDescriptor`：

```rust
pub struct CommandDescriptor {
    /// 规范命名空间标识：<provider>.<name>
    /// 例：proc.spawn / pane.split / workspace-kit.jump-proc / mcp.github.list-prs
    pub id: CommandId,
    pub title: String,
    pub category: Option<String>,
    pub source: CommandSource,        // Builtin | Plugin(PluginId) | Mcp(McpServerId)
    pub callers: CallerMask,          // HUMAN | AGENT | SYSTEM（默认最小集合）
    pub required_caps: CapabilitySet, // 过唯一 Gate 校验
    pub input_schema: JsonSchema,
    pub output_schema: JsonSchema,
}
```

**一次注册、四向自动投影（彻底消除 4 套平行分发器）**：

| 消费面 | 投影规则 | 组合红利 |
| --- | --- | --- |
| **Command Palette（`⇧⌘P`）** | 自动列出 `callers.contains(HUMAN)` 的全部 Command | 插件与 MCP 命令零样板自动进入面板 |
| **快捷键 / Key Chords** | `octoii.jsonc` `shortcuts` 指向任意 `CommandId` + 可选 `args` | 快捷键可直接绑定内置命令、插件命令甚至外部 MCP 工具 |
| **CLI（`octoii do <cmd> [json]`）** | 直接调用任意允许 `HUMAN` / `SYSTEM` 的 Command，全量 `--json` 输出 | 与 `--skill` 共同构成外部 Agent（Claude Code / Codex / OpenCode）的标准驾驶平面 |
| **Agent CodeMode（`ToolGateway`）** | 自动将 `callers.contains(AGENT)` 的 Command 投影为 `tools.<ns>.<name>` | 内置、TS 插件与 MCP 工具在 CodeMode 内语法与权限模型 100% 统一 |

**防提权铁律（Confused Deputy 防护）**：
- 任何 Command 执行均经过唯一 `Gate`；
- 当主体 A（如低权限 Agent）调用主体 B（如高权限插件或 MCP）的 Command，或插件内调用 `ctx.call(cmd, args)` 时，有效权限严格取 **`caller_claims ∩ provider_approved_caps`** 交集，严禁借高权限插件绕过 `Gate`。

### 2.2 原语二：`Rule`（`RuleBus` — 唯一风控与事件/定时总线）

全系统所有拦截策略、事件回调与代码级定时任务收敛为 **2 种极简规则**：

#### 1. `before(pattern, fn)` — 同步前置拦截（Fail-Closed，单调收紧）
- **匹配范围**：支持精确 `CommandId` 或通配模式（如 `"proc.spawn"`、`"*.read"`、`"mcp.github.*"`、`"session.compact"`），同时拦截来自 Builtin、CodeMode、插件与 MCP 的任意匹配调用；
- **执行时机**：在 `Gate` 基础鉴权通过之后、Command 实际执行之前，按确定性顺序（全局规则 → 仓库获批规则，同级按 `plugin_id` 字典序）串行求值；
- **单调安全律**：
  - 仅允许返回 `{ allow: true, patch? }`、`{ requireApproval: string }` 或 `{ deny: string }`；
  - 严禁放行已被 `Gate` 或前序规则拒绝的调用；
  - `patch` 仅允许写入目标 Command 显式声明的**白名单可收紧字段**（例如 `proc.spawn` 收紧 `budget`/`access_mode` 或追加非敏感 `env`、`session.compact` 注入有界 ≤ `8 KiB` 且经凭据扫描的 `extraContext`），绝不可提权或篡改目标 `workspace`；
  - **Fail-Closed**：规则抛异常、超步数（`20,000 steps`）或超内存（`8 MiB`）一律视为拒绝并上报结构化诊断（仅 `session.compact` 类非安全管道可声明 `fail_open: true` 回退默认摘要）。

#### 2. `on(trigger, opts?, fn)` — 异步事件与时钟触发（隔离工作池，Fail-Open）
- **统一事件与时钟触发器语法**：
  - 系统事件：`"proc.done"`、`"proc.blocked"`、`"session.idle"`、`"command.after:<pattern>"`、`"webhook:<signer>"`；
  - 时钟事件（复用 RFC-0008 §4.3 事务型 `Alarm → Outbox → ReadyDelivery` 与 24x7 VPS 托管）：
    - `"cron:0 9 * * 1-5"`（配 `{ tz, misfire, overlap, host? }`）
    - `"interval:5m"`（最小间隔地板 ≥ 60s）
    - `"once:2026-12-10T09:00:00+08:00"`
- **执行与隔离**：全部异步投递到 RFC-0011 §5.3 的专用 QuickJS OS 线程工作池执行（`100,000 steps` / `16 MiB`），绝不阻塞主 Tokio 与 `L1`–`L5` 锁；异常仅记录插件错误诊断，绝不拖垮 daemon 或其他会话；0-Token 预检默认静默，仅显式调用 `notify` / `ui.pane` / `proc.spawn` 时产生外部可见效果。

### 2.3 原语三：`Surface`（`SceneRouter` — 唯一 `octara.scene/1` × 3 槽位）

彻底取消平行的 Picker / View / Badge 三套协议，统一收口为 **`octara.scene/1` 声明式载荷 + 3 个挂载槽位**：

| 槽位（Slot） | 语义与能力门 | 对应场景 | 安全与体验护栏 |
| --- | --- | --- | --- |
| **`overlay`** | 瞬态交互浮层（`ui:overlay`），可同步等待并返回用户选择/输入结果 | 动态 Picker（分支/PR/Session 选择）、轻表单；TS SDK 提供 `ctx.ui.pick(...)` 语法糖 | **仅允许在人类触发的 `Command` 执行上下文中调用**；后台 `on` / `before` 规则或无人值守 Agent 调用直接拒绝，杜绝后台乱弹窗 |
| **`pane`** | 持久化结构化面板（`ui:pane`） | 原生 Sidecar（改动文件、任务清单、PR 列表、巡检报告，原生超越 `rex-sidecar`） | 载荷纯声明式、零宿主机命令直绑、按插件 ID 命名空间隔离与有界大小限制 |
| **`strip`** | 常驻微状态胶囊（`ui:strip`） | 轻量状态条（进程健康、活跃子 Agent、用量指示，原生超越 `rex-crab-pond`） | 单胶囊文本 ≤ `48` 字符、每插件最多 `2` 枚、遵循主题语义色（`neutral`/`accent`/`warning`/`danger`），不破坏极简美学 |

---

## 3. 极薄静态装配表（`octoii.jsonc`、JSON Schema 与无损保注释写回）

### 3.1 「只做装配，不做编程」的 4 键设计

基础用户偏好（外观、默认模型、预算、生物识别、Host Mesh、对话随口建的日常提醒、Secrets）继续留在 **Siphon `StateStore`**（跨设备 E2EE 同步）。`octoii.jsonc` 仅保留 **4 个纯装配顶层键**（通常 20–40 行）：

```jsonc
{
  "$schema": "./schemas/octoii.schema.json",
  "version": 1,

  // 1. 插件启停与传参（自动发现 plugins/*.ts，支持 "-id" 禁用）
  "plugins": [
    "workspace-kit",
    { "id": "nightly-audit", "options": { "branch": "main" } },
    "-builtin.verbose-audit"
  ],

  // 2. 外部 MCP 服务声明（自动投影为 mcp.<name>.<tool> 命令；凭据仅允许 secret-ref）
  "mcp": {
    "github": {
      "transport": "stdio",
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-github"],
      "env": { "GITHUB_PERSONAL_ACCESS_TOKEN": "secret-ref:github_pat" },
      "sandbox": { "network": true, "workspace_access": "none" },
      "enabled": true
    }
  },

  // 3. 快捷键与 Rex 风格 Key Chords（指向任意内置 / 插件 / MCP CommandId，null 表示解绑）
  "shortcuts": [
    { "chord": "mod+alt+s", "cmd": "chrome.sidebar" },
    { "chord": "ctrl+space>v", "cmd": "pane.split", "args": { "direction": "right" } },
    { "chord": "ctrl+space>p", "cmd": "workspace-kit.jump-proc" },
    { "chord": "ctrl+space>g", "cmd": "mcp.github.list-prs", "args": { "state": "open" } },
    { "chord": "mod+w", "cmd": null }
  ],

  // 4. 权限与预算上限（仓库级配置仅允许严格单调收紧）
  "policy": {
    "max_access_mode": "auto",
    "max_concurrent_children": 6
  }
}
```

### 3.2 加载优先级与仓库级安全护栏

合并顺序：**内置默认值** → **`~/.octoii/octoii.jsonc`**（全局）→ **`<workspace>/.octoii/octoii.jsonc`**（受限仓库覆写）：

| 配置键 | 用户全局 `octoii.jsonc` | 仓库级 `.octoii/octoii.jsonc` |
| --- | --- | --- |
| `plugins` | 启用 / `"-id"` 禁用 / 传 `options` | 允许 `"-id"` 禁用全局插件；声明仓库插件仅作发现，**绝不自动激活，必须经人类精确 Diff + 能力清单审批签名** |
| `mcp` | 允许（首次启用需人类确认） | **禁止静默拉起**，标为 `PendingApproval`，用户审批具体命令与 `PathPolicy` 后方可启用 |
| `shortcuts` | 完全允许（含 `null` 解绑） | 仅作用于该 Workspace，仅限绑定已获批 `CommandId`，禁止劫持全局系统安全键 |
| `policy` | 设定用户上限 | **严格单调收紧（`min`）**，任何试图提权的配置直接报错拒绝 |
| 明文密钥 | **全层禁止** | **全层禁止**（仅允许 `"secret-ref:<key>"`，解析期扫描疑似明文密钥立即报错） |

- 所有结构启用 `#[serde(deny_unknown_fields)]`；`octoii-protocol::config::ShortcutChord` 校验单键与最多 3 段 `>` 前缀序列并检测前缀冲突；
- 硬上限集中于 `octoii-protocol::config`：`MAX_CONFIG_BYTES = 256 KiB`、`MAX_SHORTCUTS = 128`、`MAX_PLUGINS = 32`、`MAX_MCP_SERVERS = 32`。

### 3.3 无损保注释双向读写（`octoii-protocol::jsonc`）

面向未来 Octara `0.8+` Native-First Settings UI，在 `octoii-protocol::jsonc` 提供纯 Rust 轻量 JSONC 引擎：
1. **读路径（`parse_jsonc<T>`）**：单遍词法扫描剥离 `//`、`/* ... */` 与尾逗号，保留行号映射用于精确诊断；
2. **写路径（`patch_jsonc(src, pointer, value)`）**：按词法 token 字节区间 `Range<usize>` 原地替换目标值（或沿最近祖先缩进插入新键），100% 保留用户注释与格式；写盘严格 `tempfile + fsync + atomic rename` 且写前全量校验（Check-then-Swap）。

---

## 4. TypeScript 沙箱插件契约（`plugins/*.ts` & `octoii-plugin.d.ts`）

### 4.1 自动发现与零逃逸模块加载
- **路径**：`~/.octoii/plugins/<name>.ts`（或 `<name>/index.ts`）与 `<workspace>/.octoii/plugins/<name>.ts`（或 `<name>/index.ts`）；
- **自动类型定义**：刷新 `~/.octoii/octoii-plugin.d.ts`，依据当前 `CommandRegistry` ∩ `meta.caps` 自动投影 `ctx.call(...)` 的强类型重载，无需手写维护几十个静态胶水 API；
- **硬边界**：仅允许同一插件根目录内相对路径 `import "./helper.ts"`（禁 `..`、禁裸包名、禁 URL），经 `octoii-sandbox::fs::read_regular_bounded` 读取并过 `swc_ts_fast_strip`；配额：单文件 ≤ `64 KiB`、单插件总源码 ≤ `256 KiB`、最多 `32` 模块、导入深度 ≤ `8`。

### 4.2 极简 3 动词插件 API（`cmd` · `before` · `on`）

```ts
export interface PluginMeta {
  readonly id: string; // [a-z0-9][a-z0-9-]{0,47}
  readonly description?: string;
  readonly caps?: readonly PluginCapability[]; // 默认 []（纯计算）
}

export type PluginCapability =
  | "notify"
  | "ui:overlay"    // 仅人类触发 Command 上下文可用
  | "ui:pane"       // 声明式 octara.scene/1 Sidecar 面板
  | "ui:strip"      // 限长状态胶囊
  | "memory:read"
  | "memory:write"
  | "proc:read"
  | "proc:spawn"
  | "browser:read";

export interface PluginApp {
  readonly pluginId: string;
  readonly scope: "user" | "workspace";
  readonly options: Readonly<Record<string, unknown>>;

  /** 原语 1：注册 Command（命名空间自动加 `<pluginId>.`） */
  cmd<I = unknown, O = unknown>(
    name: string,
    spec: CommandSpec<I, O>,
    run: (ctx: CommandCtx, input: I) => O | Promise<O>
  ): void;

  /** 原语 2A：同步前置风控/单调收紧拦截（支持通配 pattern） */
  before(
    pattern: string,
    fn: (call: BeforeCall) => BeforeDecision | Promise<BeforeDecision>
  ): void;

  /** 原语 2B：异步事件与定时触发（系统事件 / cron: / interval: / once:） */
  on(
    trigger: string,
    optsOrFn: TriggerOptions | ((ctx: EventCtx, payload: unknown) => void | Promise<void>),
    fn?: (ctx: EventCtx, payload: unknown) => void | Promise<void>
  ): void;
}
```

**完整插件示例（一个 25 行文件同时覆盖动态 Picker 命令、全仓 `.env` 风控、状态胶囊与 0-Token 定时巡检）**：

```ts
/// <reference path="../octoii-plugin.d.ts" />

export const meta: PluginMeta = {
  id: "workspace-kit",
  description: "Interactive proc jumper, .env read guard, live status strip, and morning check",
  caps: ["proc:read", "notify", "ui:overlay", "ui:pane", "ui:strip"],
};

export default (app: PluginApp) => {
  // 1. Command：一处注册 -> ⇧⌘P / Key Chord / `octoii do workspace-kit.jump-proc`
  app.cmd("jump-proc", { title: "Jump to Active Proc", callers: ["human"] }, async (ctx) => {
    const procs = await ctx.call("proc.list", { activeOnly: true });
    const picked = await ctx.ui.pick("Active Procs", procs.map((p) => ({ id: p.handle, title: p.handle, detail: p.state })));
    if (picked) await ctx.call("window.open", { target: picked.id });
  });

  // 2. Rule (before)：一条规则通拦 Builtin / Plugin / MCP 全部读敏感文件调用
  app.before("*.read", (call) => {
    const p = String(call.args?.path ?? "");
    return p.endsWith(".env") || p.includes("/.env.")
      ? { deny: "Policy: .env secrets belong in Volume::Secrets" }
      : { allow: true };
  });

  // 3. Rule (on · 事件 + 定时共用同一动词)
  app.on("proc.done", async (ctx, ev: ProcDoneEvent) => {
    await ctx.ui.strip("last-proc", {
      text: `${ev.handle}: ${ev.exitCode === 0 ? "ok" : "failed"}`,
      tone: ev.exitCode === 0 ? "neutral" : "warning",
    });
    if (ev.exitCode !== 0 && ev.exitCode !== null) {
      await ctx.call("notify.send", { title: `Proc failed (${ev.handle})`, body: ev.summary.slice(0, 160) });
    }
  });

  app.on("cron:0 9 * * 1-5", { tz: "Asia/Shanghai", misfire: "coalesce_once", overlap: "skip_if_running" }, async (ctx) => {
    const failed = (await ctx.call("proc.list", {})).filter((p) => p.state === "failed");
    if (failed.length > 0) {
      await ctx.ui.pane("nightly-failures", { title: "Nightly Failures", summary: `${failed.length} failed procs` });
    }
  });
};
```

### 4.3 执行预算与安全语义总表

| 入口 | 步数 / 内存上限 | 异常 / 超预算行为 | 单调安全硬约束 |
| --- | --- | --- | --- |
| `cmd`（人类触发） | `50,000 steps` / `16 MiB` | 返回结构化错误 | 唯一允许调 `ctx.ui.overlay` / `ctx.ui.pick` 的上下文 |
| `cmd`（Agent 触发） | `50,000 steps` / `16 MiB` | 返回工具错误（结果 ≤ `20 KiB`） | 权限取 `caller_claims ∩ plugin_caps` 交集，禁止 `ui:overlay` |
| `before` | `20,000 steps` / `8 MiB` | **Fail-Closed**（拒绝调用并报诊断） | 仅允许 `allow` → `requireApproval` → `deny` 单向收紧；`patch` 仅限白名单字段 |
| `on`（事件 & 时钟） | `100,000 steps` / `16 MiB` | Fail-Open（记录插件错误诊断） | 隔离 OS 线程工作池运行，所有副作用经 `ctx.call` 过 `Gate`，禁止 `ui:overlay` |
| Agent CodeMode（`execute`） | `100,000 steps` / `16 MiB` / `32 calls` | 返回结构化错误 | 复用同一 `CommandRegistry` 投影出的 `tools.*` |

---

## 5. 安全围栏、精确 Diff 审批、QuickJS-ng 升级与 Layer 3 隔离 MCP

### 5.1 安全模型三方对比

| 风险面 | OpenCode（Bun + TS） | Rex（Lua 5.1） | Octoii（本 RFC） |
| --- | --- | --- | --- |
| **外部运行时 / 供应链** | 依赖 Bun + 自动 `npm install` | 内嵌 Lua 5.1，无包管理器 | 纯 Rust + 内嵌 QuickJS-ng，零外部运行时、零自动 npm |
| **插件 OS 权限** | 直接传入 `$`（完整宿主机 shell） | `rex.exec` 可起 `bash -c` | 零裸 shell/FS/网络；仅经 `CommandRegistry ∩ caps` 受控调用 |
| **仓库级投毒防护** | `.opencode/plugins/` 可直接运行 | 仅全局 `init.lua` | 仓库 `.octoii/plugins/` 与 `.octoii/octoii.jsonc` `mcp` 默认锁定，须人类精确 Diff + 能力清单 Ed25519 签名批准 |
| **死循环 / 内存炸弹** | 阻塞或拖垮宿主 Bun | 无步数硬上限 | 隔离 OS 线程工作池 + 确定性步数/内存配额 + 引用计数饱和保护 |

### 5.2 精确 Diff 审批与 Check-then-Swap 持久化
1. **`ApprovedPluginRecord`**（经 RFC-0011 §4.1.2 `RecordEnvelope` 落盘至 `StateStore`）绑定：`plugin_id`、`scope`、完整模块树规范 BLAKE3 摘要 `source_digest: [u8; 32]`、获批 `caps` 集合与 `ApprovalReceipt`；单字节改动或扩权立即失效转 `PendingApproval`。
2. **Agent 自主维护**：通过内置命令 `config.patch` 与 `plugin.edit` 发起修改——先干跑校验再生成带红绿 Diff 与能力变更的 `ApprovalTicket`，人类确认后原子切换并经 `ObserveConfigEvents` 广播。
3. **热重载（Check-then-Swap）**：`octoii config check` / `reload` 校验失败时保留 Last-Known-Good 活跃快照并推送非阻断诊断。

### 5.3 QuickJS-ng 引擎安全升级规格（Phase E1）
将 `crates/octoii-script/vendor/quickjs-ng` 从 `v0.18.0` 升级至 `v0.19.0+`（若实施时尚未发版则锁定更新至含全套修复的 `master@6ec23107+`，在 `vendor/quickjs-ng/README.md` 记录精确 tag/SHA）：
- 纳入高危 UAF 修复（`Map/Set.clear`、`FinalizationRegistry.unregister`、Generator prologue、ES Module pending TLA / 解析失败）；
- 阻止 `CallSite.getFunction()` 泄露内部宿主函数；
- 纳入对象属性（`2^26 - 1`）与闭包变量上限、全量抗 HashDoS Keyed Hash（字符串/Shape/Map/Set/RegExp/`JSON.parse`）与热路径优化；
- **强制在 `crates/octoii-script/build.rs` 开启 `#1956` 引用计数饱和保护编译宏**；
- 全量回归 `engine.c` 确定性 `seed` + `HostClock` 回放测试。

### 5.4 Layer 3：重型外部生态扩展（MCP Servers 与隔离 `Proc`）
- 在 `octoii.jsonc` `mcp` 节点声明 `stdio` 或 `streamable_http` 服务；
- **凭据红线**：`env`/`headers` 仅允许 `"secret-ref:<key>"`，启动/发请求瞬间由 daemon 从 `Volume::Secrets`/`CredentialStore` 注入（`ZeroizeOnDrop`）；
- **强制沙箱隔离**：本地 `stdio` MCP 强制经 `octoii-sandbox` 启动（`env_clear` + 白名单 env + 默认 `workspace_access: "none"` 与 `network: false` + 进程组退出回收）；
- **自动投影进 `CommandRegistry`**：MCP 服务发现的全部工具自动以 `mcp.<server>.<tool>` 注册为标准 `Command`，天然获得快捷键绑定、Command Palette、`octoii do`、CodeMode、`before` 规则拦截与 `on` 定时调用能力。

---

## 6. 与 RFC-0011 四层 DAG 及未来 Octara 0.8+ Native-First UI 的契约衔接

完全遵守 [RFC-0011 §2](0011-non-ui-architecture-overhaul.md#L125-L189) 四层单向依赖 DAG：

| Crate | 层级 | 本 RFC 新增 / 收口职责 | 严守边界 |
| --- | :-: | --- | --- |
| `octoii-protocol` | L0 | `command`（`CommandDescriptor` / `CommandId` / `CallerMask`）、`rule`（`RulePattern` / `BeforeDecision` / `TriggerSpec`）、`surface`（`SurfaceSlot` / `ScenePacket`）、`config`（4 键 `OctoiiConfig` + Key Chord + JSON Schema）、`jsonc`（无损扫描与保注释 `patch_jsonc`）、`plugin`（`PluginMeta` / `PluginCapability` / `ConfigDiagnostic`） | 纯叶 crate：零 I/O、零 `tokio`、零 `octoii-script`、全平台无条件编译 |
| `octoii-script` | L0 | 升级 QuickJS-ng + 引用计数饱和宏；纯 `ModuleLoader` 多文件相对导入与 `cmd`/`before`/`on` 注册求值原语 | 纯 VM 叶 crate：零 `octoii-core`、零 `rustix`、零直接 FS 访问 |
| `octoii-daemon::automation` | L2 | 唯一 `CommandRegistry`、唯一 `RuleBus`（含 `before` 管道与 `on` 事务闹钟/事件分发）、唯一 `SceneRouter`、`ConfigLoader`、`PluginHost`（专用 QuickJS 线程工作池）、`ApprovedPluginRecord`、`octoii-plugin.d.ts` & `octoii.schema.json` 自动生成 | 绝不持锁跨 QuickJS 或磁盘 I/O；遵守 RFC-0011 `L1`–`L6` 锁序 |
| `octoii-host` | L2 | 经 `octoii-client` 订阅 `ObserveConfigEvents` / `ObserveSurfaces` 并暴露 `RunCommand` / `PatchConfig` / `ApprovePlugin` | 零 `octoii-script`、零 `octara*`、零 CLI 子进程轮询 |
| `octoii-cli` | L3 | `octoii do <cmd> [json]`、`octoii config check/get/set/schema/reload`、`octoii plugin list/check/approve/disable`（全量 `--json` + `--skill`） | 零 `octoii-daemon`、零 `octoii-script` |
| **未来 Octara 0.8+ Native-First UI** | L2/L3 | 消费 `octoii.schema.json` + `PatchConfig` 渲染原生 Settings；消费 `SceneRouter` 三槽位渲染原生 `overlay` Picker、`pane` Sidecar 与 `strip` 状态胶囊 | 双向改 `octoii.jsonc` 100% 保留用户注释 |

**收口后的 `octoii/v1` 控制面 RPC**：
- `ListCommands` / `RunCommand { id, args, window_id? }`
- `GetConfig` / `PatchConfig { scope, pointer, value }` / `CheckConfig` / `ReloadConfig`
- `ListPlugins` / `ApprovePlugin { plugin_id, source_digest, caps }` / `TogglePlugin { plugin_id, enabled }`
- `ObserveConfigEvents` / `RespondOverlay { overlay_id, result }`

---

## 7. 四阶段实施路线（Phase E1 – E4）与验收门禁

本 RFC 在 **RFC-0011 Wave 1–6 完成之后**按 4 个独立可编译、全绿提交的阶段推进：

### Phase E1：QuickJS-ng 引擎安全升级
- 升级 `crates/octoii-script/vendor/quickjs-ng` 至 `v0.19.0+`（或 `master@6ec23107+`），开启 `#1956` 引用计数饱和宏，补齐 UAF / HashDoS / 确定性步数回归测试；
- **门禁**：`cargo test -p octoii-script --all-features` 与 `cargo clippy -p octoii-script --all-targets -- -D warnings` 全绿。

### Phase E2：三原语协议类型 + 极薄 `octoii.jsonc` + 无损 Patcher（物理清退 `init.ts`）
- 在 `octoii-protocol` 落地 `command` / `rule` / `surface` / `config`（4 键 + Key Chord 冲突校验 + `octoii.schema.json`）/ `jsonc`（无损保注释 `patch_jsonc`）；
- 在 `octoii-daemon::automation` 落地全局 + 受限仓库合并、明文凭据扫描与 `GetConfig`/`PatchConfig`/`CheckConfig`/`ReloadConfig`；
- **物理删除**旧 `scripts/init.ts`、`config.d.ts` 与全部旧注册测试。
- **门禁**：JSONC 保注释 patch 往返测试、Key Chord 冲突校验、恶意仓库提权/明文密钥拒绝黄金测试与 `tools/check_layers.py --slice3-exit` 全绿。

### Phase E3：`CommandRegistry` + `RuleBus` + `SceneRouter` + `plugins/*.ts` 闭环
- 落地唯一 `CommandRegistry`（统一 Builtin + Plugin 命令与四向投影）、`RuleBus`（`before` 单调拦截 + `on` 事件/时钟触发）、`SceneRouter`（`overlay` / `pane` / `strip` 三槽位）；
- 落地 `plugins/*.ts` 自动发现、`octoii-plugin.d.ts` 自动生成、`ApprovedPluginRecord` 精确 Diff/能力审批、Agent `config.patch`/`plugin.edit` 审批流与 `octoii do`。
- **门禁**：安全黄金用例 100% 通过：① 未审批仓库插件 0 执行；② 源码改 1 字节或扩权即失效重审；③ `before` 异常 fail-closed 且无法绕过 `Gate` 提权；④ 后台 `on`/`before` 调用 `ui:overlay` 被拒；⑤ 低权限 Agent 调用高权限插件命令被权限交集拦截；⑥ 100k-step 死循环插件确定性中止且并发 RPC p99 < 50ms。

### Phase E4：Layer 3 隔离 MCP 自动投影至 `CommandRegistry` + CLI & 文档收尾
- 落地 `octoii.jsonc` `mcp` 声明、仓库 `PendingApproval` 拦截、`secret-ref:<key>` 解析与本地 `stdio` MCP 强制走 `octoii-sandbox`，并自动投影为 `mcp.<server>.<tool>` 进入 `CommandRegistry`（验证快捷键 / `octoii do` / `before` / `on` / CodeMode 全链路打通）；
- 补齐 `octoii do` / `octoii config` / `octoii plugin` CLI 与 `--skill`，同步更新 `docs/ARCHITECTURE.md`、`docs/TOOLS.md` 与 `docs/rfcs/0008-memory-mesh-mobile-and-extensibility.md`；
- **终态全量门禁**：`cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked`、`cargo test --workspace --all-features`、`python3 tools/check_layers.py --slice3-exit`、iOS 与 Linux 交叉编译全部通过。
