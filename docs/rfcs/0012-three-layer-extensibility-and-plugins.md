# RFC-0012：三层配置、沙箱插件与扩展体系规格（JSONC + TS QuickJS-ng Hooks + MCP/Proc）

- **状态**：Approved（紧接 RFC-0011 非 UI 底座重构后按 Phase E1–E4 推进，严格执行「零兼容、零遗留、零垫片」铁律）
- **日期**：2026-12-08
- **前置基线**：[RFC-0011](0011-non-ui-architecture-overhaul.md)（依赖其 `octoii-protocol`、`octoii-script` 纯叶节点与 `octoii-daemon::automation` 隔离工作池）
- **取代范围**：彻底取代 [RFC-0008 §4.1–§4.2](0008-memory-mesh-mobile-and-extensibility.md) 中的 `scripts/init.ts` 脚本式静态配置注册方案
- **关联文档**：[ARCHITECTURE.md](../ARCHITECTURE.md) · [TOOLS.md](../TOOLS.md) · [RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0005](0005-architecture-simplification-and-unification.md) · [RFC-0008](0008-memory-mesh-mobile-and-extensibility.md) · [RFC-0011](0011-non-ui-architecture-overhaul.md)

---

## 0. 铁律：零兼容、零遗留、零垫片

Octoii 处于 `0.0.1` 架构定型期。本 RFC 严格继承 [RFC-0005 §0](0005-architecture-simplification-and-unification.md) 与 [RFC-0011 §0](0011-non-ui-architecture-overhaul.md)，一次性确立未来 3–5 年的统一配置、插件与扩展底座。

**严格执行以下三条铁律（重复强调三遍，不得打任何折扣）：**

1. **零兼容、零遗留、零垫片**：严禁为旧 `scripts/init.ts`（`octoii.config.shortcut` / `picker` / `schedule` 注册 API）保留任何过渡桥接层、兼容别名或双轨加载逻辑。
2. **零兼容、零遗留、零垫片**：Phase E2 落地时直接物理删除 `scripts/init.ts` 加载路径、旧 `config.d.ts` 与相关死测试，全仓一次性切换为「`octoii.jsonc` 静态配置 + `plugins/*.ts` 生命周期插件 + MCP/Proc 扩展」三层唯一真源。
3. **零兼容、零遗留、零垫片**：严禁引入 Bun / Node 外部运行时、严禁自动 `npm install`、严禁向插件暴露无沙箱宿主机 shell（如 `$`）；所有编程扩展必须 100% 守住 Octoii 的确定性 QuickJS-ng 沙箱、能力最小授权、`Gate` 围栏与人类精确 diff 审批红线。

---

## 1. 背景、技术选型结论与三层架构总览

### 1.1 为什么重构现有 `init.ts` 体系

在 RFC-0008 阶段，Octoii 用 `scripts/init.ts`（`octoii.config.shortcut / picker / schedule`）打通了第一版脚本化配置，但长期演进暴露了三处根本局限：

1. **纯静态数据被迫走脚本执行**：快捷键、Picker、MCP 清单、插件启停开关明明是声明式数据，却要写 `await octoii.config.shortcut(...)` 跑一遍 JS 才能生效，导致未来的原生 Settings UI 无法可靠地做双向可视化读写；
2. **编程扩展能力太窄**：缺少类似 OpenCode 的事件驱动生命周期 Hooks（如工具执行前拦截/审计、进程完成回调、会话压缩前注入上下文、自定义轻工具），用户与 Agent 很难写出真正高价值的自动化插件；
3. **脚本引擎安全水位需持续拉齐**：`vendor/quickjs-ng` 当前停在 `v0.18.0`，而上游 `master` 后续已落地多处高危 UAF 修复、全量抗 HashDoS 密钥化哈希与引用计数饱和保护，值得同步纳入。

### 1.2 关键技术选型论证

#### 为什么是 TypeScript（QuickJS-ng）而不是 Lua / Luau？
- **Agent CodeMode 场景（决定性因素）**：Octoii 的 `ToolGateway`（`execute` 工具）由 LLM 现场编写异步并发脚本编排 `tools.*`。现代 LLM 在 JS/TS 上的生成准确率、`async/await` + `Promise.all` 并发、JSON/解构/正则与数组变换能力**断层领先 Lua**（Lua 的 1-based 索引、`nil` 截断数组、无内置 JSON/Promise 与协程手搓并发会显著拉低模型一次成功率）。
- **人类开发者与 IDE 生态**：自动生成 `.d.ts` 在所有主流编辑器零插件提供强类型补全，开发者心智成本最低。
- **引擎复用与隔离**：复用并升级已验证的确定性步数/内存配额沙箱 `engine.c`；按 RFC-0011 Wave 2，`octoii-script` 已彻底隔离在 `octoii-daemon` 内部，不再拖累 CLI 与桌面端。

#### 为什么静态配置选极薄 JSONC 而不是 TOML 或“把一切塞进脚本”？
- **「一刀切」边界原则**：绝不把行为、工作流或复杂定时逻辑硬塞进 JSON（避免“JSON 编程”与两头割裂），也不像传统 `init.lua` 把所有开关与外部依赖全埋进代码（导致 Settings UI 无法双向读写、陌生仓库必须跑代码才能审计）：
  - **基础偏好与运行状态**（外观、默认模型、预算、生物识别、Host Mesh、对话随口建的日程）→ 归 **`StateStore`（Siphon 加密卷，跨设备 E2EE 同步）**；
  - **极薄 `octoii.jsonc`（仅 4 项纯装配元数据）**→ 只放 **`plugins`（启停/参数）**、**`mcp`（服务声明）**、**`shortcuts`（按键覆写/键序列）**、**`policy`（权限上限）**；
  - **一切动作、工作流、Picker、代码定时任务、事件 Hook、Sidecar 面板** → 全部用 **TS 代码写在 `plugins/*.ts`**。
