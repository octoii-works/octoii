# RFC-0013：极简多 Agent 编排内核与 `Mailbox` 协同规格（4 正交原语 + 5 统一操作）

- **状态**：Approved（架构与边界规则已定稿，紧接 RFC-0011/RFC-0012 按 Phase O1–O4 落地，严格执行「零兼容、零遗留、零垫片」铁律）
- **日期**：2026-12-08
- **前置基线**：[RFC-0011](0011-non-ui-architecture-overhaul.md)（四层零倒挂 DAG、细粒度锁域与 `RecordEnvelope`）· [RFC-0012](0012-three-layer-extensibility-and-plugins.md)（`CommandRegistry` · `RuleBus` · `SceneRouter` + QuickJS-ng CodeMode）
- **关联文档**：[ARCHITECTURE.md](../ARCHITECTURE.md) · [RFC-0001](0001-agent-os-proc-kernel.md) · [RFC-0005](0005-architecture-simplification-and-unification.md) · [RFC-0011](0011-non-ui-architecture-overhaul.md) · [RFC-0012](0012-three-layer-extensibility-and-plugins.md)

---

## 0. 铁律：零兼容、零遗留、零垫片

Octoii 处于 `0.0.1` 架构定型期。本 RFC 严格继承 [RFC-0005 §0](0005-architecture-simplification-and-unification.md)、[RFC-0011 §0](0011-non-ui-architecture-overhaul.md) 与 [RFC-0012 §0](0012-three-layer-extensibility-and-plugins.md)，以**最小正交原语集**构建简单、灵活、高抽象的多 Agent 编排内核。

**严格执行以下三条铁律（重复强调三遍，不得打任何折扣）：**

1. **零兼容、零遗留、零垫片**：严禁在内核中平行造出 `Subagent` / `WorkflowRun` / `SideChat` / `BackgroundJob` 等重复执行实体，严禁引入独立的重型 Workflow 引擎或 4 套平行唤醒队列；一切执行实体归于唯一 `Proc` 树，一切跨 Agent 通信与唤醒归于唯一 `Mailbox`。
2. **零兼容、零遗留、零垫片**：严禁为兼容各家外部 CLI 怪癖在编排内核堆积数十维 Capabilities 矩阵、隐式全历史上下文猜测裁剪器或过渡性适配垫片；编排核心只依赖极简 3 维驱动能力与显式 `Brief + Artifact` 契约。
3. **零兼容、零遗留、零垫片**：严禁打破权限单调衰减与审批直达人类红线；子 `Proc` 绝不可越父权、低权父绝不可杀被人类提权的子 `Proc`、任何 Agent 绝不可代人类批准 `Approval` / `Secret` / `Handoff`。

---

## 1. 第一性原理：4 个正交内核原语 + 5 个统一操作

### 1.1 为什么拒绝重型编排器

工业界重型多 Agent 编排器（例如套壳管理 10+ 外部闭源 CLI + 独立 Workflow 引擎的架构）往往因为把「业务编排范式」硬编码进内核、又把「驱动怪癖」泄漏进状态机，导致单个编排器膨胀到数万行代码。

剥离偶然复杂度后，多 Agent 编排真正不可再分的本质问题只有 4 个：**所有权拓扑、异步唤醒、工作区隔离、安全边界**。将它们收敛为 4 个严格正交的内核原语：

