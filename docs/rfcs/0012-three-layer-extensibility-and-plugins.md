# RFC-0012：纯 Agent-OS 极简扩展规格（`Skill` · `Tool` · `Trigger` + Durable CodeMode + 极薄只读 `octoii.jsonc`）

- **状态**：Approved（按纯 Agent-OS 哲学彻底瘦身定稿，紧接 RFC-0011 Wave 1–6 按 Phase E1–E3 落地，严格执行「零兼容、零遗留、零垫片」铁律）
- **日期**：2026-12-08
- **前置基线**：[RFC-0011](0011-non-ui-architecture-overhaul.md)（四层零倒挂 DAG、细粒度锁域、`RecordEnvelope` 与 `octoii-sandbox`）
- **取代范围**：彻底取代 [RFC-0008 §4.1–§4.2](0008-memory-mesh-mobile-and-extensibility.md) 中的 `scripts/init.ts` 静态脚本配置方案
- **关联文档**：[ARCHITECTURE.md](../ARCHITECTURE.md) · [TOOLS.md](../TOOLS.md) · [RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0005](0005-architecture-simplification-and-unification.md) · [RFC-0011](0011-non-ui-architecture-overhaul.md) · [RFC-0013](0013-multi-agent-orchestration-and-mailbox.md)

---

## 0. 铁律：零兼容、零遗留、零垫片

Octoii 处于 `0.0.1` 架构定型期。本 RFC 严守「**我们只是在搭建 Agent-OS 内核，Agent 自己就是最聪明的用户态程序**」的第一性原理，坚决拒绝传统桌面 IDE 的重型插件框架包袱。

**严格执行以下三条铁律（重复强调三遍，不得打任何折扣）：**

1. **零兼容、零遗留、零垫片**：彻底物理删除旧 `scripts/init.ts`、`config.d.ts` 及相关加载/审批/测试路径，不保留任何兼容别名、双轨加载器或过渡垫片。
2. **零兼容、零遗留、零垫片**：**严禁自造私有 TypeScript 插件生态**——不引入 `plugins/*.ts` 私有 SDK、不写私有 ES Module 加载器、不生成 `octoii-plugin.d.ts`、不做同步 JS `before()` 钩子、不做 `on()` 专用插件工作池、不写词法级无损 `patch_jsonc` 编辑器、不提前往内核塞 `SceneRouter` / `RespondOverlay` 阻塞式 UI 协议。
3. **零兼容、零遗留、零垫片**：一切安全边界由唯一 `Gate` + 声明式 `policy` + `octoii-sandbox` 强制执行；严禁引入外部 Node/Bun 运行时、严禁自动 `npm install`、严禁在配置文件中存放明文密钥。

---

## 1. 第一性原理：纯 OS 级三原语 + 极简 Durable CodeMode

剥离传统编辑器插件平台的偶然复杂度后，用户和 Agent 扩展一个 Agent-OS 只需要 **3 个不可再分的 Unix 级概念** + **1 个确定性可重放工具编排求值器**：

```text
               ┌───────────────────────────────────────────────────────┐
               │      octoii.jsonc（极薄只读声明式装配 · Parse Only）     │
               │        mcp · triggers · shortcuts · policy            │
               │     (基础偏好/动态日程/密钥继续存 Siphon StateStore)    │
               └───────────────────────────┬───────────────────────────┘
                                           │ 静态解析 · 校验 · 热重载
       ┌───────────────────────────────────┼───────────────────────────────────┐
       ▼                                   ▼                                   ▼
┌─────────────────────┐         ┌─────────────────────┐         ┌─────────────────────┐
│ 1. Skill / Profile  │         │ 2. ToolRegistry     │         │ 3. Trigger          │
│ 教 Agent 怎么做      │         │ 给 Agent/人 新手脚   │         │ 什么事件自动起 Proc  │
│                     │         │                     │         │                     │
│ • skills/*.md       │         │ • Builtin 内核能力   │         │ • cron / interval   │
│ • agents/*.md       │         │ • 沙箱隔离 MCP/CLI   │         │ • proc.done / hook  │
│                     │         │                     │         │                     │
│ 零运行时·零私有SDK   │         │ 统一过 Gate Policy   │         │ 唯一动作：spawn Proc │
│ Agent 读懂即会执行   │         │ 3向投影：Agent / CLI │         │ (Command 或 Agent)  │
│                     │         │ / Key Chords        │         │ 复用唯一进程模型     │
└─────────────────────┘         └──────────┬──────────┘         └─────────────────────┘
                                           │
                                           ▼
                       ┌───────────────────────────────────────┐
                       │ octoii-script（极简 Durable CodeMode） │
                       │ QuickJS-ng v0.19+ 确定性步数/内存沙箱   │
                       │ • 解决工具爆炸：search_tools + execute │
                       │ • 解决工具编排：Promise.all + 跨审批/  │
                       │   跨重启确定性 Journal 重放             │
                       └───────────────────────────────────────┘
```

