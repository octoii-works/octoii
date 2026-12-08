# RFC-0013：极简多 Agent 编排内核与 `Mailbox` 协同规格（3 底座 + 4 Syscall）

- **状态**：Approved（按纯 Agent-OS 原则精简定稿，紧接 RFC-0011/RFC-0012 按 Phase O1–O4 落地，严格执行「零兼容、零遗留、零垫片」铁律）
- **日期**：2026-12-08
- **前置基线**：[RFC-0011](0011-non-ui-architecture-overhaul.md)（四层零倒挂 DAG、细粒度锁域与 `RecordEnvelope`）· [RFC-0012](0012-three-layer-extensibility-and-plugins.md)（`ToolRegistry` · `Trigger` · 无状态 CodeMode）
- **关联文档**：[ARCHITECTURE.md](../ARCHITECTURE.md) · [RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0005](0005-architecture-simplification-and-unification.md) · [RFC-0011](0011-non-ui-architecture-overhaul.md) · [RFC-0012](0012-three-layer-extensibility-and-plugins.md)

---

## 0. 铁律：零兼容、零遗留、零垫片

Octoii 处于 `0.0.1` 架构定型期。本 RFC 严格继承 [RFC-0005 §0](0005-architecture-simplification-and-unification.md)、[RFC-0011 §0](0011-non-ui-architecture-overhaul.md) 与 [RFC-0012 §0](0012-three-layer-extensibility-and-plugins.md)，恪守「**我们只是搭建 OS，凡是用户态 Agent 自己能解决的问题，内核一概不包办**」的极简准则。

**严格执行以下三条铁律（重复强调三遍，不得打任何折扣）：**

1. **零兼容、零遗留、零垫片**：严禁在内核中平行造出 `Subagent` / `WorkflowRun` / `SideChat` / `BackgroundJob` 等重复执行实体，严禁引入独立 Workflow 引擎、专用 `QuestionReactor` 状态机或 `workspace.merge` 包装层；一切执行实体归于唯一 `Proc` 树，一切通信与唤醒归于唯一 `Mailbox`。
2. **零兼容、零遗留、零垫片**：严禁为兼容各家外部 CLI 怪癖在编排内核堆积数十维 Capabilities 矩阵、隐式全历史上下文猜测裁剪器或过渡性适配垫片；编排核心只依赖极简 3 维驱动能力与显式 `Brief + Artifact` 契约。
3. **零兼容、零遗留、零垫片**：严禁打破权限单调衰减与审批直达人类红线；子 `Proc` 绝不可越父权、低权父绝不可杀被人类提权的子 `Proc`、任何 Agent 绝不可代人类批准 `Approval` / `Secret` / `Handoff`。

---

## 1. 第一性原理：Unix 级 3 底座 + 4 Syscall

剥离一切应由用户态 Agent 自主处理的应用逻辑（如何合并 git 冲突、如何向父提问、如何组织协作轮次），OS 内核**必须亲自担保**的只有 3 件事，对外只暴露 **4 个 Unix 级核心原语**：

```text
┌─────────────────────────────────────────────────────────────────────────┐
│ 用户态编排（零新内核概念：Agent 自主组合 / 无状态 CodeMode / Skill）       │
│   主从委派 · 并行分片 · Coder↔Reviewer 闭环 · Swarm 协作 · 定时流水线     │
├─────────────────────────────────────────────────────────────────────────┤
│ 内核 4 个 Unix 级 Syscall（注册到 RFC-0012 ToolRegistry）                 │
│   proc.spawn (fork/exec) · proc.send (write IPC) · proc.read · proc.stop│
├─────────────────────────────────────────────────────────────────────────┤
│ 内核 3 个不可让渡的 OS 底座                                               │
│   1. Proc 树 + Worktree 租约   所有权、Waiting 收敛、隔离目录建/交/回收    │
│   2. Mailbox IPC               唯一持久化信箱、合并唤醒与读即消费          │
│   3. Gate 安全边界             权限单调不增、总预算熔断、高危审批直达人类   │
└─────────────────────────────────────────────────────────────────────────┘
```

### 与 Octoii 现有底座的精准对齐

[crates/octoii-core/src/proc.rs](../../crates/octoii-core/src/proc.rs) 与 [crates/octoii-core/src/gate.rs](../../crates/octoii-core/src/gate.rs) 已自带 ~80% 骨架（`ProcRecord`、`spawned_by`、`depth`、`ProcBudget`、`ProcIsolation`、`AccessMode`、`WorkMode`、`BlockReason`、`Cascade`、`ProcClaims::attenuate`）。本 RFC 只需补齐 **3 个极轻增量**：
1. `ProcState::Waiting`（同轮派生子进程收敛态）；
2. 唯一持久化 `Mailbox`（只有 `Message` 与 `System` 两类信封 + 批量合并唤醒 + 读即消费）；
3. `Gate` 锁内 `assert_stoppable` 与 `Worktree` 极简租约回收。