```text
┌─────────────────────────────────────────────────────────────────────────┐
│ 上层编排范式（零新内核概念：Agent 自主组合 / QuickJS CodeMode / 插件模板）  │
│   主从 Subagent · 并行 Map-Reduce · Coder↔Reviewer 闭环 · Swarm · 流水线  │
├─────────────────────────────────────────────────────────────────────────┤
│ 内核统一操作面（注册到 RFC-0012 CommandRegistry，四向自动投影）            │
│   proc.spawn · proc.send · proc.await · proc.inspect · proc.stop        │
├─────────────────────────────────────────────────────────────────────────┤
│ 内核 4 个不可约正交原语（Single Source of Truth）                         │
│   1. Proc 树      唯一执行单元、父子所有权与极简状态机（含 Waiting）        │
│   2. Mailbox      唯一跨 Agent 通信、异步合并唤醒与游标确认通道            │
│   3. Workspace    Shared / Worktree 两档原子隔离 + 显式 Brief / Artifact │
│   4. Gate         权限单调不增 + Question 冒泡父 / Approval 直达人类       │
└─────────────────────────────────────────────────────────────────────────┘
```

### 1.2 与 Octoii 现有底座的精准对齐

[crates/octoii-core/src/proc.rs](../../crates/octoii-core/src/proc.rs) 与 [crates/octoii-core/src/gate.rs](../../crates/octoii-core/src/gate.rs) 已具备约 **80%** 的骨架：
- 已有：`ProcRecord`（`spawned_by`、`depth`、`ProcBudget`）、`ProcIsolation(Shared | Worktree)`、`AccessMode(ReadOnly < Ask < Auto < Full)`、`WorkMode(Execute | Plan)`、`BlockReason(Approval | Question | Secret | Terminal | Quota | Budget)`、`WaitMode(Any | All)`、`Cascade(No | All)`、`ProcClaims::attenuate`、`ContextMode(Fresh | Resume | Fork | Handoff)`；
- 已有（RFC-0012）：`CommandRegistry`、`RuleBus(before / on)`、QuickJS-ng CodeMode。

本 RFC 不推翻已有原语，而是在此基础上补齐最后 **3 块核心拼图**：
1. 唯一 **`Mailbox`** 抽象与批量合并唤醒调度器；
2. **`ProcState::Waiting`** 子任务收敛态与 **`Question` 自动冒泡 / `Approval` 穿透**规则；
3. **`Worktree` 交付与回收闭环** + 权限单调锁内防越权终止（`assert_stoppable`）。

---

## 2. 原语一：`Proc` 树与极简状态机

### 2.1 拓扑即所有权

一切思考或执行实体均为 `ProcRecord`，不再区分 Thread / Subagent / WorkflowRun / SideChat：

- `spawned_by == None`：顶层会话 `Proc`（默认直接呈现在主会话视图）；
- `spawned_by == Some(parent_id)`：受托管子 `Proc`（默认折叠在父 `Proc` 进程树下，受父 `ProcBudget` 约束，`depth = parent.depth + 1`）；
- 同一 `SessionId` 下的全部 `Proc` 构成一棵以顶层 `Proc` 为根的进程树。

### 2.2 补齐 `ProcState::Waiting` 收敛态与 `Attached / Detached` 生命周期

在现有 `ProcState`（`Starting | Running | Blocked | NeedsHandoff | Idle | Exited | Failed | Lost | Unknown`）中增加清晰的非终态休眠状态，并在 `SpawnRequest` 上增加极简生命周期模式：

```rust
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum ProcLifecycle {
    /// 默认：计入父 Proc 的 WaitingChildren 收敛集合，并随父 Cascade::All 级联终止。
    #[default]
    Attached,
    /// 后台独立：不阻塞父 Turn 收敛（父结束 Turn 即可回到 Idle 交还控制权给用户），
    /// 完成后仍可向父 Mailbox 投递通知，且仍受根 Session 预算与权限单调约束。
    Detached,
}

pub enum WaitReason {
    /// 自身 Turn 已结束，正等待本轮派生的 Attached 子 Proc 收敛回传。
    Children { pending: BTreeSet<ProcId>, mode: WaitMode },
    /// 显式等待外部事件（定时 Alarm / 兄弟 Proc 消息）。
    Mailbox,
}

// ProcState 新增变体：
ProcState::Waiting { reason: WaitReason }
```