### 为什么这套设计远比“私有 TS 插件框架”更简单且更灵活？

| 需求场景 | 传统插件框架做法 | 本 RFC（纯 Agent-OS 做法） |
|---|---|---|
| 教 Agent 新的业务流程与规范 | 写 TS 插件包装 prompt 与步骤 | 写纯 Markdown **`skills/*.md` / `agents/*.md`**，零安全面、Agent 直接理解并灵活变通 |
| 给系统接入外部能力（GitHub / DB / 内部系统） | 受限于私有 JS 运行时子集与插件 SDK | 接标准 **MCP Server 或沙箱 CLI**，Rust/Python/Go/Shell 任意语言皆可，强制走 `octoii-sandbox` |
| 解决工具太多撑爆上下文 & 多工具并发聚合 | 无解，或硬写专用复合插件 | 保留 **`octoii-script` 极简 Durable CodeMode**（`search_tools` + 一次 `execute(js)` 并发编排，支持跨审批/跨重启确定性重放） |
| 定时巡检 / 事件响应 | 另建专用 JS 插件 OS 线程工作池 | **`Trigger` 统一触发 `proc.spawn`**（0-Token 沙箱 `Command` 或 `Agent`），零第二套执行模型 |
| 安全风控拦截 | 同步跑用户 JS `before()` 钩子 | **`Gate` 原生声明式 `policy` 规则**（路径/命令/权限上限），零 JS 延迟与异常风险 |
| UI 扩展 | 后台插件反向同步阻塞 UI 的 `overlay`/`pane`/`strip` RPC | 内核只输出**只读状态流 + 结构化 `Artifact`**，UI 层（未来 Octara 0.8+）纯消费渲染 |
| 配置文件编辑 | 手写词法级无损保注释 `patch_jsonc` 引擎 | 内核**只读解析 + 校验 + 热重载**；偏好在 `StateStore`，dotfiles 让用户或 Agent 直接编辑文本 |

---

## 2. 三大 OS 原语与 Durable CodeMode 规格

### 2.1 原语一：`Skill` / `Profile`（纯 Markdown 知识与角色）
- 沿用现有用户与仓库目录约定：`~/.octoii/skills/*.md`、`~/.octoii/agents/*.md` 以及 `<workspace>/.octoii/{skills,agents}/*.md`；
- 纯声明式文本，零可执行代码，不引入额外运行时或审批状态机；仓库级角色若引用高危权限仍严格受 `Gate` 与 `policy` 单调上限约束。

### 2.2 原语二：`ToolRegistry`（唯一能力总线 + 声明式 `Gate` Policy）
全系统所有可执行能力（内核 `Builtin` + 外部沙箱 `MCP` / `CLI` 工具）注册为统一 `ToolDescriptor`：

```rust
pub struct ToolDescriptor {
    /// 规范命名空间：<provider>.<name>（例：proc.spawn / mcp.github.list_prs）
    pub id: ToolId,
    pub title: String,
    pub description: String,
    pub source: ToolSource,           // Builtin | Mcp(McpServerId)
    pub callers: CallerMask,          // HUMAN | AGENT | SYSTEM
    pub required_caps: CapabilitySet, // 过唯一 Gate 校验
    pub input_schema: JsonSchema,
    pub output_schema: JsonSchema,
}
```

- **一处注册、三向投影**：
  1. **Agent 工具面**：通过极简 Durable CodeMode（`search_tools` + `execute`）按需发现并调用 `callers.contains(AGENT)` 的工具，避免上百个工具 Schema 撑爆上下文；
  2. **CLI（`octoii do <tool> [json]`）**：直接调用允许 `HUMAN` / `SYSTEM` 的工具，统一 `--json` 输出；
  3. **快捷键 / Key Chords**：`octoii.jsonc` 的 `shortcuts` 可绑定任意 `ToolId` + 可选静态 `args`。