- **`$schema` 零插件全编辑器补全**：VS Code / Zed / Cursor / JetBrains 原生识别 `"$schema"`，提供枚举补全、悬停文档和错误红线（TOML 依赖第三方插件与非标准注释）；
- **深层嵌套与协议 100% 同构**：`plugins` / `mcp` / `shortcuts` / `policy` 与 `serde_json` / MCP / QuickJS / JSON Schema 完全同构，LLM 改写准确率接近 100%；
- **用户侧极简三文件栈**：长提示词/人设走 **Markdown（`agents/*.md`）**，极薄装配清单走 **JSONC（`octoii.jsonc`）**，一切动态逻辑走 **TypeScript（`plugins/*.ts`）**，不再引入第四种语法。

#### 融合 OpenCode 与 Rex 之所长，拒绝两者之短板
- **吸收 OpenCode**：① 极薄声明式配置（`octoii.jsonc` + `$schema` + `"-id"` 禁用语法）与动态插件分层；② **`plugins/*.ts` 零构建自动发现**（一插件一文件，告别 Rex 社区脚本互相拼接 `init.lua` 的混乱，且天然契合 Agent 协作与单插件 Diff 审批）；③ 清晰的 `export default (ctx) => Hooks` 生命周期钩子模型。
- **吸收 Rex（Superlogical）5 项工作台精华**：① **`actions` 一处注册、四处打通**（对标 `rex.action` + `rex do`：自动进 Command Palette、`shortcuts` 绑定目标、Picker 与 CLI `octoii do <action>`）；② **Key Chords 前缀键序列与参数化绑定**（对标 `rex.bind("ctrl+q>v", ..., { ... })`）；③ **动态交互式 Picker**（对标 `rex.ui.pick`）；④ **原生级 Sidecar 与状态徽标**（用 `octara.scene/1` + `status:badge` 原生超越 `rex-sidecar` / `rex-crab-pond`）；⑤ **无重型插件市场的克制哲学 + 全量 `--json` CLI / `--skill` 自举平面**。
- **坚决拒绝**：① 绝不嵌入 Bun/Node 运行时；② 绝不自动 `npm install` 任意供应链代码；③ 绝不向插件暴露无沙箱宿主机 shell（如 OpenCode 的 `$` 或 Rex 的 `rex.exec("bash -c ...")`）——所有插件运行在 QuickJS-ng 确定性沙箱内，按 `PluginCapability` 最小授权并经人类精确 Diff 审批。