**核心收敛不变量**：
1. **同轮派生默认等齐 `All`（零防抖延迟、零重复唤醒）**：父 `Proc` 在同一轮 Turn 内连续 `spawn` 出的全部 `Attached` 子 `Proc` 自动归入同一等待集合 `pending`，默认采用 `WaitMode::All`（等齐该批全部子完成才一次性合并唤醒父）；父可在 `proc.spawn` 时显式声明 `wake: WaitMode::Any` 覆盖为首到即醒。
2. **异常与阻塞立即打断提前唤醒（Interrupt-on-Urgent）**：即使处于 `WaitMode::All`，只要 `pending` 中任一子 `Proc` 触发 **`Question` / `Failed` / `Lost` / `ChildInterrupted` / `Blocked(Approval | Secret | NeedsHandoff)`**，调度器**立即打断等待**并携带当前所有未消费信封提前唤醒父，绝不因某个子异常卡住而全批傻等。
3. **后台独立子任务不阻塞交还用户**：`lifecycle: ProcLifecycle::Detached` 的子 `Proc` 不进入 `pending` 集合；父 Turn 结束时若仅剩 `Detached` 子任务，父直接进入 `Idle` 把控制权还给用户，该子任务未来结束时仍正常投递 `TaskResult` 到父 `Mailbox`。
4. **零 Token 休眠与级联终止**：处于 `Waiting` 的 `Proc` 不占模型连接、不轮询；调用 `proc.stop(target, Cascade::All)` 时，先在事务锁内校验整棵待停子树满足权限单调不增（详见 §5.1），通过后自顶向下递归终止全部非终态 `Attached` 后代（显式指定目标时可终止 `Detached` 进程）并回收其 `Worktree` 租约与挂起提问。

---

## 3. 原语二：`Mailbox`（唯一通信、异步唤醒与游标确认总线）

### 3.1 数据模型

彻底用单一 `Mailbox` 收口所有跨 Agent 结果回传、中途纠偏、子问父答、崩溃通知与定时唤醒：

```rust
pub struct MailboxEnvelope {
    /// 目标 Proc 邮箱内严格单调递增序号（从 1 开始）。
    pub seq: u64,
    pub to: ProcId,
    pub from: EnvelopeSender,
    pub kind: EnvelopeKind,
    /// 可选关联键（如子 ProcId 或 Question request_id），用于幂等去重与自动消解。
    pub correlation: Option<String>,
    /// 精简摘要正文（硬上限 8 KiB；长内容必须外置为 Artifact）。
    pub body: String,
    /// 产出物引用（diff、报告、日志、分支指针），按需读取，不撑爆父上下文。
    pub artifacts: Vec<ArtifactRef>,
    pub created_ms: u64,
    /// 已被目标 Proc 唤醒消费或通过 proc.inspect 主动确认读取的时间戳。
    pub consumed_ms: Option<u64>,
}

pub enum EnvelopeSender {
    Proc(ProcInstance),
    Human,
    System { source: String }, // cron / rule / recovery
}

pub enum EnvelopeKind {
    /// 子 Proc 到达终态（Exited / Failed / Lost）后由内核自动投递。
    TaskResult { child: ProcInstance, outcome: TaskOutcome, delivery: Option<WorktreeDelivery> },
    /// 任意合法主体向目标 Proc 发送的普通协作/纠偏消息。
    /// `wake = false` 用于只读回执/状态同步，写入 Mailbox 但不唤醒休眠目标（防客套死循环）。
    Message { wake: bool },
    /// 子 Proc 进入 Blocked(Question) 时由内核自动向父投递（强制紧急唤醒）。
    Question { child: ProcInstance, request_id: String },
    /// 子 Proc 因宿主机重启中断，由内核恢复流程自动投递（强制紧急唤醒）。
    ChildInterrupted { child: ProcInstance },
    /// 定时或规则引擎唤醒事件。
    Wakeup,
}
```

### 3.2 四条核心投递与唤醒不变量