- **声明式 `Gate` Policy（取代同步 JS `before()`）**：
  - 所有工具调用在 `Gate` 鉴权后过声明式 `PolicyRules`（支持精确/通配 `ToolId` 匹配与参数路径/前缀匹配）：
    - `deny`：直接拒绝（如禁止任何读工具访问 `**/.env`、`**/.env.*`）；
    - `require_approval`：强制转人类审批；
    - `max_access_mode` / `max_concurrent_children`：单调收紧上限；
  - 纯 Rust 确定性求值，零脚本执行延迟，零异常逃逸。
- **隔离外部 MCP Server**：
  - `octoii.jsonc` `mcp` 节点支持 `stdio` 与 `streamable_http`；
  - `env`/`headers` 严禁明文密钥，仅允许 `"secret-ref:<key>"`（运行时由 daemon 从 `Volume::Secrets`/`CredentialStore` 注入且 `ZeroizeOnDrop`）；
  - 本地 `stdio` MCP 强制经 `octoii-sandbox` 启动（`env_clear` + 白名单 env + 默认 `workspace_access: "none"` 与 `network: false` + 进程组退出回收）；
  - 仓库级 `.octoii/octoii.jsonc` 声明的 `mcp` 默认锁定为 `PendingApproval`，禁止静默拉起，须经人类确认命令与沙箱策略后激活。

### 2.3 原语三：`Trigger`（事件/时钟 → 统一 `proc.spawn`）
将定时巡检与事件响应统一收敛为一条极简规则：**触发条件命中 → 启动一个标准 `Proc`**（完全复用既有事务型 `Alarm → Outbox → ReadyDelivery` 与 `Proc` 生命周期/预算/沙箱）：

- **触发源**：
  - 时钟：`cron:<expr>`（带 `tz`、`misfire`、`overlap`）、`interval:<dur>`（地板 ≥ 60s）、`once:<rfc3339>`；
  - 系统事件：`proc.done`、`proc.blocked`、`session.idle`、`webhook:<signer>`；
- **触发目标（仅两种标准 `ProcKind`）**：
  - `kind: "command"`：0-Token 沙箱命令（例如跑检测脚本，有异常时由脚本调 `octoii do` 或退出码通知）；
  - `kind: "agent"`：直接以指定 `profile` + `prompt` 启动一个受 `Gate` 和 `ProcBudget` 约束的 `Proc`。
- **防炸护栏**：仓库级 `triggers` 默认不自动激活，须人类显式确认；单触发器受 `overlap: skip_if_running` 与并发上限约束。

### 2.4 `octoii-script`：极简 Durable CodeMode 求值器（QuickJS-ng v0.19+）
`octoii-script` 收缩为**单段脚本的确定性沙箱求值器**，结合 daemon 侧极薄持久化结算日志实现**跨审批暂停与跨 Daemon 重启的 Durable Replay**，只服务于 Agent CodeMode 的两大核心价值：
1. **解决工具爆炸**：Agent 先 `search_tools(query)` 查到目标工具签名，再在 `execute(code)` 里直接调用 `await tools.<ns>.<name>(args)`，不必在每轮 Prompt 全量注入全部工具定义；
2. **解决工具灵活编排与中断续跑**：Agent 在单轮内写几行 `Promise.all` / `filter` / `map` 并发调用多个工具并裁剪聚合结果，只把紧凑摘要（≤ `20 KiB`）返回给模型；遇到人工审批暂停或 daemon 重启时，已完成的外部工具调用零重复执行。

- **VM 层硬收缩边界（Phase E1）**：
  - 仅支持单段脚本输入求值，**移除**多文件 `ModuleLoader`、插件注册表、跨代 `continue_as_new`/`state` 与 `config.rs` 等所有插件宿主代码；
  - 严格保留确定性步数/内存/调用次数硬上限（`100,000 steps` / `16 MiB` / `32 tool calls`），每次 `tools.*` 回调均严格走 `Gate` 且权限为调用方 `caller_claims`（零提权）；
  - 完整保留确定性重放原语：宿主注入 `start_time_ms` / `resume_time_ms`、宿主 `seed`（`xoshiro256**` 确定性 `Math.random`）、确定性步数计数、批量原子 `Script::settle` 与带 `effect_id` 的 `RejectedDetails`；
  - **QuickJS-ng 安全升级（Phase E1）**：将 `crates/octoii-script/vendor/quickjs-ng` 从 `v0.18.0` 升级至 `v0.19.0+`（或 `master@6ec23107+`），纳入 UAF / `CallSite.getFunction()` / HashDoS 修复，并在 `build.rs` 开启 `QJS_ENABLE_REF_COUNT_SATURATION=1`（`#1956`）。