### 1.3 三层统一扩展架构总图

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ Layer 1 · 极薄声明装配与同步状态（零脚本执行 · Settings UI 双向读写 · 静态审计）│
│   ├── ~/.octoii/octoii.jsonc        极薄装配表（仅 plugins/mcp/shortcuts/policy）│
│   ├── <repo>/.octoii/octoii.jsonc   仓库级受限覆写（只降不升权限，防静默提权） │
│   ├── ~/.octoii/agents/*.md         声明式 Agent 角色人设（Markdown+YAML）    │
│   └── Siphon StateStore             跨设备 E2EE 同步偏好、密钥与日常动态日程  │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 2 · 确定性沙箱编程扩展 & Agent CodeMode（TS + QuickJS-ng + SWC Strip） │
│   ├── Agent CodeMode (ToolGateway)  LLM 单轮异步编排 tools.* & tools.plugin.*│
│   ├── ~/.octoii/plugins/*.ts        用户级沙箱插件（actions / 动态 pickers / │
│   │                                 schedules / Hooks / tools / Sidecar views│
│   │                                 与 status badges，零 npm 零构建自动发现）│
│   └── <repo>/.octoii/plugins/*.ts   仓库级插件（默认锁定禁用，须人类审查精确  │
│                                     Diff + 能力清单并签名批准后方可激活）     │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 3 · 重型外部生态扩展（独立进程 · 强 OS 沙箱隔离 · 任意语言/第三方 SDK） │
│   ├── MCP Servers                   在 octoii.jsonc 声明（stdio / HTTP），    │
│   │                                 凭据仅用 secret-ref，本地进程强制走       │
│   │                                 octoii-sandbox 隔离启动                   │
│   └── Isolated Procs                复杂构建/外部 SDK/长驻工具以受控 Proc 运行│
└──────────────────────────────────────────────────────────────────────────────┘
```

---

## 2. Layer 1 · 极薄静态装配配置（`octoii.jsonc`、JSON Schema 与保注释双向读写）

### 2.1 文件位置、加载优先级与仓库安全边界

按从低到高顺序合并（后者覆盖前者，但仓库级受严格白名单与「只降不升」单调约束）：

1. **内置安全默认值**（硬编码于 `octoii-protocol::config::OctoiiConfig::default()`）
2. **用户全局配置**：`~/.octoii/octoii.jsonc`（同时自动生成 `~/.octoii/schemas/octoii.schema.json`）
3. **仓库级配置**：`<workspace>/.octoii/octoii.jsonc`（**受限子集**）

**仓库级 `.octoii/octoii.jsonc` 安全护栏（铁律）**：

| 配置项 | 用户全局 `octoii.jsonc` | 仓库级 `.octoii/octoii.jsonc` |
| --- | --- | --- |
| `plugins` 启停与 `options` | 允许启用/禁用（`"-id"`）与传参 | 允许禁用全局插件（`"-id"`）；**声明启用仓库插件时，仅做发现标记，绝不自动激活，必须经人类精确 Diff + 能力清单审批签名** |
| `mcp` 服务声明 | 允许（首次启用需人类确认） | **禁止静默自动拉起**；标记为 `PendingApproval`，用户显式批准具体命令与 `PathPolicy` 后方可启动 |
| `shortcuts`（含 Key Chords 与 `args`） | 完全允许（含 `"action": null` 解绑默认键） | 允许绑定至已获批内置/插件 Action（仅作用于该 Workspace，严禁覆盖全局系统安全快捷键） |
| `policy`（`access_mode` / `budget`） | 设定用户上限 | **严格单调收紧（`min`）**：只能降低预算或收紧权限，试图提权直接报错拒绝 |
| 明文密钥 / Token / Keychain | **全层禁止** | **全层禁止**（强制仅允许 `"secret-ref:<key>"`，解析期扫描疑似明文密钥立即报错） |

> **刻意不在 `octoii.jsonc` 中出现的内容**：`pickers`、`schedules`、`actions` 与事件逻辑**一律不写入 `octoii.jsonc`**，全部归入 Layer 2 `plugins/*.ts`（日常对话/UI 提醒归 `StateStore`），避免配置文件膨胀成半吊子 JSON 编程语言。

### 2.2 规范 Schema 与示例（唯一真源：`octoii-protocol::config`）

```jsonc
{
  "$schema": "./schemas/octoii.schema.json",
  "version": 1,

  // 1. 插件启停与传参（自动发现 plugins/*.ts，支持 "-id" 显式禁用）
  "plugins": [
    "env-guard",
    { "id": "workspace-kit", "options": { "mainBranch": "main" } },
    "-builtin.verbose-audit"
  ],

  // 2. 快捷键与 Rex 风格 Key Chords（支持单键组合、">" 前缀键序列、参数化 args 与 null 解绑）
  "shortcuts": [
    { "chord": "mod+alt+s", "action": "chrome.sidebar" },
    { "chord": "ctrl+space>v", "action": "pane.split", "args": { "direction": "right" } },
    { "chord": "ctrl+space>b", "action": "workspace-kit.switch-branch" },
    { "chord": "mod+w", "action": null }
  ],

  // 3. Layer 3：外部 MCP 服务声明（凭据仅允许 secret-ref，本地进程强制走 octoii-sandbox）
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

  // 4. 权限与预算上限（仓库级配置仅允许单调收紧）
  "policy": {
    "max_access_mode": "auto",
    "max_concurrent_children": 6
  }
}
```

**核心不变量**：
- 所有结构体启用 `#[serde(deny_unknown_fields)]`，防止拼写错误静默失效；
- `octoii-protocol::config::json_schema()` 由 Rust 类型直接派生（或确定性生成）`octoii.schema.json`，确保 Schema 与解析器永不漂移；
- Key Chord 语法规范解析器置于 `octoii-protocol::config::ShortcutChord`（支持单键与最多 3 段 `>` 前缀序列，自动检测前缀冲突）；
- 静态大小与数量硬上限集中定义于 `octoii-protocol::config`：`MAX_CONFIG_BYTES = 256 KiB`、`MAX_SHORTCUTS = 128`、`MAX_PLUGINS = 32`、`MAX_MCP_SERVERS = 32`。

### 2.3 无损保注释双向读写（`octoii-protocol::jsonc`）

为支撑未来基于 Octara 0.8+ 的原生 Settings UI 直接修改 `octoii.jsonc` 而不破坏用户手写注释与排版，在 `octoii-protocol::jsonc` 实现轻量纯 Rust JSONC 引擎（零外部重型依赖）：

1. **读路径（`parse_jsonc<T>(src)`）**：单遍词法扫描，精确剥离 `//` 行注释、`/* ... */` 块注释与合法尾逗号（保留行号映射用于精确诊断报错），交由 `serde_json` 反序列化；
2. **写路径（`patch_jsonc(src, pointer, new_value)`）**：
   - 基于词法 token 流定位目标 JSON Pointer（如 `/shortcuts/0/chord` 或 `/mcp/github/enabled`）对应的精确字节区间 `Range<usize>`；
   - **目标存在**：仅原地替换该值区间字节，前后注释、空行、缩进与其他字段原封不动；
   - **目标不存在**：沿最近祖先对象插入带匹配缩进的新键值对（自动补全前项逗号）；
   - 写盘严格执行 `tempfile + fsync + atomic rename` 并在写前通过全量校验（Check-then-Swap），绝不产生半截损坏文件。

---

## 3. Layer 2 · TypeScript 沙箱插件、工作台动作与生命周期 Hooks（`plugins/*.ts`）

### 3.1 文件发现、模块化约定与自动类型定义

1. **目录约定（自动发现，无需手写 `dofile` / `require` 拼接入口）**：
   - 用户级插件：`~/.octoii/plugins/<name>.ts` 或 `~/.octoii/plugins/<name>/index.ts`；
   - 仓库级插件：`<workspace>/.octoii/plugins/<name>.ts` 或 `<workspace>/.octoii/plugins/<name>/index.ts`；
   - 自动生成类型声明：`~/.octoii/octoii-plugin.d.ts`（在 `octoii config check` 或 daemon 启动时刷新，开箱即用 IDE 补全）；
   - **刻意无重型插件市场**：与 Rex 一致，本地放文件或 `git clone` 进 `plugins/<name>/` 即可被自动发现并走精确 Diff 审批，删目录即彻底卸载。
2. **模块加载硬边界（零 npm / 零逃逸）**：
   - 仅支持同一插件根目录内的相对路径 ES `import "./helper.ts"`（禁止 `..` 逃逸、禁止裸包名如 `import "lodash"`、禁止 `http:`/`file:` URL 导入）；
   - 全文件经由 `octoii-sandbox::fs::read_regular_bounded`（`O_NOFOLLOW | O_NONBLOCK`）安全读取，经 `swc_ts_fast_strip` 剥除类型后送入 QuickJS-ng；
   - 配额限制：单文件 ≤ `64 KiB`、单插件总源码 ≤ `256 KiB`、最多 `32` 模块、导入深度 ≤ `8`。

### 3.2 插件契约（`octoii-plugin.d.ts` 核心接口）

每个插件文件导出静态元信息 `meta` 与默认初始化函数 `default`，统一声明 **工作台 Actions（Rex 模式）、事件 Hooks（OpenCode 模式）、一体化 Schedules、Agent 轻工具与原生 Sidecar 视图**：

```ts
export interface PluginMeta {
  /** 唯一标识，格式：[a-z0-9][a-z0-9-]{0,47} */
  readonly id: string;
  readonly description?: string;
  /** 显式声明所需最小能力；默认 []（纯计算/只读观测） */
  readonly capabilities?: readonly PluginCapability[];
}