1. **永远异步 + 零轮询**：
   - `proc.spawn` 只完成准入与异步启动并立即返回 `ProcInstance`，绝不在工具调用内长时间占线轮询；
   - 父 `Proc` 可连续 `spawn` 多个子任务后结束当前 Turn，自动转入 `Waiting`，等 `Mailbox` 投递结果后自动唤醒。
2. **天然批量合并与紧急打断（Coalescing + Interrupt-on-Urgent）**：
   - 当目标 `Proc` 处于 `Waiting(Children { pending, mode })` 时：
     - `WaitMode::All`（默认）：每个 `TaskResult` 先写入 `Mailbox` 并从 `pending` 移除，待 `pending` 清空瞬间一次性打包本批所有未消费 `Envelope` 唤醒父；
     - `WaitMode::Any` 或收到任意紧急信封（`Question` / `Failed` / `Lost` / `ChildInterrupted` / 子进入 `Blocked(Approval | Secret | NeedsHandoff)`）：**立即打断等待**，打包当前全部未消费 `Envelope` 唤醒父；
   - 当目标 `Proc` 处于 `Idle` 或 `Waiting(Mailbox)` 且收到 `wake != false` 的信封时，立即合并当前全部未消费 `Envelope` 为单次结构化输入唤醒，并在 Turn 接受输入后原子标记这批 `Envelope` 的 `consumed_ms`。
   - **运行中投递策略**：若目标 `Proc` 当前为 `Running`：
     - 驱动支持 `can_steer` 且消息为 `EnvelopeKind::Message { wake: true }` → 走在线插话（失败或拒绝则保留未消费状态，等当前 Turn 结束自动合并唤醒）；
     - 否则留在 `Mailbox`，待当前 Turn 结束瞬间无缝进入下一轮，零丢包。
3. **读即已消费（Cursor Ack）**：
   - 若父 `Proc` 在被唤醒前通过 `proc.inspect(child)` 读取了该子 `Proc` 的终态摘要，内核同步将 `correlation == child` 的未消费 `TaskResult` 标记 `consumed_ms = Some(now_ms)`，防止已手动读取的结果再触发一次多余唤醒。
   - 同理，一旦子 `Proc` 的 `Question` 被解答或子 `Proc` 终止，内核自动消解父 `Mailbox` 中对应 `Question` 未消费信封。
4. **有界正文 + Artifact 外置**：
   - `MailboxEnvelope.body` 严格限制 ≤ `8 KiB`（在 UTF-8 字符边界截断并标注截断标志），子 Agent 产生的完整日志、长报告、大 diff 全部落盘到 Session Artifact Store，信封中只传 `ArtifactRef` 指针，保护父上下文窗口不被子过程噪音淹没。

### 3.3 `proc.await` 的极简语义（防失联、零升级状态机）

- `proc.await(targets, mode: WaitMode::Any | All, timeout_ms?)` 主要面向 **QuickJS CodeMode / 脚本编排**（以及确实需要单轮内短等结果的高级场景）；
- 底层只需在内存中监听目标 `Proc` 的状态变更通知：
  - 满足 `Any` / `All`、或任一目标进入 `Blocked(Approval | Secret | NeedsHandoff)`、或达到 `timeout_ms` 时立即返回当前快照；
  - 若读到终态则按「读即已消费」推进对应 `TaskResult` 游标；
  - 若因 `timeout_ms` 提前返回，未完成的子 `Proc` 在未来结束时**仍照常往父 `Mailbox` 投递 `TaskResult`**——因此绝不会因超时而失联，完全不需要单独设计 `settled_only → always` 的复杂唤醒升级协议。

---

## 4. 原语三：`Workspace` 两档隔离与 Worktree 交付闭环

### 4.1 两档隔离与显式上下文契约

