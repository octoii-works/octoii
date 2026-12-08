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

#### 为什么静态配置选 JSONC 而不是 TOML？
- **`$schema` 零插件全编辑器补全**：VS Code / Zed / Cursor / JetBrains 原生识别 `"$schema"`，提供枚举补全、悬停文档和错误红线（TOML 依赖第三方插件与非标准注释）；
- **深层嵌套与协议 100% 同构**：`providers` / `mcp` / `shortcuts` / `pickers` / `plugins` / `schedules` 均为嵌套结构，JSONC 边界清晰无歧义，且与 `serde_json` / MCP / QuickJS / JSON Schema 完全同构，LLM 改写准确率接近 100%；
- **用户侧极简三文件栈**：长提示词/人设走 **Markdown（`agents/*.md`）**，静态配置走 **JSONC（`octoii.jsonc`）**，动态逻辑走 **TypeScript（`plugins/*.ts`）**，不再引入第四种语法。

#### 借鉴 OpenCode 什么，拒绝 OpenCode 什么？
- **吸收**：① 静态配置（`octoii.jsonc` + `$schema` + `"-id"` 禁用语法）与动态插件彻底分层；② `plugins/*.ts` 零构建自动发现；③ 清晰的 `export default (ctx) => Hooks` 生命周期钩子模型（覆盖 `tool.before/after`、`proc.beforeSpawn`、`session.beforeCompact`、`event` 与自定义工具）。
- **拒绝**：① 绝不嵌入 Bun/Node 运行时；② 绝不自动 `npm install` 任意供应链代码；③ 绝不把无沙箱本机 shell（`$`）暴露给插件——所有插件代码运行在 QuickJS-ng 确定性沙箱内，任何越出纯计算的能力都必须经能力声明 + `Gate` + 人类精确 diff 审批。