- **宿主侧 Durable Replay 协议（Phase E3，极简日志 · 零 v4 `tool_contract` 膨胀）**：
  - **持久化重放日志（`CodeModeJournal`）**：经统一 `RecordEnvelope` 写入所属 Session 卷，强绑定 `(session_id, proc_id, instance_gen, run_id)`，仅包含 3 类最小记录：
    1. `Header`（启动前先落盘）：`source`（≤ `64 KiB`）、`seed`、`start_time_ms`、`search_catalog_digest`（锁定同步 `search()` 快照防止工具目录变动导致重放分叉）；
    2. `SettlementBatch`（每批工具返回后**先落盘再喂给 VM**）：`batch_seq`、`resume_time_ms` 及该批每个 `call_id` 经上限裁剪后的 `Fulfilled` / `Rejected` / `RejectedDetails` 结算结果；
    3. `Terminal`（终态落盘后立即或随终态提交回收）：`Returned` / `Failed` / `Aborted`——终态结果写入 `ProcEntry` 后立即清理 `CodeModeJournal` 本体，避免瞬态日志累积。
  - **跨审批续跑**：某次 `tools.*` 触发人工审批（含声明式 `PolicyRules::require_approval`）时挂起为 `Suspended(ticket_id)`；人类签批（approve/deny）后，daemon 从 `CodeModeJournal` 重放已结算批次（前置工具零重复执行），将签批后的真实执行结果或拒绝错误落盘为该 `call_id` 的 `Settlement` 后继续跑完后续脚本。
  - **跨重启恢复与防双写（Fail-Closed）**：daemon 重启恢复未终结 `CodeModeJournal` 时，已落盘批次直接重放；崩溃时在途（in-flight）的非幂等工具调用若无法按 `effect_id` 证实已提交回执，严格注入结构化 `RejectedDetails`（`status: "unknown", effect_id` → JS `ToolError`），严禁静默重发造成双写；重放期严格比对每步 `Waiting(calls)` 的 `(call_id, function, arguments)`，若发生确定性漂移立即 fail-closed 中止。

---

## 3. 极薄只读装配表（`octoii.jsonc`）

基础用户偏好、动态日常提醒与密钥继续留在 **Siphon `StateStore`**（跨设备 E2EE 同步）。`octoii.jsonc` 仅保留 **4 个纯声明顶层键**，内核**只读解析、校验与热重载（Check-then-Swap）**，不实现复杂的词法级保注释回写引擎：

```jsonc
{
  "$schema": "./schemas/octoii.schema.json",
  "version": 1,

  // 1. 外部隔离 MCP 工具源（凭据仅允许 secret-ref）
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

  // 2. 事件与定时触发器（唯一动作：启动标准 Proc）
  "triggers": [
    {
      "id": "morning-check",
      "on": "cron:0 9 * * 1-5",
      "tz": "Asia/Shanghai",
      "proc": { "kind": "command", "program": "cargo", "args": ["check", "--workspace"] }
    }
  ],

  // 3. 快捷键与 Key Chords（指向任意 ToolId，null 解绑）
  "shortcuts": [
    { "chord": "ctrl+space>g", "tool": "mcp.github.list_prs", "args": { "state": "open" } }
  ],

  // 4. 声明式 Gate 风控与上限（仓库级只允许严格单调收紧）
  "policy": {
    "max_access_mode": "auto",
    "max_concurrent_children": 6,
    "deny_tools": [
      { "tool": "*.read", "path_glob": "**/.env*" }
    ]
  }
}
```

**加载优先级与安全护栏**：
- 合并顺序：内置默认值 → `~/.octoii/octoii.jsonc` → `<workspace>/.octoii/octoii.jsonc`；
- 仓库级 `mcp` / `triggers` 绝不静默激活（标 `PendingApproval` 待人类确认）；仓库级 `policy` 仅允许单调收紧（`min` / 并集追加 `deny_tools`）；全层扫描明文密钥并立即拒绝；
- 启用 `#[serde(deny_unknown_fields)]`、单文件 ≤ `256 KiB`、`MAX_MCP_SERVERS = 32`、`MAX_TRIGGERS = 32`、`MAX_SHORTCUTS = 128`；热重载校验失败保留 Last-Known-Good 并通过 `ObserveConfigEvents` 广播诊断。

---

## 4. 与 RFC-0011 四层 DAG 的极简归属