- **`ProcIsolation::Shared`**（默认）：复用父 `Proc` 当前工作目录，适用于只读调研、代码审查、单写者串行分步任务。
- **`ProcIsolation::Worktree { base_ref }`**：用于并行修改代码、跑测试、构建隔离分支。
  - **内核原子创建**：由 `octoii-daemon` 基于父当前 `HEAD`（或显式 `base_ref`）在托管目录创建独立 git worktree 与临时分支 `octoii/wt/<proc-short-id>`，**严禁**让 Agent 通过 shell 自行 `git worktree add`。
- **显式 `Brief` 优先**：
  - 父 → 子默认 `ContextMode::Fresh` + 结构化 `Brief`（目标、验收标准、约束、只读文件/Artifact 指针）；仅在显式需要延续上下文时使用 `ContextMode::Fork`；
  - 彻底放弃隐式猜测裁剪跨 Provider 全量历史的重型 `ContextHandoff` 引擎。

### 4.2 Worktree 四步交付闭环

```text
Acquire（基于父 HEAD 原子建 worktree）
   │
   ▼
Execute（子 Proc 在隔离目录内编码、测试、可选本地 commit）
   │
   ▼
Deliver（子结束时内核自动采集 WorktreeDelivery 附入父 Mailbox）
   │   • branch / base_commit / head_commit / dirty_files / diff_stat
   │   • 完整 patch 落盘为 ArtifactRef
   ▼
Settle（合入权永远归父或人类：workspace.merge / workspace.discard → 自动回收目录与租约）
```

- **并行合入与冲突裁决规则**：
  - 提供唯一结算命令对 `workspace.merge { child, dry_run?: bool, strategy?: FastForward | ThreeWay | Squash }` 与 `workspace.discard { child }`（仅父 `Proc` 或人类可调用，过 `Gate` 校验）；
  - `dry_run: true` 在临时索引预检是否可无冲突合入并返回冲突文件列表，零污染父工作区；
  - 无冲突时原子合入父分支并自动执行 `git worktree remove --force` 与临时分支清理；
  - **遇冲突绝不破坏父工作区、绝不让子在隔离目录盲改**：直接返回结构化 `{ conflicted_files, base_commit, child_commit, diff_artifact }`，由父 Agent（或父专门派出的 `resolver` 子 `Proc`）在父分支干净裁决冲突后，再调 `workspace.discard(child)` 释放租约。
- **自动清理防泄漏**：
  - 子 `Proc` 失败、被 `stop` 取消、或产出零改动且超过 `idle_ttl_secs` 时，内核自动执行 `git worktree remove --force` 与临时分支清理；
  - 有未合入改动的 worktree 保留到父或人类显式 `Settle`（或整棵 Session 归档/清理）后回收。

---

## 5. 原语四：`Gate` 单调安全边界与分层冒泡

### 5.1 权限单调不增（Monotonic Attenuation + 锁内复核）

在 `KernelTransaction` 事务锁内对每一次 `proc.spawn`、`proc.send`、`proc.stop` 强制执行 4 条硬不变量：

1. **访问级别不增**：`child.access_mode <= parent.access_mode`（`ReadOnly < Ask < Auto < Full`）；若未显式指定且 `inherit_access == true`，继承父级并向下对齐到目标驱动支持的上界。
2. **工作模式不增**：父为 `WorkMode::Plan` 时，子不可提权为 `WorkMode::Execute`。
3. **能力集取交集**：沿用 `ProcClaims::attenuate`，子 `capabilities ⊆ parent.capabilities`；当 `child.budget.max_depth == 0` 时自动剥离 `Capability::Spawn`（杜绝无限递归派生）。
4. **预算单调递减**：
   - `child.budget.max_depth <= parent.budget.max_depth.saturating_sub(1)`（且全局硬顶 `ProcBudget::DEPTH_LIMIT = 3`）；
   - `child.budget.max_concurrent_children <= parent.budget.max_concurrent_children`；
   - 整棵子树活跃与累计派生计数受根/父 `max_total_spawns` 约束。