### 1.3 三层统一扩展架构总图

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ Layer 1 · 静态声明配置（零脚本执行 · JSON Schema 校验 · Settings UI 双向读写）│
│   ├── ~/.octoii/octoii.jsonc        用户级全局配置（快捷键/Picker/插件开关/   │
│   │                                 MCP 声明/静态日程/默认权限策略）          │
│   ├── <repo>/.octoii/octoii.jsonc   仓库级受限覆写（只降不升权限，防提权）    │
│   ├── ~/.octoii/agents/*.md         声明式 Agent 角色人设（Markdown+YAML）    │
│   └── Siphon StateStore             跨设备 E2EE 同步偏好、密钥与动态 Schedule │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 2 · 确定性沙箱编程扩展 & Agent CodeMode（TS + QuickJS-ng + SWC Strip） │
│   ├── Agent CodeMode (ToolGateway)  LLM 单轮异步编排 tools.* & tools.plugin.*│
│   ├── ~/.octoii/plugins/*.ts        用户级沙箱插件（Hooks / 自定义轻工具 /    │
│   │                                 0-Token 预检脚本，零 npm 零构建）         │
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

## 2. Layer 1 · 静态声明配置（`octoii.jsonc`、JSON Schema 与保注释双向读写）

### 2.1 文件位置、加载优先级与仓库安全边界

按从低到高顺序合并（后者覆盖前者，但仓库级受严格白名单与「只降不升」单调约束）：

1. **内置安全默认值**（硬编码于 `octoii-protocol::config::OctoiiConfig::default()`）
2. **用户全局配置**：`~/.octoii/octoii.jsonc`（同时自动生成 `~/.octoii/schemas/octoii.schema.json`）
3. **仓库级配置**：`<workspace>/.octoii/octoii.jsonc`（**受限子集**）

**仓库级 `.octoii/octoii.jsonc` 安全护栏（铁律）**：

| 配置项 | 用户全局 `octoii.jsonc` | 仓库级 `.octoii/octoii.jsonc` |
| --- | --- | --- |
| `shortcuts` / `pickers` | 完全允许 | 允许（仅作用于该 Workspace，Action ID 严格白名单校验） |
| `plugins` 启停列表 | 允许启用/禁用（`"-id"`） | 允许禁用全局插件（`"-id"`）；**声明启用仓库插件时，仅做发现标记，绝不自动激活，必须经人类精确 Diff + 能力清单审批签名** |
| `mcp` 服务声明 | 允许（首次启用需人类确认） | **禁止静默自动拉起**；标记为 `PendingApproval`，用户显式批准具体命令与 `PathPolicy` 后方可启动 |
| `schedules` | 允许 | 仅允许声明建议日程，**禁止未经用户批准自动触发执行** |
| `policy`（`access_mode` / `budget`） | 设定用户上限 | **严格单调收紧（`min`）**：只能降低预算或收紧权限，试图提权直接报错拒绝 |
| 明文密钥 / Token / Keychain | **全层禁止** | **全层禁止**（强制仅允许 `"secret-ref:<key>"`，解析期扫描疑似明文密钥立即报错） |

### 2.2 规范 Schema 与示例（唯一真源：`octoii-protocol::config`）

```jsonc
{
  "$schema": "./schemas/octoii.schema.json",
  "version": 1,

  // 键盘快捷键（仅限 octoii-protocol::window::ActionId 合法动作）
  "shortcuts": [
    { "chord": "mod+alt+s", "action": "chrome.sidebar" },
    { "chord": "mod+alt+z", "action": "pane.zoom" }
  ],

  // 自定义 QuickPicker
  "pickers": [
    {
      "id": "workspace-views",
      "title": "Workspace Views",
      "items": [
        { "label": "Toggle Sidebar", "action": "chrome.sidebar" },
        { "label": "Session Overview", "action": "session.overview" }
      ]
    }
  ],

  // 插件启停与配置（支持 "-id" 显式禁用，借鉴 OpenCode）
  "plugins": [
    "env-guard",
    { "id": "nightly-health", "options": { "branch": "main" } },
    "-builtin.verbose-audit"
  ],

  // Layer 3：外部 MCP 服务声明（凭据仅允许 secret-ref）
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

  // 声明式静态定时任务（0-Token 提醒 / 唤醒 / 触发插件内具名 handler）
  "schedules": [
    {
      "id": "morning-brief",
      "title": "Morning Repo Check",
      "session": "default",
      "trigger": { "calendar": { "cron": "0 9 * * 1-5", "timezone": "Asia/Shanghai" } },
      "target": { "plugin_handler": { "plugin": "nightly-health", "handler": "check" } },
      "policy": { "misfire": "coalesce_once", "overlap": "skip_if_running" }
    }
  ]
}
```

**核心不变量**：
- 所有结构体启用 `#[serde(deny_unknown_fields)]`，防止拼写错误静默失效；
- `octoii-protocol::config::json_schema()` 由 Rust 类型直接派生（或确定性生成）`octoii.schema.json`，确保 Schema 与解析器永不漂移；
- 静态大小与数量硬上限继承并集中定义于 `octoii-protocol::config`：`MAX_CONFIG_BYTES = 256 KiB`、`MAX_SHORTCUTS = 64`、`MAX_PICKERS = 32`、`MAX_PLUGINS = 32`、`MAX_MCP_SERVERS = 32`、`MAX_SCHEDULES = 64`。

### 2.3 无损保注释双向读写（`octoii-protocol::jsonc`）

为支撑未来基于 Octara 0.8+ 的原生 Settings UI 直接修改 `octoii.jsonc` 而不破坏用户手写注释与排版，在 `octoii-protocol::jsonc` 实现轻量纯 Rust JSONC 引擎（零外部重型依赖）：

1. **读路径（`parse_jsonc<T>(src)`）**：单遍词法扫描，精确剥离 `//` 行注释、`/* ... */` 块注释与合法尾逗号（保留行号映射用于精确诊断报错），交由 `serde_json` 反序列化；
2. **写路径（`patch_jsonc(src, pointer, new_value)`）**：
   - 基于词法 token 流定位目标 JSON Pointer（如 `/shortcuts/0/chord` 或 `/mcp/github/enabled`）对应的精确字节区间 `Range<usize>`；
   - **目标存在**：仅原地替换该值区间字节，前后注释、空行、缩进与其他字段原封不动；
   - **目标不存在**：沿最近祖先对象插入带匹配缩进的新键值对（自动补全前项逗号）；
   - 写盘严格执行 `tempfile + fsync + atomic rename` 并在写前通过全量校验（Check-then-Swap），绝不产生半截损坏文件。

---

## 3. Layer 2 · TypeScript 沙箱插件与生命周期 Hooks（`plugins/*.ts`）

### 3.1 文件发现、模块化约定与自动类型定义

1. **目录约定**：
   - 用户级插件：`~/.octoii/plugins/<name>.ts` 或 `~/.octoii/plugins/<name>/index.ts`；
   - 仓库级插件：`<workspace>/.octoii/plugins/<name>.ts` 或 `<workspace>/.octoii/plugins/<name>/index.ts`；
   - 自动生成类型声明：`~/.octoii/octoii-plugin.d.ts`（在 `octoii config check` 或 daemon 启动时刷新，开箱即用 IDE 补全）。
2. **模块加载硬边界（零 npm / 零逃逸）**：
   - 仅支持同一插件根目录内的相对路径 ES `import "./helper.ts"`（禁止 `..` 逃逸、禁止裸包名如 `import "lodash"`、禁止 `http:`/`file:` URL 导入）；
   - 全文件经由 `octoii-sandbox::fs::read_regular_bounded`（`O_NOFOLLOW | O_NONBLOCK`）安全读取，经 `swc_ts_fast_strip` 剥除类型后送入 QuickJS-ng；
   - 配额限制：单文件 ≤ `64 KiB`、单插件总源码 ≤ `256 KiB`、最多 `32` 模块、导入深度 ≤ `8`。

### 3.2 插件契约（`octoii-plugin.d.ts` 核心接口）

每个插件文件导出静态元信息 `meta` 与默认初始化函数 `default`：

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
  | "memory:read"
  | "memory:write"
  | "proc:read"
  | "proc:spawn"
  | "browser:read"
  | "view:open";

export interface PluginContext {
  readonly pluginId: string;
  readonly scope: "user" | "workspace";
  readonly workspace?: { readonly id: string; readonly name: string; readonly rootName: string };
  readonly options: Readonly<Record<string, unknown>>;
  /** 受 capabilities 严格裁剪的宿主机能力代理；未声明的能力根本不挂载 */
  readonly octoii: ScopedOctoiiApi;
}