---

## 2. 底座一：`Proc` 树与 `Worktree` 租约

### 2.1 拓扑即所有权（无额外概念）
- `spawned_by == None`：顶层独立会话（对用户直接可见，不阻塞任何其他进程）；
- `spawned_by == Some(parent_id)`：受托管子 `Proc`（默认折叠在父下方，受父 `ProcBudget` 约束，`depth = parent.depth + 1`；父 `proc.stop(Cascade::All)` 级联终止）。
- 需要后台独立跑且不让父等的任务，直接作为 `spawned_by == None` 的独立 `Proc` 启动（完成后可通过事件或消息通知），无需额外的 `Attached / Detached` 二元状态机。

### 2.2 唯一收敛态：`ProcState::Waiting`
在现有 `ProcState` 中仅增加一个非终态休眠变体：

```rust
// ProcState 新增变体：
ProcState::Waiting {
    /// 本轮派生的活跃子 Proc 集合；为空时表示等待任意新 Mailbox 信封。
    pending_children: BTreeSet<ProcId>,
}
```

**两条极简收敛规则**：
1. **同轮派生默认等齐，零 Token 休眠**：父 `Proc` 在同一轮 Turn 内连续 `proc.spawn` 出的全部子 `Proc` 自动归入 `pending_children`。父结束该轮 Turn 时进入 `Waiting`，不占模型连接、不轮询；当 `pending_children` 全部终结时，一次性打包所有未消费信封唤醒父。
2. **遇异常或来信立即打断提前唤醒**：只要任一子 `Proc` 主动给父发 `Message`（例如提问）、或触发 `System` 异常/阻塞通知（`Failed` / `Lost` / `ChildInterrupted` / `Blocked(Approval | Secret | NeedsHandoff)`），调度器**立刻打断等待**提前唤醒父，绝不傻等。

### 2.3 `Worktree` 极简租约闭环（内核只管租约，不管合并）
沿用 `ProcIsolation::Shared | Worktree { base_ref }`：
1. **建（Acquire）**：`Worktree` 模式下，内核基于父当前 `HEAD`（或 `base_ref`）原子创建隔离目录与分支 `octoii/wt/<short-id>`，严禁子 Agent 自行操作主 `.git`；
2. **交（Deliver）**：子 `Proc` 结束时，内核自动采集 `WorktreeDelivery { branch, worktree_path, base_commit, head_commit, diff_stat, patch_artifact }` 附入父 `Mailbox` 的退出通知；
3. **收（Reclaim）**：**合并、cherry-pick 与冲突裁决完全交给父 Agent 或人类用原生 git 处理**（内核绝不包办 `workspace.merge`）；子失败/取消/零改动时内核立即清理 worktree，有产出的 worktree 在 `proc.stop` / Session 归档 / `idle_ttl_secs` 到期后由内核兜底回收。

---

## 3. 底座二：`Mailbox`（唯一 IPC 与合并唤醒通道）

### 3.1 极简数据模型（仅 2 种信封）

彻底取消专用的 `Question` 冒泡状态机、取消 `ChildInterrupted` 专用协议、取消 `wake: bool` 与 `pair` 计数器：

```rust
pub struct MailboxEnvelope {
    /// 目标 Proc 邮箱内严格单调递增序号（从 1 开始）。
    pub seq: u64,
    pub to: ProcId,
    pub from: EnvelopeSender,        // Proc(ProcInstance) | Human | System
    pub kind: EnvelopeKind,
    /// 可选关联键（如子 ProcId），用于 proc.read 读即消费。
    pub correlation: Option<String>,
    /// 精简正文（硬上限 8 KiB，UTF-8 边界安全截断；大内容外置为 Artifact）。
    pub body: String,
    pub artifacts: Vec<ArtifactRef>,
    pub created_ms: u64,
    pub consumed_ms: Option<u64>,
}

pub enum EnvelopeKind {
    /// Agent 或人类发出的普通消息：
    /// • 子问父 = 子直接 proc.send(parent, "问题...") 后停下等回信
    /// • 父答子 = 父直接 proc.send(child, "答复...") 唤醒子
    /// • Swarm 协作 = 授权兄弟互调 proc.send(sibling, "...")
    Message,
    /// 内核发出的结构化生命周期通知（子退出+WorktreeDelivery / 子阻塞 / 子因重启中断 / 定时唤醒）。
    System { event: SystemEvent },
}

pub enum SystemEvent {
    ChildExited { child: ProcInstance, code: Option<i32>, delivery: Option<WorktreeDelivery> },
    ChildFailed { child: ProcInstance, reason: String },
    ChildBlocked { child: ProcInstance, reason: BlockReason },
    ChildInterrupted { child: ProcInstance },
    Wakeup { source: String },
}
```