5. **防低权父杀高权子（`assert_stoppable`）**：
   - 人类可在 UI/CLI 中手动提升某个子 `Proc` 的 `AccessMode` 或 `WorkMode`；
   - 当父 `Proc` 调用 `proc.stop(child, cascade)` 时，内核在锁内递归检查子树：**只要目标或任一后代的 `access_mode > caller.access_mode`（或 `work_mode == Execute && caller.work_mode == Plan`），立即拒绝并返回 `GateError::Unauthorized`**，彻底消除 TOCTOU 越权终止。
6. **Swarm 兄弟互发权限边界与防死循环熔断**：
   - **默认最小拓扑**：仅允许父 ↔ 子互相 `proc.send`；未经授权的兄弟间发送直接返回 `GateError::Unauthorized`；
   - **显式开启**：仅当 Session / 父 `SpawnRequest` 显式开启 `peer_messaging: true`（受父策略单调约束，子不可自行放开）时，同 Session 内兄弟 `Proc` 方可互相 `proc.send`；
   - **防客套死循环双护栏**：
     1. **配对消息预算**：在 `ProcBudget` 中新增 `max_peer_messages_per_pair: u16`（默认 `8`，只可向下收紧），任一对兄弟之间累计 `proc.send` 达上限后返回 `GateError::BudgetExceeded`；
     2. **非唤醒回执**：`proc.send` 支持 `wake: false`（写入对方 `Mailbox` 但不触发唤醒），约定纯确认/客套消息不得以 `wake: true` 互相往复唤醒。

### 5.2 分层冒泡：Ask 冒泡父 vs Gate 穿透直达人

| 子 `Proc` 阻塞类型 | 处理路径 | 核心理由 |
|---|---|---|
| **`BlockReason::Question`**（业务歧义/方案确认） | 自动向父 `Mailbox` 投递 `EnvelopeKind::Question`；父可通过 `proc.send(child, answer)` 直接解阻，若父无法判断再继续向更高层或人类提问 | 多数任务细节父 Agent 能直接拍板，不打扰用户 |
| **`BlockReason::Approval`**（高危工具/写权限审批） | **穿透直达人类 UI / CLI**，任何父 Agent 绝无权代批；仅向父 `Mailbox` 发只读阻塞状态提示（或提前唤醒 `await`） | 守住人工授权红线，防止提示词注入导致父子合谋绕过审批 |
| **`BlockReason::Secret` / `NeedsHandoff`**（密钥/登录/2FA/CAPTCHA） | **穿透直达人类**（对齐 `octoii-browser` 的 `Handoff` 与安全密钥注入），凭据绝不经由父 `Mailbox` 中转 | 零凭据泄漏面 |
| **`BlockReason::Quota` / `Budget`** | 上报父 `Mailbox` 并在 UI 显式标注，由父降级/终止或由人类追加配额 | 预算与限流透明可控 |

---

## 6. 极简 3 维驱动能力模型

编排层彻底不感知具体模型厂商或外部 CLI 名称（零 `if driver == ...`），任何驱动（`Builtin` / 外部 CLI / ACP / 远端 Peer）只需向编排层暴露 **3 个布尔能力**：

```rust
pub struct OrchestrationDriverCaps {
    /// 运行中是否支持在线插话；false 时 proc.send 自动留在 Mailbox 等本轮结束消费。
    pub can_steer: bool,
    /// 是否支持安全中断当前 Turn；false 时 stop 走进程级终止与清理。
    pub can_interrupt: bool,
    /// 是否能上报结构化工具/阻塞事件；false 时仅基于终态退出码与输出文件收敛。
    pub structured_events: bool,
}
```

---

## 7. 5 个统一操作与上层编排范式自由组合

### 7.1 统一注册到 RFC-0012 `CommandRegistry`