export interface Hooks {
  /** 拦截任意工具调用（含 CodeMode 与 MCP）；返回 allow / deny / require_approval */
  "tool.before"?: (input: ToolBeforeInput) => ToolBeforeDecision | Promise<ToolBeforeDecision>;
  /** 工具调用完成后的只读观测与脱敏提示（不可篡改已签名回执） */
  "tool.after"?: (input: ToolAfterInput) => void | Promise<void>;
  /** Proc 启动前策略校验（可拒绝、收紧 budget 或注入白名单 env，绝不可提权） */
  "proc.beforeSpawn"?: (input: ProcBeforeSpawnInput) => ProcBeforeSpawnDecision | Promise<ProcBeforeSpawnDecision>;
  /** Proc 完成 / 阻塞时的 0-Token 事件处理（可过滤汇总，仅异常时唤醒 Agent 或发通知） */
  "proc.onDone"?: (event: ProcDoneEvent) => void | Promise<void>;
  "proc.onBlocked"?: (event: ProcBlockedEvent) => void | Promise<void>;
  /** Session 空闲与上下文压缩前钩子（对标 OpenCode session.compacting） */
  "session.onIdle"?: (event: SessionIdleEvent) => void | Promise<void>;
  "session.beforeCompact"?: (input: CompactInput) => CompactOutput | Promise<CompactOutput>;
  /** 具名定时任务处理器（供 octoii.jsonc schedules.target.plugin_handler 引用） */
  schedules?: Record<string, (event: ScheduleFireEvent) => void | Promise<void>>;
  /** 注册沙箱轻工具，暴露到 ToolGateway 的 tools.plugin.<id>.<name> */
  tools?: Record<string, PluginToolDef>;
}

export default function plugin(ctx: PluginContext): Hooks | Promise<Hooks>;
```

**示例：保护敏感文件写入 + 0-Token 巡检（清晰、极简、完全沙箱化）**：

```ts
/// <reference path="../octoii-plugin.d.ts" />

export const meta: PluginMeta = {
  id: "env-guard",
  description: "Block agents from reading or editing .env secrets and notify on failures",
  capabilities: ["notify"],
};