export type PluginCapability =
  | "notify"
  | "ui:pick"       // 仅允许在人类触发的 action 上下文弹出动态 Picker
  | "view:open"     // 发布声明式 octara.scene/1 原生 Sidecar / 卡片面板
  | "status:badge"  // 写入限长状态胶囊（原生替代 rex-crab-pond 类状态条）
  | "memory:read"
  | "memory:write"
  | "proc:read"
  | "proc:spawn"
  | "browser:read";

export interface PluginContext {
  readonly pluginId: string;
  readonly scope: "user" | "workspace";
  readonly workspace?: { readonly id: string; readonly name: string; readonly rootName: string };
  readonly options: Readonly<Record<string, unknown>>;
  /** 受 capabilities 严格裁剪的宿主机能力代理；未声明的能力根本不挂载 */
  readonly octoii: ScopedOctoiiApi;
}

export interface PluginActionDef {
  readonly title: string;
  readonly category?: string;
  readonly argsSchema?: Readonly<Record<string, unknown>>;
  /** 仅由人类（快捷键/Command Palette/Picker/CLI `octoii do`）触发，可使用 ctx.octoii.ui.pick */
  readonly run: (ctx: ActionRunContext) => void | Promise<void>;
}

export interface PluginScheduleDef {
  readonly title: string;
  readonly session?: string;
  readonly trigger: ScheduleTrigger;
  readonly policy?: SchedulePolicy;
  /** 0-Token 预检与触发逻辑直接与 trigger 同文件声明，不再与 jsonc 两头割裂 */
  readonly run: (event: ScheduleFireEvent) => void | Promise<void>;
}

export interface PluginExports {
  /** 1. 面向人类与 CLI 的具名 Action（一处注册，自动打通 Palette / shortcuts / pickers / `octoii do`） */
  actions?: Record<string, PluginActionDef>;
  /** 2. 生命周期 Hooks（OpenCode 风格，受单调安全律约束） */
  "tool.before"?: (input: ToolBeforeInput) => ToolBeforeDecision | Promise<ToolBeforeDecision>;
  "tool.after"?: (input: ToolAfterInput) => void | Promise<void>;
  "proc.beforeSpawn"?: (input: ProcBeforeSpawnInput) => ProcBeforeSpawnDecision | Promise<ProcBeforeSpawnDecision>;
  "proc.onDone"?: (event: ProcDoneEvent) => void | Promise<void>;
  "proc.onBlocked"?: (event: ProcBlockedEvent) => void | Promise<void>;
  "session.onIdle"?: (event: SessionIdleEvent) => void | Promise<void>;
  "session.beforeCompact"?: (input: CompactInput) => CompactOutput | Promise<CompactOutput>;
  /** 3. 代码级定时与事件巡检（trigger + handler 一体化声明） */
  schedules?: Record<string, PluginScheduleDef>;
  /** 4. 面向 Agent CodeMode 的沙箱轻工具（暴露为 tools.plugin.<id>.<name>） */
  tools?: Record<string, PluginToolDef>;
}

export default function plugin(ctx: PluginContext): PluginExports | Promise<PluginExports>;
```

**示例：一个插件同时写完策略拦截 + 动态 Picker 动作 + 0-Token 巡检 + 原生 Sidecar/状态徽标**：

```ts
/// <reference path="../octoii-plugin.d.ts" />

export const meta: PluginMeta = {
  id: "workspace-kit",
  description: "Env guard, interactive session picker, nightly health check, and live status badge",
  capabilities: ["notify", "ui:pick", "proc:read", "status:badge", "view:open"],
};