内核将以下 **5 个标准命令**注册到 `CommandRegistry`（自动获得 `Gate` 鉴权、`RuleBus::before` 风控拦截、`RuleBus::on` 异步事件钩子，以及 Command Palette / CLI `octoii do` / QuickJS CodeMode / Agent Tool 四向投影）：

| `CommandId` | 核心入参 | 返回 |
|---|---|---|
| `proc.spawn` | `{ brief, profile?, model?, driver?, isolation?, context?, lifecycle?: Attached \| Detached, wake?: All \| Any, peer_messaging?: bool, budget?, access_mode?, name? }` | `{ instance, display_ref, worktree_branch? }` |
| `proc.send` | `{ target, body, artifacts?, steer?: bool, wake?: bool }` | `{ envelope_seq, delivery: Steered \| Queued \| Recorded }` |
| `proc.await` | `{ targets, mode: Any \| All, timeout_ms? }` | `{ snapshots, completed, blocked, timed_out }` |
| `proc.inspect` | `{ target, include_mailbox?: bool, tail_lines?: usize }` | `{ record, latest_summary, artifacts, worktree_delivery? }` |
| `proc.stop` | `{ target, cascade?: bool, reason? }` | `{ stopped: Vec<ProcInstance> }` |

> 注：Worktree 结算复用同一 `CommandRegistry` 暴露极简命令对 `workspace.merge`（含 `dry_run` 冲突预检）与 `workspace.discard`，不引入独立工作区子引擎。

### 7.2 零内核扩展组合 5 种高频编排范式

| 编排范式 | 如何用 5 个原语组合（零新增内核引擎） |
|---|---|
| **1. 主从委派（Subagent）** | 父调 `proc.spawn({ isolation: "shared", brief })` → 结束 Turn 进入 `Waiting` → 子完成后 `TaskResult` 进父 `Mailbox` 自动唤醒 |
| **2. 并行分片（Fan-Out / Map-Reduce）** | 父连续调 N 次 `proc.spawn({ isolation: "worktree", brief })` → 结束 Turn → 全部完成后打包收到 N 份 `WorktreeDelivery` → 逐一验收合入 |
| **3. Coder ↔ Reviewer 迭代闭环** | `coder = spawn(Worktree)` → 完成后 `reviewer = spawn(Shared, diff_artifact)` → 若有修改意见调 `proc.send(coder, findings)` 原地续改，循环至通过 |
| **4. 群体协作（Swarm）** | 同 `Session` 内兄弟 `Proc` 只要策略允许彼此 `proc.send(sibling, msg)` + 共享追加型 `board.md` Artifact，即刻形成去中心化 Swarm |
| **5. 长周期确定性流水线（替代重型 Workflow）** | 在 RFC-0012 QuickJS CodeMode / TS 插件中用 `async/await` + `Promise.all` 组合 `proc.spawn` + `proc.await`，配合 `RuleBus::on("proc.done")` 与 `on("cron:...")` |

---

## 8. 分层归属、极简持久化与崩溃恢复

严格遵循 RFC-0011 四层单向 DAG，零反向依赖：

| Crate | 本 RFC 职责 |
|---|---|
| **`octoii-core` (L0)** | `ProcState::Waiting`、`WaitReason`、`MailboxEnvelope`、`WorktreeDelivery`、`OrchestrationDriverCaps`、`Gate` 权限单调与 `assert_stoppable` 纯规则（零 I/O、零环境时钟、`StateVerifier` 校验） |
| **`octoii-protocol` (L0)** | `proc.*` 5 个命令的请求/响应 DTO、跨端进程树与 Mailbox 视图投影 DTO |
| **`octoii-storage` (L1)** | 新增 `StoreKey` 键空间（`proc_mailbox/<proc_id>/<seq>`、`proc_worktree/<proc_id>`），全量封装 `RecordEnvelope` 版本信封 |
| **`octoii-daemon` (L2)** | `MailboxScheduler`（批量合并唤醒、读即 Ack、运行中排队/steer）、`Question` 自动冒泡、`WorktreeManager`（原子创建/交付/回收）、重启恢复；**严格遵守零持锁 I/O 纪律** |