export default function envGuard(ctx: PluginContext): Hooks {
  return {
    "tool.before": (input) => {
      const path = String(input.args?.path ?? "");
      if (path.endsWith(".env") || path.includes("/.env.")) {
        return { decision: "deny", reason: "Policy: .env files are restricted to Volume::Secrets" };
      }
      return { decision: "allow" };
    },
    "proc.onDone": async (ev) => {
      if (ev.exitCode !== 0 && ev.exitCode !== null) {
        await ctx.octoii.notify({
          title: `Proc failed (${ev.handle})`,
          body: ev.summary.slice(0, 160),
        });
      }
    },
  };
}
```

### 3.3 生命周期 Hooks 执行语义与单调安全律

| Hook | 触发时机 | 步数 / 内存上限 | 超时 / 异常行为 | 安全单调约束 |
| --- | --- | --- | --- | --- |
| `tool.before` | `Gate` 鉴权之后、工具执行之前 | `20,000 steps` / `8 MiB` | **Fail-Closed**：异常或超步数一律拒绝调用并上报诊断 | 仅允许 `allow` → `require_approval` → `deny` **单向收紧**，严禁绕过 `Gate` 或放宽被拒操作 |
| `tool.after` | 工具完成后 | `20,000 steps` / `8 MiB` | Fail-Open（记录插件错误诊断，不破坏主流程） | 只读观测，不可修改已持久化 `ProcEntry` 或签名回执 |
| `proc.beforeSpawn` | `Kernel::authorize` 之后、`ExecRouter` 启动前 | `20,000 steps` / `8 MiB` | **Fail-Closed**：异常则中止本次 spawn | 仅允许收紧 `budget`/`access_mode` 或追加白名单非敏感 `env`，严禁提权或修改目标 `workspace` |
| `proc.onDone` / `proc.onBlocked` / `session.onIdle` | 异步事件广播后 | `100,000 steps` / `16 MiB` | Fail-Open（隔离记录错误，不阻断其他插件与主循环） | 异步在 QuickJS 隔离工作池运行，所有副作用经 `Gate` 校验 |
| `session.beforeCompact` | 上下文压缩摘要前 | `50,000 steps` / `16 MiB` | Fail-Open（回退默认压缩逻辑） | 返回文本有界（≤ `8 KiB`）且做凭据扫描 |
| `schedules[name]` | `AutomationService` 定时触发 | `100,000 steps` / `16 MiB` | 记录 `Error` 运行回执，按 `MisfirePolicy` / `OverlapPolicy` 处理 | 0-Token 预检默认静默，仅显式调用 `notify` / `proc.spawn` 时产生外部效果 |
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
| `octoii-cli` | L3 | `octoii config check/get/set/schema/reload`、`octoii plugin list/check/approve/disable`（全部走 `octoii/v1` RPC 或纯 `octoii-protocol` 静态校验） | 零 `octoii-daemon`、零 `octoii-script` |
| **未来 Octara 0.8+ Native-First UI** | L2/L3 | 直接消费 `octoii-protocol::config` 的 JSON Schema 与 `octoii-host` 的 `PatchConfig` 能力渲染原生 Settings 面板与插件 Diff 审批弹窗 | 双向修改 `octoii.jsonc` 自动保留用户手写注释 |

**新增/收口的 `octoii/v1` RPC 契约（`octoii-protocol::rpc::RpcCall`）**：
- `GetConfig` → 返回合并后的有效 `OctoiiConfig`、来源追踪与 `ConfigDiagnostic` 列表；
- `PatchConfig { scope, pointer, value }` → 经无损 JSONC patch 校验并原子落盘，触发 `ObserveConfigEvents` 广播；
- `CheckConfig` / `ReloadConfig` → 执行全量 Schema + 插件干跑校验，Check-then-Swap；
- `ListPlugins` / `ApprovePlugin { plugin_id, source_digest, capabilities }` / `TogglePlugin { plugin_id, enabled }`；
- `ObserveConfigEvents` → 实时推送配置更新、插件状态变更与诊断消息（直接复用 RFC-0011 §6.2 取消 5s 轮询的推送流）。

---

## 7. 四阶段实施路线（Phase E1 – E4）与验收门禁

本 RFC 在 **RFC-0011 Wave 1–6 完成之后**按 4 个独立可编译、全绿提交的阶段推进：

### Phase E1：QuickJS-ng 引擎安全升级
- **交付**：
  - 将 `crates/octoii-script/vendor/quickjs-ng` 更新至 `v0.19.0+`（或锁定 `master@6ec23107+`），更新 `vendor/quickjs-ng/README.md`；
  - 在 `crates/octoii-script/build.rs` 开启引用计数饱和保护宏；
  - 扩展 `crates/octoii-script` 安全回归测试（覆盖 `Map/Set.clear` UAF、`FinalizationRegistry`、HashDoS 压力、对象属性/闭包上限、确定性 step 回放）。
- **门禁**：`cargo test -p octoii-script --all-features` 全绿；`cargo clippy -p octoii-script --all-targets -- -D warnings` 零告警。

### Phase E2：Layer 1 `octoii.jsonc` + JSON Schema + 无损 Patcher（彻底清退 `init.ts`）
- **交付**：
  - 在 `octoii-protocol` 实现 `jsonc`（扫描/strip/保注释 `patch_jsonc`）与 `config`（`OctoiiConfig` + `octoii.schema.json` 导出 + 明文凭据扫描）；
  - 在 `octoii-daemon::automation` 落地全局 + 仓库受限合并、单调权限收紧与 `GetConfig` / `PatchConfig` / `CheckConfig` / `ReloadConfig` RPC；
  - **物理删除**旧 `scripts/init.ts` 加载代码、`config.d.ts` 与全部旧注册测试（严格零兼容）。
- **门禁**：JSONC 保注释 patch 往返测试（覆盖行注释、块注释、尾逗号、嵌套插入、无效指针与原子回滚）全绿；恶意仓库提权/明文密钥拒绝黄金测试全绿；`tools/check_layers.py --slice3-exit` 全绿。

### Phase E3：Layer 2 `plugins/*.ts`、生命周期 Hooks 与精确审批闭环
- **交付**：
  - 实现插件自动发现（单文件 + 目录相对导入）、`octoii-plugin.d.ts` 自动生成、`ApprovedPluginRecord`（`RecordEnvelope`）与精确 Diff/能力审批；
  - 在 `octoii-daemon::automation` 专用 QuickJS 线程工作池内落地 `PluginHost` 与 7 类生命周期 Hooks（`tool.before/after`、`proc.beforeSpawn`、`proc.onDone/Blocked`、`session.onIdle/beforeCompact`、`schedules`、`tools`）；
  - 打通 Agent CodeMode 调用 `tools.plugin.<id>.<name>` 的双主体权限交集校验，以及 `tools.config.patch` / `tools.plugin.edit` 审批流。
- **门禁**：新增安全黄金用例：① 未审批仓库插件默认锁定 0 执行；② 插件改动 1 字节或扩权即失效重审；③ `tool.before` / `proc.beforeSpawn` 异常 fail-closed 且无法绕过 `Gate` 提权；④ 低权限 Agent 调用高权限插件工具被权限交集拦截；⑤ 100k-step 死循环插件被确定性中止且不阻塞并发 RPC（p99 < 50ms）。

### Phase E4：Layer 3 统一 MCP 声明、`secret-ref` 沙箱隔离与 CLI / 文档收尾
- **交付**：
  - 落地 `octoii.jsonc` `mcp` 节点解析、仓库级 `PendingApproval` 拦截、`secret-ref:<key>` 解析与本地 `stdio` MCP 强制经 `octoii-sandbox` 启动；
  - 补齐 `octoii config` / `octoii plugin` CLI 子命令；
  - 同步更新 `docs/ARCHITECTURE.md`、`docs/TOOLS.md` 与 `docs/rfcs/0008-memory-mesh-mobile-and-extensibility.md`（标注 §4.1–§4.2 已由 RFC-0012 取代）。
- **终态全量门禁**：
  - `cargo fmt --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace --locked` & `cargo test --workspace --all-features`
  - `python3 tools/check_layers.py --slice3-exit`
  - `cargo check --target aarch64-apple-ios -p octoii-core -p octoii-protocol -p octoii-storage -p octoii-runtime -p octoii-client -p octoii-host`
  - `cargo check --target aarch64-unknown-linux-gnu -p octoii-daemon -p octoii-cli -p octoii-host`