### 3.2 三条投递不变量
1. **批量合并唤醒（零惊群）**：每次唤醒目标 `Proc` 时，将邮箱中当前全部未消费（`consumed_ms == None`）的 `Envelope` 打包为一次结构化批次输入投喂，Turn 接受后原子标记 `consumed_ms`。
2. **运行中平滑投递**：目标处于 `Running` 时，若驱动支持 `can_steer` 且为 `Message` 则尝试在线插话（被拒或不支持则留在邮箱），待本轮结束瞬间无缝进入下一轮。
3. **读即消费（Cursor Ack）**：父调用 `proc.read(child)` 读取到子终态结果时，内核自动将邮箱中 `correlation == child` 的未消费退出信封标记为 `consumed_ms = Some(now_ms)`，杜绝冗余唤醒。

---

## 4. 底座三：`Gate` 单调安全边界与总预算熔断

在 `KernelTransaction` 事务锁内强制执行 4 条硬不变量：

1. **权限与预算单调不增**：
   - `child.access_mode <= parent.access_mode`、`WorkMode::Plan` 不可派生 `Execute`、`child.capabilities ⊆ parent.capabilities`（沿用 `ProcClaims::attenuate`，`max_depth == 0` 自动剥离 `Capability::Spawn`）；
   - `child.budget` 严格受父剩余配额约束（`max_depth <= parent.max_depth - 1`，硬顶 `3`）。
2. **防低权父杀高权子（`assert_stoppable`）**：
   - `proc.stop(target, cascade)` 在锁内递归校验子树：若目标或任一后代已被人类提权超过调用方，直接拒绝（`GateError::Unauthorized`）。
3. **高危审批穿透直达人类（永不代批）**：
   - 子 `Proc` 触发 `BlockReason::Approval` / `Secret` / `NeedsHandoff` 时，**直接穿透推给人类 UI/CLI 处置**，任何父 Agent 绝无权代批；内核仅向父邮箱投递只读 `SystemEvent::ChildBlocked` 提示。
   - 业务歧义提问不再做内核专用状态机——子 Agent 自己用 `proc.send(parent, ...)` 问父，父自己判断回答还是继续问人。
4. **极简跨 Session 结构化通信与统一总预算防死循环**：
   - 彻底取消 `peer_messaging` 开关与「仅直接父子 / 直接兄弟 / 同 Session」拓扑限制：认证通过且具 `Capability::SendInput` 的 `Proc` 只要持有精确目标 `ProcInstance`，即可向**任意 Session / Workspace 内的其他 `Proc`** 递送带内核签注发送方（`from: EnvelopeSender::Proc(...)`）的结构化 `Mailbox` 信封；协作礼仪与汇报分工完全交由提示词 / Skill 引导；
   - **四条硬安全红线不松动**：① 跨 Session 或低权 `Mailbox` 仅以结构化信封投递给 `structured_events` Agent 驱动，**绝不可注入高权原生 PTY 原始按键流**（legacy `SendProc` 保持同 Session + `AccessMode` 防线）；② 继续校验 `ArtifactLink` 目标 Session 作用域防走私；③ `assert_stoppable` / 控制 / 配置 / 派生单调不增不变；④ **不发明专用消息对计数器**，防死循环统一由 `ProcBudget`（`max_turns` / `max_total_spawns` / `max_cost_micros`）兜底，需要封禁外发时走 RFC-0012 声明式 `PolicyRules`（`proc.send`）。

---

## 5. 极简 3 维驱动能力 + 4 个 Unix 级 Syscall

### 5.1 3 维驱动能力（零厂商特判）
编排层只读驱动的 3 个布尔能力：`can_steer`、`can_interrupt`、`structured_events`，彻底零 `if driver == ...`。

### 5.2 仅 4 个核心操作（注册到 RFC-0012 `ToolRegistry`）

| `ToolId` | 核心入参 | 语义 |
|---|---|---|
| `proc.spawn` | `{ brief, profile?, model?, driver?, isolation?, context?, budget?, access_mode?, name? }` | 异步派生子 `Proc`，立即返回 `{ instance, display_ref, worktree_branch? }`（默认 `ContextMode::Fresh + Brief`，拒绝隐式全历史裁剪） |
| `proc.send` | `{ target, body, artifacts?, steer?: bool }` | 向目标 `Mailbox` 投递带真实发送方来源的 `Message`（运行中按 `can_steer` 插话或排队；支持父子、兄弟及跨 Session 协作） |
| `proc.read` | `{ target, include_mailbox?: bool, tail_lines?: usize }` | 只读查询进程状态、最新摘要、Artifact 与 `WorktreeDelivery`（读到终态即自动消费对应退出信封） |
| `proc.stop` | `{ target, cascade?: bool, reason? }` | 带 `assert_stoppable` 锁内校验的终止（可选级联子树并清理其 worktree） |