### 重启恢复的唯一极简规则

彻底抛弃复杂的 `PROCESS_BOUND` vs `REPLAY_SAFE` 几十种副作用分类恢复表，只保留**一条确定性规则**：
1. Daemon 启动恢复扫描全部非终态 `Proc`：
   - 所有遗留 `Running` / `Starting` 的 `Proc` 标记为 `Failed { reason: "interrupted_by_restart" }`（或 `Idle` 供手动续跑），并自动向其父 `Mailbox` 投递 `EnvelopeKind::ChildInterrupted`；
   - 所有 `Waiting` 且 `Mailbox` 已有未消费信封的 `Proc` 重新入唤醒队列；
   - 已被标记 `Blocked(Approval | Question | Secret)` 的持久化请求保留挂起或按 TTL 过期。
2. 所有未消费的 `MailboxEnvelope` 和 `Worktree` 租约都在加密卷中持久化，父 Agent 或用户可直接决定重跑、续聊或丢弃，零状态丢失、零猜测重放。

---

## 9. 分阶段落地计划（Phase O1–O4）与验证门禁

本 RFC 在 RFC-0011 与 RFC-0012 基线稳定后按 4 个原子阶段落地：

- **Phase O1（L0 纯内核）**：在 `octoii-core` 实现 `ProcState::Waiting`、`MailboxEnvelope`、权限单调衰减扩展、`assert_stoppable` 与 `StateVerifier` 校验；补全纯确定性单元测试。
- **Phase O2（L0/L1 协议与存储）**：在 `octoii-protocol` 与 `octoii-storage` 落盘版本化 `Mailbox` / `WorktreeLease` 键空间与 5 原语 DTO。
- **Phase O3（L2 Daemon 调度与隔离）**：在 `octoii-daemon` 实现 `MailboxScheduler`（批量合并唤醒 + 读即 Ack）、`Question` 自动冒泡、`Approval` 穿透、`WorktreeManager` 四步闭环与重启 `ChildInterrupted` 恢复。
- **Phase O4（表面整合与安全黄金测试）**：将 5 原语接入 RFC-0012 `CommandRegistry` 四向投影，并补充端到端安全与编排黄金测试（并行 Fan-Out 合并唤醒、Coder↔Reviewer 闭环、Swarm 兄弟通信、低权父无法杀提权子、Approval 绝不可代批、重启恢复无孤儿 worktree）。

**每阶段验收门禁**：
```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python3 tools/check_layers.py
```

---

## 10. 面向 Octara 0.8+ 原生 UI 的极简投影契约（只读视图，零编排逻辑）

UI 层绝不持有编排状态机，只消费 `octoii-protocol` 推送的进程树与 `Mailbox` 只读投影，保持极简低噪体验：

1. **主会话流默认折叠进程树**：`Attached` / `Detached` 子 `Proc` 默认以紧凑单行状态条挂在父 Turn 下方（展示角色名、运行态/耗时与 `Worktree` 标识），点击后在侧栏或详情抽屉展开完整日志与 `Artifact`，不把子 Agent 几万字工具调用刷进主聊天流。
2. **高危阻塞穿透浮卡**：任意深度的子 `Proc` 进入 `Blocked(Approval | Secret | NeedsHandoff)` 时，在当前会话流顶部与底部输入区上方穿透弹出带路径面包的审批/接管卡片（例如 `root → coder-1 · Approval`），用户一键处理后子 `Proc` 立即恢复。
3. **Worktree 交付自然收口**：子 `Proc` 完成后以紧凑 diff 统计卡（`+142 / -28 · 4 files`）附着在父汇总消息下，支持一键查看 patch、合入（`workspace.merge`）或丢弃（`workspace.discard`）。