| Crate | 层级 | 本 RFC 职责 | 严守边界 |
|---|---|---|---|
| `octoii-protocol` | L0 | `ToolDescriptor` / `TriggerSpec` / `PolicyRules` / `OctoiiConfig`（4 键 + Key Chord 校验 + JSON Schema）+ 轻量只读 `parse_jsonc` | 纯叶 crate：零 I/O、零 `tokio`、零 `octoii-script`、无 `patch_jsonc` |
| `octoii-script` | L0 | QuickJS-ng v0.19+ 安全升级 + 纯单段确定性 CodeMode 求值器（宿主时钟/随机种子/步数/原子结算） | 纯 VM 叶 crate：零 `octoii-core`、零插件加载器、零直接 FS |
| `octoii-daemon` | L2 | 唯一 `ToolRegistry`（Builtin + 沙箱 MCP + Durable CodeMode `CodeModeJournal` 与 `search_tools`/`execute`）、声明式 `Gate` Policy 求值、`Trigger` → `Proc` 派发、`ConfigLoader`（只读热重载 + `PendingApproval`） | 物理删除 `scripts/init.ts`；绝不持锁跨 QuickJS 或磁盘 I/O |
| `octoii-host` | L2 | 订阅 `ObserveConfigEvents`，暴露 `ListTools` / `RunTool` / `GetConfig` / `ReloadConfig` / `ApproveWorkspaceConfig` | 零 `octoii-script`、零 `octara*` |
| `octoii-cli` | L3 | `octoii do <tool> [json]`、`octoii config check/show/schema/reload`、`octoii mcp list/approve`（全量 `--json` + `--skill`） | 零 `octoii-daemon`、零 `octoii-script` |

---

## 5. 三阶段实施路线（Phase E1 – E3）与验收门禁

本 RFC 紧接 **RFC-0011 Wave 1–6** 按 3 个干净原子阶段推进（比旧插件方案体量缩减 >60%）：

### Phase E1：QuickJS-ng 安全升级 + 收缩为纯无状态 CodeMode
- 升级 `crates/octoii-script/vendor/quickjs-ng` 至 `v0.19.0+`（或 `master@6ec23107+`），开启 `#1956` 引用计数饱和宏，补齐 UAF / HashDoS / 确定性步数测试；
- 物理移除 `octoii-script` 的多模块加载与跨调用状态，同时删除唯一依赖旧加载器的 `scripts/init.ts` 注册、审批、持久记录、声明文件与客户端入口；
- **门禁**：`cargo test -p octoii-script --all-features` 与 `cargo clippy -p octoii-script --all-targets -- -D warnings` 全绿。

### Phase E2：只读 `octoii.jsonc` + 声明式 `Gate` Policy
- 在 `octoii-protocol` 落地 `ToolDescriptor` / `TriggerSpec` / `PolicyRules` / 4 键 `OctoiiConfig` / Key Chord 冲突校验 / 只读 `parse_jsonc` / `octoii.schema.json`；
- 在 `octoii-daemon` 落地全局 + 仓库受限合并、明文密钥拒止、Check-then-Swap 热重载与 `Gate` 声明式 `PolicyRules` 求值；
- 新装配数据通过已认证的 `ObserveConfigEvents` 发布；旧脚本配置已在 E1 随模块加载器移除；
- **门禁**：仓库提权/明文密钥/未审批 `mcp`/`triggers` 阻断黄金测试 + `tools/check_layers.py --slice3-exit` 全绿。

### Phase E3：唯一 `ToolRegistry`（Builtin + 沙箱 MCP + Durable CodeMode）+ `Trigger → Proc` + CLI
- 落地唯一 `ToolRegistry`、本地 `stdio` MCP 强制走 `octoii-sandbox` + `secret-ref:<key>` 注入、`search_tools` + `execute` 闭环；
- 落地极简 `CodeModeJournal`（Session 卷 `RecordEnvelope`），打通**跨人工审批暂停续跑**、**跨 Daemon 重启确定性重放（已结算零重放 + 在途不可判定副作用 fail-closed `ToolError(unknown, effect_id)` + 漂移检测）**与**终态即时回收 Journal**，附黄金回归测试；
- 落地 `Trigger` 统一派发到标准 `Proc`（`Command` / `Agent`），复用既有 `Alarm → Outbox` 与 `ProcBudget`；
- 落地 `octoii do <tool> [json]`、`octoii config check/show/schema/reload` 与 `--skill`，同步更新 `docs/ARCHITECTURE.md` 与 `docs/TOOLS.md`；
- **终态门禁**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace --locked`、`python3 tools/check_layers.py --slice3-exit`、iOS & Linux 交叉编译全绿。