export default function workspaceKit(ctx: PluginContext): PluginExports {
  return {
    // 一处注册：自动进 ⇧⌘P、可绑 octoii.jsonc Key Chord、可跑 `octoii do workspace-kit.jump-proc`
    actions: {
      "jump-proc": {
        title: "Jump to Active Proc",
        category: "Workspace",
        run: async (act) => {
          const procs = await ctx.octoii.proc.list({ activeOnly: true });
          const picked = await act.ui.pick({
            title: "Active Procs",
            items: procs.map((p) => ({ id: p.handle, title: p.handle, detail: p.state })),
          });
          if (picked) {
            await act.window.openBlock({ target: picked.id });
          }
        },
      },
    },
    "tool.before": (input) => {
      const path = String(input.args?.path ?? "");
      if (path.endsWith(".env") || path.includes("/.env.")) {
        return { decision: "deny", reason: "Policy: .env files are restricted to Volume::Secrets" };
      }
      return { decision: "allow" };
    },
    "proc.onDone": async (ev) => {
      await ctx.octoii.status.setBadge("last-proc", {
        text: ev.exitCode === 0 ? `${ev.handle} ok` : `${ev.handle} failed`,
        tone: ev.exitCode === 0 ? "neutral" : "warning",
      });
      if (ev.exitCode !== 0 && ev.exitCode !== null) {
        await ctx.octoii.notify({ title: `Proc failed (${ev.handle})`, body: ev.summary.slice(0, 160) });
      }
    },
    schedules: {
      "morning-check": {
        title: "Morning Repo Health",
        trigger: { calendar: { cron: "0 9 * * 1-5", timezone: "Asia/Shanghai" } },
        policy: { misfire: "coalesce_once", overlap: "skip_if_running" },
        run: async () => {
          const procs = await ctx.octoii.proc.list({ activeOnly: false });
          const failed = procs.filter((p) => p.state === "failed");
          if (failed.length > 0) {
            await ctx.octoii.view.open({
              title: "Nightly Failures",
              packet: { kind: "octara.scene/1", summary: `${failed.length} failed procs` },
            });
          }
        },
      },
    },
  };
}
```

### 3.3 动作、Hooks 与扩展原语执行语义及单调安全律

| 入口 | 触发时机 | 步数 / 内存上限 | 超时 / 异常行为 | 安全单调约束 |
| --- | --- | --- | --- | --- |
| `actions[name]` | 人类快捷键 / Command Palette / `octoii do <id.name>` | `50,000 steps` / `16 MiB` | 返回结构化错误提示，不影响主流程 | 唯一允许调用 `act.ui.pick` 弹出交互式 Picker 的上下文；禁止后台静默弹窗骚扰 |
| `tool.before` | `Gate` 鉴权之后、工具执行之前 | `20,000 steps` / `8 MiB` | **Fail-Closed**：异常或超步数一律拒绝调用并上报诊断 | 仅允许 `allow` → `require_approval` → `deny` **单向收紧**，严禁绕过 `Gate` 或放宽被拒操作 |
| `tool.after` | 工具完成后 | `20,000 steps` / `8 MiB` | Fail-Open（记录插件错误诊断，不破坏主流程） | 只读观测，不可修改已持久化 `ProcEntry` 或签名回执 |
| `proc.beforeSpawn` | `Kernel::authorize` 之后、`ExecRouter` 启动前 | `20,000 steps` / `8 MiB` | **Fail-Closed**：异常则中止本次 spawn | 仅允许收紧 `budget`/`access_mode` 或追加白名单非敏感 `env`，严禁提权或修改目标 `workspace` |
| `proc.onDone` / `proc.onBlocked` / `session.onIdle` | 异步事件广播后 | `100,000 steps` / `16 MiB` | Fail-Open（隔离记录错误，不阻断其他插件与主循环） | 异步在 QuickJS 隔离工作池运行，所有副作用经 `Gate` 校验；允许更新限长 `status:badge`（≤ 48 字符，每插件 ≤ 2 枚） |
| `session.beforeCompact` | 上下文压缩摘要前 | `50,000 steps` / `16 MiB` | Fail-Open（回退默认压缩逻辑） | 返回文本有界（≤ `8 KiB`）且做凭据扫描 |
| `schedules[name]` | `AutomationService` 定时触发 | `100,000 steps` / `16 MiB` | 记录 `Error` 运行回执，按 `MisfirePolicy` / `OverlapPolicy` 处理 | 0-Token 预检默认静默，仅显式调用 `notify` / `view.open` / `proc.spawn` 时产生外部效果 |
| `tools[name]` | Agent CodeMode 调用 `tools.plugin.<id>.<name>` | `50,000 steps` / `16 MiB` | 返回结构化工具错误给调用方 Agent | 输入/输出按 JSON Schema 强校验，结果 ≤ `20 KiB`，权限取 `min(caller_claims, plugin_caps)` 交集 |

### 3.4 Agent CodeMode（`ToolGateway`）与插件的协同

- `ToolGateway`（`execute`）保持现有 `100,000 steps` / `16 MiB` / `32 calls` 确定性配额，继续作为 LLM 批量编排的唯一高效入口；
- 已激活插件导出的 `tools` 自动生成到 CodeMode 的 `<script_tools>` 声明中（命名空间 `tools.plugin.<plugin_id>.<tool_name>`），调用时执行**双主体权限交集校验**（调用方 Agent 的 `ProcClaims` ∩ 插件获批的 `PluginCapability`），杜绝「低权限 Agent 借高权限插件提权（Confused Deputy）」攻击。

---

## 4. 安全围栏、审批闭环与 QuickJS-ng 引擎升级

### 4.1 安全边界对比：为什么比 OpenCode 更适合 Agent-OS

| 风险面 | OpenCode 方案 | Octoii（本 RFC 规范） |
| --- | --- | --- |
| **运行时与供应链** | 依赖 Bun + 自动 `npm install` 外部包 | 纯 Rust + 内嵌 QuickJS-ng（零外部运行时、零自动 npm 下载） |
| **插件宿主机权限** | 直接传入 `$`（完整本机 shell）与完整 FS/网络 | 零裸 FS / 零裸网络 / 零裸 shell；仅按 `meta.capabilities` 注入受 `Gate` 约束的最小代理 |
| **恶意仓库防投毒** | 打开仓库即可能执行 `.opencode/plugins/*.ts` | 仓库级 `.octoii/plugins/*.ts` 与 `.octoii/octoii.jsonc` 中的 `mcp` 默认**锁定禁用**，必须经人类审查精确 Diff + 能力清单并 Ed25519 签名批准 |
| **死循环 / 内存炸弹** | 阻塞或拖垮宿主 Bun 进程 | 独立 OS 线程工作池（RFC-0011 §5.3）+ 确定性步数上限 + 硬内存上限 + 引用计数饱和保护 |
| **故障隔离** | 坏插件可能导致启动异常 | Check-then-Swap Last-Known-Good：任何校验/运行失败仅隔离该插件并推送诊断，绝不拖垮 daemon 或其他会话 |

### 4.2 精确 Diff 审批与 Check-then-Swap 持久化契约

1. **审批绑定摘要（`ApprovedPluginRecord`）**：
   - 使用 RFC-0011 §4.1.2 的 `RecordEnvelope` 落盘至 `StateStore`，绑定精确的：
     - `plugin_id` 与 `scope`（`User` / `Workspace(WorkspaceId)`）
     - 整个插件模块树的规范 BLAKE3 摘要 `source_digest: [u8; 32]`（覆盖主文件及所有相对导入文件）
     - 获批能力集合 `approved_capabilities: BTreeSet<PluginCapability>`
     - 人类签名回执 `ApprovalReceipt`
   - 任何单字节源码变更或 `meta.capabilities` 扩权都会导致 `source_digest` 失效，插件自动降级为 `PendingApproval`（上次获批的 Last-Known-Good 快照继续服务或安全停用），直到人类二次确认。
2. **Agent 自主维护配置与插件（安全闭环）**：
   - 保留并升级 Agent 自主改配置能力：通过 `tools.config.patch`（JSON Pointer 局部修改 `octoii.jsonc`）与 `tools.plugin.edit`（提交 `plugins/*.ts` 修改）发起变更；
   - Agent 永远不能绕过审批直写生效文件——所有变更先跑 `check`（JSONC Schema + 凭据扫描 + `swc_ts_fast_strip` + 沙箱干跑初始化），通过后生成带**红绿 Diff + 能力变更摘要**的 `ApprovalTicket`，人类一键确认后原子落盘并经 `ObserveConfigEvents` 广播。
3. **热重载（Check-then-Swap）**：
   - 人类手动编辑本地 `~/.octoii/octoii.jsonc` 或 `~/.octoii/plugins/*.ts` 并运行 `octoii config reload`（或 daemon 文件监听触发）时：
     - 用户级文件：先校验通过再原子切换活跃快照；失败则保持上一份 Last-Known-Good 活跃快照，推送结构化 `ConfigDiagnostic { path, line, col, message }`；
     - 仓库级文件：内容变化即令旧审批摘要失效，强制转入 `PendingApproval` 提示用户复核。

### 4.3 QuickJS-ng 引擎升级与安全加固规格

当前 `crates/octoii-script/vendor/quickjs-ng/` 为 `v0.18.0`（`2026-11-01`），而上游 `master` 在 `v0.18.0` 之后已合入 57 个高价值安全与性能提交（截至 `2026-12-03` `6ec23107`）。本 RFC 规定在 **Phase E1** 同步完成引擎升级：

1. **目标版本**：若实施时 `v0.19.0`（或 `v0.18.1`）正式发布则升级至最新正式 tag；否则锁定更新至包含全部下列修复的 `quickjs-ng/quickjs` 指定提交（`>= 6ec23107`），并在 `crates/octoii-script/vendor/quickjs-ng/README.md` 记录精确 tag/SHA 与日期：
   - **高危 UAF 全面封堵**：`Map.prototype.clear` / `Set.prototype.clear`（`b15a5f1a`）、`FinalizationRegistry.prototype.unregister`（`b3f39346`）、Generator prologue 捕获（`9520aeba`）、pending top-level await 与解析失败 ES Module（`c40c431f`、`a71d444b`）；
   - **防止内部宿主函数泄露**：阻止 `CallSite.getFunction()` 泄露内部函数（`a13b6153`）；
   - **资源上限加固**：对象属性上限 `2^26 - 1`（`79bfe5a2`）、函数与 `eval` 捕获变量数限制（`c8359518`、`691775ba`）、`Error.stackTraceLimit` 与 `JS_ToCStringLen2` 泄漏修复（`c4336a83`、`0ee846d1`）；
   - **抗 HashDoS 全量 Keyed Hash**：字符串、Shape 属性表、Map/Set、RegExp 与 `JSON.parse` 全部启用密钥化哈希（`88623c69`–`23d002e2`）；
   - **引用计数饱和保护（强制开启）**：在 `crates/octoii-script/build.rs` 启用 `#1956`（`ba8db47f`）引入的引用计数饱和编译宏，彻底消除恶意脚本通过极端引用计数溢出触发 UAF 的可能；
   - **热路径加速**：字符串头 hash 缓存（`adada279`）、单指针 Map/Set 桶（`43efd29a`）、`memchr`/`memcmp` 加速 `indexOf/includes`（`d4187c7e`）。
2. **确定性回放核验**：
   - `crates/octoii-script/src/engine.c` 已用宿主机注入的确定性 `seed` 覆写 `Math.random` 并用 `HostClock` 注入时间；升级后必须全量回归确定性步数计数与回放测试，确保 Keyed Hash 不会破坏既有确定性断言。

---

## 5. Layer 3 · 重型外部生态扩展（MCP Servers 与隔离 `Proc`）

任何需要第三方依赖（npm / Python / Go / Rust 二进制）、外部 HTTP SDK、长连接数据库或重型计算能力的扩展，一律不塞进 QuickJS-ng，也不在 daemon 进程内动态加载，而是收口为 **Layer 3 隔离进程**：

1. **统一在 `octoii.jsonc` 的 `mcp` 节点声明**：
   - 支持 `stdio`（本地子进程）与 `streamable_http`（远端 HTTPS MCP 端点）；
   - **凭据红线**：`env` 与 `headers` 字段禁止明文密钥，一律通过 `"secret-ref:<key>"` 在启动/发请求瞬间由 `octoii-daemon` 从 `Volume::Secrets` / `CredentialStore` 注入（受 `ZeroizeOnDrop` 保护），且绝不回显给 Agent、日志或配置快照。
2. **本地 `stdio` MCP 强制走 `octoii-sandbox` 隔离启动**：
   - 默认 `env_clear()`，仅透传显式白名单环境变量；
   - `sandbox.workspace_access` 默认 `"none"`（可选 `"read_only"` / `"read_write"`，显式受 `PathPolicy` 锚定），`sandbox.network` 默认 `false`（按需显式声明 `true`）；
   - 进程生命周期纳入 `octoii-daemon::exec` 统一回收（退出清理进程组，零孤儿进程）。
3. **统一 `Gate` 与 Hook 监管**：
   - 所有 MCP 工具均标记为 `ToolSource::Mcp`，进入 `ToolGateway` 同样受 `Gate` 能力预算、插件 `tool.before` 策略拦截与 `MCP_BUDGET_BYTES` 上下文预算管理。

---

## 6. 与 RFC-0011 四层 DAG 及未来 Octara 0.8+ Native-First UI 的契约衔接

本 RFC 完全遵守 [RFC-0011 §2](0011-non-ui-architecture-overhaul.md#L125-L189) 确立的四层单向依赖 DAG，不新增任何反向依赖或跨层污染：

| Workspace Crate | 层级 | 本 RFC 新增 / 收口职责 | 严守边界 |
| --- | :-: | --- | --- |
| `octoii-protocol` | L0 | `config`（`OctoiiConfig`、JSON Schema 生成）、`jsonc`（无损扫描与保注释 Patcher）、`plugin`（`PluginMeta`、`PluginCapability`、`HookKind`、`ConfigDiagnostic`、`ConfigEvent`） | 纯叶 crate：零 I/O、零 `tokio`、零 `octoii-script`、全平台无条件编译 |
| `octoii-script` | L0 | 升级 QuickJS-ng 引擎 + 启用引用计数饱和宏；纯 `ModuleLoader` 多文件相对导入与 Hook/Tool 执行原语 | 纯 VM 叶 crate：零 `octoii-core`、零 `rustix`、零文件系统直接访问 |
| `octoii-daemon::automation` | L2 | `ConfigLoader`（合并全局/受限仓库 `octoii.jsonc` + 凭据扫描）、`PluginHost`（专用 QuickJS OS 线程工作池）、`HookDispatcher`、`ApprovedPluginRecord` 持久化、`octoii-plugin.d.ts` / `octoii.schema.json` 自动生成 | 绝不持锁跨 QuickJS 或磁盘 I/O；遵守 RFC-0011 `L1`–`L6` 锁序 |
| `octoii-host` | L2 | 通过 `octoii-client` 消费 `GetConfig` / `PatchConfig` / `ListPlugins` / `ApprovePlugin` / `ObserveConfigEvents` 推送流，为上层 UI 提供响应式配置与插件状态 | 零 `octoii-script`、零 `octara*`、零 CLI 子进程轮询 |
| `octoii-cli` | L3 | `octoii config check/get/set/schema/reload`、`octoii plugin list/check/approve/disable`、**`octoii do <action> [--args ...]`**（全量 `--json` 输出 + `--skill` 外部 Agent 驾驶平面） | 零 `octoii-daemon`、零 `octoii-script` |
| **未来 Octara 0.8+ Native-First UI** | L2/L3 | 直接消费 `octoii-protocol::config` 的 JSON Schema 与 `octoii-host` 的 `PatchConfig` 渲染原生 Settings 面板与插件 Diff 审批弹窗；渲染插件声明式 `octara.scene/1` Sidecar 面板、动态 `ui.pick` 浮层与 `status:badge` 胶囊 | 双向修改 `octoii.jsonc` 自动保留用户手写注释 |

**新增/收口的 `octoii/v1` RPC 契约（`octoii-protocol::rpc::RpcCall`）**：
- `GetConfig` → 返回合并后的有效 `OctoiiConfig`、来源追踪与 `ConfigDiagnostic` 列表；
- `PatchConfig { scope, pointer, value }` → 经无损 JSONC patch 校验并原子落盘，触发 `ObserveConfigEvents` 广播；
- `CheckConfig` / `ReloadConfig` → 执行全量 Schema + 插件干跑校验，Check-then-Swap；
- `ListPlugins` / `ApprovePlugin { plugin_id, source_digest, capabilities }` / `TogglePlugin { plugin_id, enabled }`；
- `ListActions` / `RunAction { action_id, args, window_id? }` → 统一支撑 Command Palette、Key Chord 快捷键与 CLI `octoii do <action>`；
- `ObserveConfigEvents` → 实时推送配置更新、插件状态/状态胶囊变更与诊断消息（直接复用 RFC-0011 §6.2 取消 5s 轮询的推送流）。

---

## 7. 四阶段实施路线（Phase E1 – E4）与验收门禁

本 RFC 在 **RFC-0011 Wave 1–6 完成之后**按 4 个独立可编译、全绿提交的阶段推进：

### Phase E1：QuickJS-ng 引擎安全升级
- **交付**：
  - 将 `crates/octoii-script/vendor/quickjs-ng` 更新至 `v0.19.0+`（或锁定 `master@6ec23107+`），更新 `vendor/quickjs-ng/README.md`；
  - 在 `crates/octoii-script/build.rs` 开启引用计数饱和保护宏；
  - 扩展 `crates/octoii-script` 安全回归测试（覆盖 `Map/Set.clear` UAF、`FinalizationRegistry`、HashDoS 压力、对象属性/闭包上限、确定性 step 回放）。
- **门禁**：`cargo test -p octoii-script --all-features` 全绿；`cargo clippy -p octoii-script --all-targets -- -D warnings` 零告警。

### Phase E2：Layer 1 极薄 `octoii.jsonc` + Key Chords + JSON Schema + 无损 Patcher（彻底清退 `init.ts`）
- **交付**：
  - 在 `octoii-protocol` 实现 `jsonc`（扫描/strip/保注释 `patch_jsonc`）与极薄 `config`（仅 `plugins` / `mcp` / `shortcuts` 含 Key Chords & `args` & `null` 解绑 / `policy`、`octoii.schema.json` 导出 + 明文凭据扫描）；
  - 在 `octoii-daemon::automation` 落地全局 + 仓库受限合并、单调权限收紧与 `GetConfig` / `PatchConfig` / `CheckConfig` / `ReloadConfig` RPC；
  - **物理删除**旧 `scripts/init.ts` 加载代码、`config.d.ts` 与全部旧注册测试（严格零兼容）。
- **门禁**：JSONC 保注释 patch 往返测试（覆盖行注释、块注释、尾逗号、嵌套插入、无效指针与原子回滚）全绿；Key Chord 冲突校验与恶意仓库提权/明文密钥拒绝黄金测试全绿；`tools/check_layers.py --slice3-exit` 全绿。

### Phase E3：Layer 2 `plugins/*.ts`、Actions / 动态 Picker / Sidecar / Hooks 与精确审批闭环
- **交付**：
  - 实现插件自动发现（单文件 + 目录相对导入）、`octoii-plugin.d.ts` 自动生成、`ApprovedPluginRecord`（`RecordEnvelope`）与精确 Diff/能力审批；
  - 在 `octoii-daemon::automation` 专用 QuickJS 线程工作池内落地 `PluginHost`：`actions`（一处注册四处打通 + `RunAction`）、人类上下文限定动态 `ui.pick`、一体化 `schedules`、生命周期 Hooks、`tools`（双主体权限交集）以及 `view:open`（`octara.scene/1` 原生 Sidecar）/`status:badge`；
  - 打通 Agent CodeMode 调用 `tools.plugin.<id>.<name>` 与 `tools.config.patch` / `tools.plugin.edit` 审批流。
- **门禁**：新增安全黄金用例：① 未审批仓库插件默认锁定 0 执行；② 插件改动 1 字节或扩权即失效重审；③ `tool.before` / `proc.beforeSpawn` 异常 fail-closed 且无法绕过 `Gate` 提权；④ 后台 Hook 调用 `ui.pick` 被拒绝；⑤ 低权限 Agent 调用高权限插件工具被权限交集拦截；⑥ 100k-step 死循环插件被确定性中止且不阻塞并发 RPC（p99 < 50ms）。

### Phase E4：Layer 3 统一 MCP 声明、`secret-ref` 沙箱隔离与 `octoii do` / CLI / 文档收尾
- **交付**：
  - 落地 `octoii.jsonc` `mcp` 节点解析、仓库级 `PendingApproval` 拦截、`secret-ref:<key>` 解析与本地 `stdio` MCP 强制经 `octoii-sandbox` 启动；
  - 补齐 `octoii config` / `octoii plugin` / `octoii do <action>` CLI 子命令与 `--skill` 引导同步；
  - 同步更新 `docs/ARCHITECTURE.md`、`docs/TOOLS.md` 与 `docs/rfcs/0008-memory-mesh-mobile-and-extensibility.md`（标注 §4.1–§4.2 已由 RFC-0012 取代）。
- **终态全量门禁**：
  - `cargo fmt --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace --locked` & `cargo test --workspace --all-features`
  - `python3 tools/check_layers.py --slice3-exit`
  - `cargo check --target aarch64-apple-ios -p octoii-core -p octoii-protocol -p octoii-storage -p octoii-runtime -p octoii-client -p octoii-host`
  - `cargo check --target aarch64-unknown-linux-gnu -p octoii-daemon -p octoii-cli -p octoii-host`