### 5.3 四原语零成本组合全部高阶范式
- **主从 Subagent**：`proc.spawn(Shared)` → 结束 Turn 等 `Mailbox` 唤醒；
- **并行分片重构**：连调 N 次 `proc.spawn(Worktree)` → 等齐收到 N 份 `WorktreeDelivery` → 父自己用原生 git 合并/解冲突；
- **Coder ↔ Reviewer 闭环**：`coder = spawn(Worktree)` → `reviewer = spawn(Shared, diff)` → 有问题 `proc.send(coder, findings)` 原地续改；
- **Swarm 与跨会话协作**：通过提示词 / Skill 约定分工，任意同 Session 或跨 Session Agent 直接互调 `proc.send` + 共享 `Artifact`；
- **长周期定时/事件流水线**：用 RFC-0012 `Trigger`（cron / `proc.done`）自动 `proc.spawn`，必要时在无状态 CodeMode 脚本中并发编排。

---

## 6. 分层归属、崩溃恢复与分阶段落地（Phase O1–O4）

### 6.1 分层归属（严守 RFC-0011 四层 DAG）
- **`octoii-core` (L0)**：`ProcState::Waiting`、`MailboxEnvelope`、`SystemEvent`、`WorktreeDelivery`、`OrchestrationDriverCaps`、`Gate::assert_stoppable` 与 `StateVerifier` 纯校验；
- **`octoii-protocol` (L0)**：4 个 `proc.*` 工具 DTO 与只读进程树/Mailbox 投影 DTO；
- **`octoii-storage` (L1)**：版本化 `RecordEnvelope` 键空间（`proc_mailbox/<proc_id>/<seq>`、`proc_worktree/<proc_id>`）；
- **`octoii-daemon` (L2)**：`MailboxScheduler`（合并唤醒 + 读即消费）、`WorktreeManager`（建/交/回收）、重启恢复（严禁持锁做 I/O）。

### 6.2 重启恢复唯一规则
Daemon 启动扫描非终态 `Proc`：遗留 `Running` / `Starting` 标记为中断并向其父 `Mailbox` 投递 `SystemEvent::ChildInterrupted`；`Waiting` 且邮箱有未消费信封的 `Proc` 重新入唤醒队列；持久化 `Mailbox` 与 `Worktree` 租约完整保留，零复杂副作用重放分类表。

### 6.3 面向 Octara 0.8+ 原生 UI 的极简投影（只读，零编排逻辑）
1. 主会话流默认单行折叠显示活跃子 `Proc`（点击侧栏看详情与 Artifact）；
2. 任意深度子 `Proc` 触发 `Approval / Secret / NeedsHandoff` 时穿透弹卡；
3. Worktree 子任务完成后展示紧凑 diff 统计卡，合并与冲突裁决由父 Agent 或用户直接按原生 git 处理。

### 6.4 落地阶段与门禁（紧接 RFC-0011/RFC-0012 后）
- **Phase O1（L0 纯内核）**：`Waiting`、`MailboxEnvelope`、`assert_stoppable`、`ProcBudget` 熔断与确定性单测；
- **Phase O2（L0/L1 协议与存储）**：版本化 `Mailbox` / `WorktreeLease` 键空间与 4 原语 DTO；
- **Phase O3（L2 Daemon 调度与输入队列大一统）**：`MailboxScheduler`（合并唤醒、读即消费与跨 Session 投递）、`WorktreeManager`（建/交/回收）与重启 `ChildInterrupted` 恢复；**物理删除重复的 `QUEUED_INPUT` 与 `SCHEDULED_INPUT` 队列**，排队输入与定时唤醒全部收编进唯一 `Mailbox`；
- **Phase O4（整合、架构减负收口与黄金测试）**：接入 RFC-0012 `ToolRegistry`，并同步收掉最后两处历史冗余（从 Headless Daemon / `octoii.jsonc` 物理删除 UI 专属 `shortcuts`/`KeyChord` 收口为纯 3 键配置；从调度器物理删除 `ScheduleTarget::Script` 让 QuickJS 唯一服务于 Durable CodeMode）；补齐并行合并唤醒、子问父/跨 Session `proc.send`、Swarm 预算熔断、低权父无法杀提权子、Approval 穿透不可代批、重启恢复黄金测试。

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 tools/check_layers.py
```
