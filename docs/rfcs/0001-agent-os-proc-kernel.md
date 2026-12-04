# RFC-0001：Octoii Agent-OS 内核与 Siphon 边界重设计

- **状态**：Proposed（架构契约与关键决议已收敛；全部协议归零 `v1` 初始化基线；不影响当前 [ARCHITECTURE.md](../ARCHITECTURE.md) 活跃里程碑代码与锁文件，待里程碑授权启动实施）
- **日期**：2026-12-04
- **关联文档**：[ARCHITECTURE.md](../ARCHITECTURE.md) · [HARNESS.md](../HARNESS.md) · [TOOLS.md](../TOOLS.md) · [UI_DESIGN.md](../UI_DESIGN.md)

---

## 1. 背景与问题诊断

Octoii 在 [ARCHITECTURE.md](../ARCHITECTURE.md) 中将自身定位为 **local-first, end-to-end encrypted personal AI OS**，并在 M1–M4B 建立了扎实的基础设施：Siphon 加密同步底座、安全围栏（`ToolAccess` / `Secrets` / `SignedApproval` / `SecuritySurface`）、Octara 120Hz Metal GUI（`Changes` / `Files` / `Artifact` / `Browser`）以及 `octoii-harness` 适配器。

但在真实使用与调研 Herdr（`herdr-core` + `herdr-app`）及 Rex 后，v4 内核暴露出三个根本性的结构摩擦：

1. **内核抽象倒置（ReAct 循环绑架了 OS）**：v4 以 `AgentMachine`（自研 Durable ReAct 循环）作为内核中心，再把 `codex app-server`、`claude stream-json`、`agy acp`、`opencode` 等外部 Agent 塞成 `StepDriver`。而这些工具本身就是自带订阅账号、自带上下文与工具循环的**完整自治进程**，强行纳入统一 ReAct 状态机造成极高阻抗，同时把 shell、构建服务、裸跑的 CLI/TUI Agent 排除在内核一等公民之外。
2. **Siphon 职责过载且与产品概念双向渗透**：当前 [Cargo.toml](../../Cargo.toml) 引入了 11 个 Siphon crate，让存储与同步底座背负了 `siphon-durable`（LLM Turn 状态机）、`siphon-sandbox`（RE v3 进程执行，与 `octoii-term` / `remote_exec` 重复）、`siphon-node`（MLFQ Actor 调度）和 `siphon-octoii-bridge`（产品桥接）。同时，`siphon_store::ScopeId` 直接渗透进 `octoii-core` 多个领域模块，产品层的 `Scope` 概念与底层存储边界耦合过紧。
3. **GUI 与终端/Agent 的协作不够 OS 化**：Octara GUI 拥有极强的视觉审阅能力（Browser / Diff / Files / Artifacts / Touch ID），但尚未作为「可被人类与 Agent 共同编排的 Display Server」开放受控命令面；终端侧也缺少人机同构的进程控制动词与自描述能力（`--skill`）。

### 核心转向

将 Octoii 从 **「以 Durable ReAct 为中心的 AI Workbench」** 重构为 **「以平等 `Proc` 为中心、Siphon 极简聚焦、Octara 作为受控 Display Server 的 Agent-Native OS」**。

---

## 2. 四层正交架构总览

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ Layer 4 · Clients & Display Server（全部作为 OS 客户端接入）                    │
│  ┌──────────────────────────────┐ ┌──────────────────┐ ┌──────────────────┐ │
│  │ Octara Display Server (macOS)│ │ octoii CLI / TUI │ │ iOS Mobile App   │ │
│  │ Browser · Diff · Files ·     │ │ (Ghostty / SSH   │ │ E2EE 口袋控制塔   │ │
│  │ Artifacts · 真 VT 终端 ·      │ │  人机同构动词 ·   │ │ Face ID 审批 ·   │ │
│  │ SecuritySurface · ui do/shot │ │  伴侣状态面板)    │ │ 离线快照与接力    │ │
│  └──────────────────────────────┘ └──────────────────┘ └──────────────────┘ │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 3 · Progressive Proc Drivers（零成本通用 → 社区扩展 → 少数旗舰深定）       │
│  L0: Raw PTY + agents/*.md（任意 CLI/TUI/Shell，零代码，直接用用户订阅）      │
│  L1: Community Driver Extensions（ACP 最新协议兼容 v1 / driver.toml）          │
│  L2: Flagship & Native Drivers（Codex · Claude · AGY · NativeAgentDriver）    │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 2 · Octoii ProcKernel（无头 OS 进程微内核 · 4 模块：Kernel/Gate/Syscall/Drivers）│
│  统一 ProcTable & 进程树（holder 跨重启保活） · 统一 IPC (spawn/send/wait/read)│
│  统一状态机（OSC 7501 + L1/L2 → Blocked 等状态）· 跨机 octoii/exec/v1 (SSH/QUIC)│
│  统一安全围栏（Gate: ToolAccess · SignedApproval · Budget · Secrets）         │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 1 · Siphon（产品无关的加密本地优先状态与 E2EE 同步引擎 · 藏于极简 FFI 后） │
│  PackStore + FastCDC Blob + 自动冷归档 · 不透明加密分区 (Fenced CAS / LWW-HLC) │
│  内部 siphon-node 多分区冷热总管/MLFQ/SyncMux/GC · E2EE Sync + Blind Hub + 灾备 │
└──────────────────────────────────────────────────────────────────────────────┘
```

---

## 3. Siphon 极简边界与「双向不泄露」原则

### 3.1 双向隔离：Scope 不应泄露进 Siphon，Siphon 也不应泄露进领域核心

1. **向下隔离（Octoii 领域不泄露进 Siphon）**
   - Siphon **彻底不知道** `Catalog`、`Secrets`、`Memory`、`Session`、`Thread`、`Proc` 或 `Turn` 的存在。
   - 在 Siphon 视角下，它只管理由调用方声明的**不透明加密存储分区**（Opaque Encrypted Partition / Namespace，底层为 16 字节不透明 ID + 通用策略配置：`FramingProfile`、`MergePolicies`、Lease、Retention/Archive、DeviceRoster）。
   - 「一个 `Session` 对应一个加密分区」「`Secrets` 使用 `HighSensitivity` 帧格式与禁用压缩」「`procs/<id>` 的键前缀规范」全部属于 **Octoii 存储适配层**的映射约定，而非 Siphon 的内置概念。
2. **向上隔离（Siphon 原语不泄露进 Octoii 领域契约）**
   - 当前 `octoii-core` 中多个领域模块（如 `advisory.rs`、`handoff.rs`、`catalog.rs`、`memory.rs`）直接依赖 `siphon_store::ScopeId` 与 `siphon_db::Scope`。
   - 新内核中，`octoii-core` / `octoii-client` / UI / CLI / Extension 仅使用强类型领域标识（`WorkspaceId`、`SessionId`、`ProcId`、`ArtifactId`、`ApprovalId`）。领域 ID 到 Siphon 不透明分区 ID 的确定性派生与读写事务，**收口在单一存储适配层**（例如 `octoii-storage` 或 `octoii-runtime::store`）。

### 3.2 Siphon 边界收束与零误伤归位清单

经逐模块核查极端场景设计，**不盲目大删 Siphon 既有护城河**：仅删除 LLM Turn 执行器并将非存储 crate 零损耗迁回 Octoii，**9 个核心 Siphon crate 全部保留并收编在极简 `siphon-ffi` 后面，按 `TargetProfile` 开箱启用最优默认机制**：

| 模块 / 能力 | 归属决策 | 理由与极端场景保全 |
| --- | --- | --- |
| `siphon-store` / `siphon-db` / `siphon-tokio` / `siphon-kernel` | **保留并默认开启最优机制** | PackStore 4 KiB 单日志 Group Commit、FastCDC Blob、TOAST 大值溢出、3-Way Merge (`history.rs`)、Fenced CAS、LWW-HLC、Prefix Watch / DeltaRing、`ObjectChunkStore`/`TieredStore`、`O_DIRECT`/`io_uring` 与可选索引全部保留 |
| `siphon-sync` / `siphon-hub` / `siphon-net` | **保留并按 `TargetProfile` 自动装配** | 持久双向增量同步（SY v2 + 控制/批量双车道 + 可选 RIBLT）、Blind Hub 密文中继、`BinaryFuse` 盲存储 GC 与灾备镜像/恢复、`siphon-net` 移动弱网/云端加速层 |
| `siphon-node`（多分区引擎总管） | **保留在 Siphon 内部（藏于 FFI 后）** | 不再作为 Octoii 外部 Actor 调度器暴露；在「1 Session = 1 Partition」下承担 `libsiphon` 内部数千分区的 `Cold ↔ Warm ↔ Active` 休眠（64B `ScopeCore`）、`SyncMux` 信用复用、全盘 `GcCoordinator` 与 P0/P1/P2 公平调度 |
| `mailbox` + 自动冷归档 `archive` | **从 `siphon-durable` 抽离并入 `siphon-db`** | 完整保留 `inbox.rs` 的 `GcPublicationFenced` 自动重基、防篡改隔离消费与无锁读；完整保留 `archive.rs` 单笔 CAS 封存，内置为 `siphon-node` P2 全自动冷归档（对读侧 100% 透明） |
| `siphon-durable`（LLM Turn 执行器主体） | **从 Siphon 删除** | 外部 Agent 自带执行循环；`NativeAgentDriver` 与 `octoii-script` 的 Checkpoint/Rewind 直接用普通 KV（`driver/<id>/ckpt/<turn>`）+ `BlobRef` + `CAS` 实现 |
| `siphon-sandbox`（PTY / OS Sandbox / RE v3） | **移出 Siphon，零损耗拆分归位** | 绝不丢弃极端场景防护：XNU PTY 退出防死锁与 PID 防复用 → `octoii-term`；Seatbelt/Landlock/Seccomp/`PathPolicy` → `octoii-sandbox`；`remote/managed/output` 防调包执行协议 → `octoii/exec/v1` |
| `siphon-octoii-bridge` | **移出 Siphon 仓库** | 迁回 Octoii 作为可选 HTTP/SSE/MCP 外部桥接扩展，彻底消除 Siphon 对产品层的反向依赖 |

### 3.3 `StateStore` Trait 族精确 Rust 契约（4 个数据面 + 1 个控制面）

遵循 **「机制（How）留在 `libsiphon` 内部按最优默认自动运转，语义（What）与声明式策略才过 FFI」** 原则，存储接缝收敛为 **4 个极简数据面 Trait（9 个核心方法）+ 1 个控制面 Trait（`StorageAdmin`）**，全部基于 `?Send` `LocalFuture` 与不透明 `PartitionId([u8; 16])` 工作；`octoii-client` 仅持有读侧 Trait，编译期杜绝 UI 持写锁：

```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct PartitionId(pub [u8; 16]);

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct BlobRef {
    pub hash: [u8; 32], // BLAKE3 / FastCDC 根哈希
    pub size: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sensitivity {
    Standard,
    /// 映射到 Siphon FramingProfile::HighSensitivity（禁压缩 + Padmé 填充）
    HighSensitivity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrefixMerge {
    FencedOnly,
    LwwHlc,
}

/// 扫描方向：默认逆序（最新在前），99% 日常首屏读取严格 O(limit) 命中热树，不误触冷归档段
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScanOrder {
    #[default]
    Desc,
    Asc,
}

/// 声明式自动冷归档规则（仅允许 AppendOnly 前缀；siphon-node P2 后台自动封存，读侧 100% 透明）
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColdArchiveRule {
    pub prefix: Bytes,                 // 例如 b"log/"
    pub stream_delimiter: Option<u8>,  // 例如 Some(b'/')，按子流 log/<proc_id>/ 各自维护归档水位
    pub hot_tail_keys: u32,            // 默认最优：512（远超首屏窗口，保证日常只碰热树）
    pub segment_keys: u32,             // 默认最优：1024（对齐单段 CAS 上限与 FastCDC 压缩率）
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Rev {
    pub epoch: u64,
    pub seq: u64,
}

pub struct LeaseGuard {
    pub partition: PartitionId,
    pub epoch: u64,
    pub holder: HostId,
    pub expires_ms: u64,
}

/// ① 纯读 + 增量响应式订阅（供 octoii-client / UI / CLI / iOS 零写锁直读；透明跨越热树与自动冷归档段）
pub trait PartitionReader {
    type Snapshot: SnapshotView;

    fn snapshot(&self, partition: PartitionId)
        -> LocalFuture<'_, Result<Self::Snapshot, StoreError>>;
    fn advance(&self, partition: PartitionId, from: Rev)
        -> LocalFuture<'_, Result<AdvanceOutcome<Self::Snapshot>, StoreError>>;
    fn watch_prefixes(&self, partition: PartitionId, prefixes: Vec<Bytes>)
        -> LocalFuture<'_, Result<WatchStream, StoreError>>;
}

pub trait SnapshotView {
    fn rev(&self) -> Rev;
    fn get(&self, key: &[u8]) -> Result<Option<Bytes>, StoreError>;
    /// 默认 ScanOrder::Desc（逆序，最新在前）；翻入未下载的离线冷段时显式返回 StoreError::ColdSegmentUnavailable
    fn scan_prefix(&self, prefix: &[u8], order: ScanOrder, limit: usize)
        -> Result<Vec<(Bytes, Bytes)>, StoreError>;
    fn scan_range(&self, start: &[u8], end: &[u8], order: ScanOrder, limit: usize)
        -> Result<Vec<(Bytes, Bytes)>, StoreError>;
}

/// ② 租约围栏原子写入（含原子消费 Mailbox，一次事务保证恰好生效；改写已冷归档旧键 Fail-Fast 报 ArchivedKeyImmutable）
pub enum WriteOp {
    Put { key: Bytes, value: Bytes },
    Delete { key: Bytes },
    /// 审批防脑裂与幂等回执核心原语：键若已存在则整批回滚报 Conflict（携带 M9.1 恢复坐标）
    ExpectAbsent { key: Bytes },
    /// 乐观并发编辑（如 memory.edit / artifact.update）
    ExpectHash { key: Bytes, blake3: [u8; 32] },
    /// 与业务写入在同一事务内原子确认并移除脱机信箱条目
    AckMailbox { id: [u8; 16] },
}

pub trait PartitionWriter {
    fn acquire_lease(&self, partition: PartitionId, ttl_ms: u64)
        -> LocalFuture<'_, Result<LeaseGuard, StoreError>>;
    fn commit(
        &self,
        lease: &LeaseGuard,
        expected_rev: Option<Rev>,
        ops: Vec<WriteOp>,
    ) -> LocalFuture<'_, Result<Rev, StoreError>>;
}

/// ③ 脱机跨端信箱（无 Lease 设备安全投递；撞上 Blind Hub GC 时由 libsiphon 内部自动重基；消费经 AckMailbox 原子提交）
pub struct MailboxEntry {
    pub id: [u8; 16],      // 幂等键
    pub sender: HostId,
    pub hlc_ms: u64,
    pub payload: Bytes,    // 业务层编解码（SignedApproval / ProcSend / Interrupt）
}

pub trait MailboxStore {
    fn enqueue(&self, partition: PartitionId, entry: MailboxEntry)
        -> LocalFuture<'_, Result<(), StoreError>>;
    fn peek(&self, lease: &LeaseGuard, limit: usize)
        -> LocalFuture<'_, Result<Vec<MailboxEntry>, StoreError>>;
}

/// ④ 内容寻址大对象（支撑 Artifact、Native Rewind 快照载荷与大附件；支持离线懒加载与 GC 可达性追踪）
pub trait BlobStore {
    fn put_blob(&self, partition: PartitionId, data: Bytes)
        -> LocalFuture<'_, Result<BlobRef, StoreError>>;
    fn get_blob(&self, partition: PartitionId, blob: &BlobRef)
        -> LocalFuture<'_, Result<Bytes, StoreError>>;
}

/// ⑤ 引擎控制面（宿主机启动/分区生命周期/同步/在线 GC/离线全密文灾备唯一入口，封闭在 siphon-sdk C-ABI 边界内）
pub trait StorageAdmin {
    /// 打开或注册不透明分区并应用加密帧、前缀合并与自动冷归档规则（幂等）
    fn open_partition(&self, spec: PartitionSpec)
        -> LocalFuture<'_, Result<(), StoreError>>;
    /// O(1) 物理删除废弃分区（如用户删除旧 Session，无需图遍历 GC）
    fn drop_partition(&self, partition: PartitionId)
        -> LocalFuture<'_, Result<(), StoreError>>;
    /// 配置 E2EE DeviceRoster、Blind Hub 与 Peer 同步端点（MasterRootKey 仅在引擎打开时经宿主安全存储注入）
    fn configure_sync(&self, config: SyncConfig)
        -> LocalFuture<'_, Result<(), StoreError>>;
    fn sync_status(&self) -> LocalFuture<'_, Result<SyncStatus, StoreError>>;
    /// 手动触发一次全盘/分区在线 GC 与冷归档（正常情况下由内部 siphon-node P2 自动运行）
    fn run_gc(&self, partition: Option<PartitionId>)
        -> LocalFuture<'_, Result<GcReport, StoreError>>;
    /// 在一致 GcEpoch 下导出全密文离线灾备包，或校验并恢复灾备包
    fn export_backup(&self, dest_path: PathBuf)
        -> LocalFuture<'_, Result<BackupManifest, StoreError>>;
    fn restore_backup(&self, src_path: PathBuf)
        -> LocalFuture<'_, Result<BackupManifest, StoreError>>;
    /// 只读观测计数器快照（不跨 FFI 回调热路径 MetricsSink）
    fn metrics_snapshot(&self) -> LocalFuture<'_, Result<StorageMetrics, StoreError>>;
}
```

---

## 4. Octoii ProcKernel 核心数据模型

### 4.1 三层正交组织：`Workspace → Session → Proc`

```text
Workspace (注册项目 / 仓库 + HostCheckout 映射 + 项目级 Grants)
  └─ Session (一个工作现场 / 命名空间 = 侧栏一行 = 1 个应用层映射的加密存储分区)
       ├─ Shared Context: Worktree / Host 绑定、Artifacts、Views、Scratchpad、布局记忆
       └─ Procs (0..N 个平等进程，内部自由形成父子进程树)
            ├─ p1 [L2 Codex]     ──spawn──▶ p2 [L1 Reviewer]
            │                    ──spawn──▶ p3 [L0 cargo test]
            ├─ p4 [L2 Claude]    (同一工作现场中的平级协作者)
            └─ p5 [L0 zsh / bun dev]
```

- **为什么保留 `Session` 作为轻量容器（而非直接以 `Root Proc` 为顶层）**：
  - 允许在同一 worktree 下自由切换或并存多个 Agent（如 Claude 写方案 → Codex 实现 → 裸 `pi` 评审 + `cargo watch`），**Artifacts、Diff、Browser、Scratchpad 纹丝不动**，彻底消除复杂的根进程 `rebind` 手术。
  - 允许「先建纯工作现场（终端 + Diff + Browser），随时再拉进 Agent」。
  - **零额外心智负担（渐进显露）**：新建对话/任务时内核自动创建 `Session + p1`；当 `Session` 内仅有 1 个 `Proc` 时，侧栏与 UI 隐式折叠为干净单行。
- **跨 `Session` 通信**：`Session` 是工作现场与共享资源边界，但 `Proc` 拥有全局唯一地址；在 `ToolAccess` 授权范围内，任意 `Proc` 可跨 `Session` 甚至跨 `Host` 执行 `send` / `wait`。
- **同 Worktree 轻量并发约定（无内核硬写锁）**：遵循 Unix 哲学，内核**不对同一 Worktree 施加硬写锁，也不擅自自动派生多余 Git Worktree**——多个进程可按目录/文件分工在同 Worktree 协作（例如前端 + 后端并行，或人类在 Neovim 与 Agent 同编）。并发防踩踏依靠三件轻量机制：**① `--skill` 与角色提示词规范**（派活时明确文件作用域；确实需要改同一批文件做对比方案时主动调用 `workspace.worktree` 隔离）、**② `proc.ls` / `ContextBuilder` 暴露同 Worktree 活跃进程清单**、**③ 异步隐藏 Git Checkpoint 兜底回滚**。

### 4.2 核心概念类型草案（仅示意边界，非最终 Rust API）

```rust
pub struct SessionId(pub String);
pub struct ProcId(pub String); // 如本机 "p7" / 别名 "review"；跨机寻址 "vps/p7"

pub enum DriverTier {
    /// 零代码万能 PTY：任意 CLI / TUI Agent / Shell / Server
    L0RawPty { agent: Option<String> },
    /// 开源社区扩展：ACP（默认协商最新稳定协议，向下兼容 v1）
    L1Extension { extension_id: String },
    /// 官方深度定制旗舰驱动（Codex / Claude / AGY / NativeAgentDriver）
    L2Flagship { driver: FlagshipKind },
}

pub enum AttentionState {
    Starting,
    Running,
    /// 统一汇入侧栏 Blocked 分组、Action Dock 与 iOS 推送（新架构正式废弃「Needs You」命名，统一使用 OS 原生状态 `Blocked`）
    Blocked { kind: BlockedKind, summary: String },
    Idle,
    Done { exit_code: Option<i32> },
    Failed { reason: String },
    Lost,
    Unknown,
}

pub enum BlockedKind {
    /// L1/L2 结构化审批或提问（走 Action Dock / SecuritySurface）
    StructuredApproval { approval_id: String },
    StructuredChoice { request_id: String },
    SecretRequest { request_id: String },
    /// L0 终端通过 OSC 7501 报告 blocked（带用户跳转或 Peek 接管）
    TerminalAttention,
    /// 撞上上游订阅配额墙（如 5h / weekly 耗尽），可等解封续跑或同 Session 换驱动接力
    QuotaExhausted { window: String, resets_at_ms: Option<u64> },
    /// 触发用户自设 BudgetPolicy 护栏（轮次 / 时长 / 金额 / 配额水位红线）
    BudgetReached { rule: String },
}

pub enum ProcKind {
    /// 智能体进程（L0 Agent 模板、L1 Extension、L2 Flagship / Native）：
    /// 自动装配 OS 共享工具注入包（MCP/Token + --skill + 共享扩展）
    Agent,
    /// 普通进程（zsh、nvim、cargo watch、bun dev 等）：
    /// 仅注入轻量环境身份（OCTOII_PROC_ID / OCTOII_SESSION_ID / UDS），不注入 Agent 工具与提示词
    Plain,
}

pub struct ProcRecord {
    pub id: ProcId,
    pub session_id: SessionId,
    pub kind: ProcKind,
    pub alias: Option<String>,
    pub parent: Option<ProcId>,
    pub outlive_parent: bool,
    pub host: HostId,
    pub tier: DriverTier,
    pub account_mode: AccountMode,
    pub state: AttentionState,
    pub cwd: String,
    pub created_ms: u64,
    pub exited_ms: Option<u64>,
}
```

### 4.3 热层 vs 冷层分离（L0 进程与 Siphon / iOS 边界）

为避免终端高频刷新污染加密同步，同时保证 iOS 与离线可回溯，对所有 `Proc` 统一实施热/冷分层：

| 层次 | 承载路径 | 适用对象与内容 |
| --- | --- | --- |
| **热层（Live / Ephemeral）** | `octoii-term` holder + 本地 UDS / 远程 `octoii/exec/v1` | **不写入 Siphon**。持有完整 VT 终端状态、有界 scrollback ring（如 256 KiB–4 MiB，按偏移续读 + 后台补齐历史）、以及 L1/L2 的流式 token delta。桌面、外部 `attach`、在线时的 iOS 均直接消费热层。 |
| **冷层（Durable / Synced）** | Octoii 存储适配层 → Siphon 不透明分区 | **加密持久化并多端同步**：<br>- `meta`：Session 标题、Workspace/Worktree/Host 绑定、布局提示<br>- `procs/<proc_id>`：`ProcRecord` 元信息与状态<br>- `log/<proc_id>/<seq>`：<br>  • **L1/L2**：结构化事件（消息、工具调用、审批、步骤 Diff）<br>  • **L0**：稀疏语义边界（`Spawned`、每次 `proc.send` 指令、`Exited`、以及在 `blocked/done/error/exited` 停稳节点截取的**去重纯文本可见屏快照**，上限如 16 KiB）<br>- `artifacts/<id>`、`views/<id>`、`scratch/<key>`：Session 内所有 `Proc` 共享<br>- `mailbox/<hlc>_<device>`：跨端脱机指令与 `SignedApproval` |

> **关键收益**：运行 `cargo build` 输出 100 MB 日志或运行 `nvim`/`btop` 对 Siphon 写入量接近于 0；而当 L0 Agent 停下来问问题（`blocked`）或完成任务（`done`）时，即便宿主机随后休眠，iOS 仍可离线阅读它停稳时的提问/结论、查看关联 Diff 与 Artifact，并投递回复进 `mailbox`。

### 4.4 `AgentMachine` 的拆解与收束：回归 4 个直白核心模块

当前 [crates/octoii-core/src/agent/](../../crates/octoii-core/src/agent/)（13 个文件、约 250 KB）把 **OS 公共安全/唤醒服务**、**会话进程调度** 和 **自研 ReAct 循环** 揉进了同一个 `AgentMachine`（并直接耦合 `siphon_durable::DurableHandler`）。新内核**彻底废弃 `AgentMachine` 命名**，也不拆成微服务式碎片，干净收束为 **4 个直白的核心模块**：

| 原 `crates/octoii-core/src/agent/` 模块 | 新归属（4 核心模块） | 职责说明 |
| --- | --- | --- |
| `state.rs`、`transition.rs`、`io.rs`、`watch.rs`、`harness.rs`（调度部分） | **`Kernel`** | 管理 `Session`、`ProcTable`、进程树、`send/wait` 与定时唤醒循环、`StateStore` 落盘与 `mailbox` 消费；**完全不认识 `llm.turn`、ReAct 或 `Compaction`** |
| `approval.rs`、`interceptor.rs` | **`Gate`** | 守在所有 Syscall / Effect 入口的统一安全与预算闸门：`ToolAccess` 权限边界、`SignedApproval` 并发 CAS、`BudgetPolicy` 与被动 `QuotaTracker` 水位拦阻，服务所有 L0/L1/L2 `Proc` |
| `codemode.rs`、`script.rs`、`tool_receipt.rs` | **`Syscall`** | `Registrar` 工具注册表 + 统一调用网关 + 幂等回执 + **全 OS 唯一嵌入式脚本引擎 `octoii-script`**（QuickJS-NG TS/JS），承接 `octoii_execute`、`octoii exec`、耐久工作流与用户工作台配置 |
| `transition.rs` / `tools.rs` / `checkpoint.rs`（纯 ReAct 部分）+ `compaction.rs` | **`Drivers`** | 统一承载 L0 `PtyDriver`、L1 `ExtensionDriver` 与 L2 `Codex / Claude / Agy / NativeAgentDriver`（含提示词装配 `ContextBuilder`）；原 ReAct 循环降级为普通 L2 驱动 `NativeAgentDriver`（内部 `NativeTurnLoop`），用普通 KV（`driver/<id>/ckpt/<turn>`）+ `BlobRef` 实现 `Compaction` 与精确 `Rewind` |

---

## 5. 渐进式三层 Driver 契约与账号策略

### 5.1 账号策略（已达成共识：降低用户使用与心智成本）

```rust
pub enum AccountMode {
    /// 默认（需主机侧显式一次授权）：直接复用用户本机已登录的 CLI 订阅环境
    /// （如 ~/.claude、~/.codex、~/.config/opencode 等），开箱即用零配置
    AmbientLocal,
    /// 可选隔离模式：为工作/个人多账号双开、高敏任务或无人值守自动化创建独立 profile_dir
    IsolatedProfile { profile_id: String },
}
```

- 无论 `AmbientLocal` 还是 `IsolatedProfile`，均**保留 `EnvSanitizer`**（清理嵌套会话干扰变量）与 `ToolAccess` 安全边界。
- 面向个人 OAuth 订阅账号的进程遵循原契约：不提取/伪造 OAuth token，不篡改官方客户端协议，无人值守长期循环仍要求显式 API Key 或 `NativeAgentDriver`。

### 5.2 三层驱动职责划分

| 层级 | 定位与代表 | 维护主体 | 接入形态 |
| --- | --- | --- | --- |
| **L0 · Raw PTY** | 任意 CLI/TUI Agent（`pi`、`aider`、新出的任意 CLI）、`zsh`、`nvim`、dev server、调试器 | **零代码，开箱即用** | 直接命令，或 `~/.config/octoii/agents/<name>.md`（frontmatter 声明 `command`、`description`、`submit`、`stop`；正文为开场指令） |
| **L1 · Community Extension** | `opencode`、`gemini`、`goose`、`kimi`、`kiro` 及社区自研 Agent | **开源社区共建**（沿用 `octoii-extensions` 路线） | `driver.toml` 清单 + **ACP（默认协商最新稳定协议，向下兼容 v1）**（stdio），声明 `capabilities` 与环境要求；按协商版本渐进启用高级特性，自动升级出结构化流、Action Dock 审批与 iOS 原生渲染 |
| **L2 · Flagship & Native** | **Codex (`app-server`)**、**Claude Code (`stream-json`)**、**AGY**、以及 **`NativeAgentDriver`** | **官方深度定制（严格控制在 3–4 个头部）** | 专有协议深度集成：多路复用、原生 `steer`/队列、精确步骤 Diff、跨 Host `Handoff`；其中 **`NativeAgentDriver`** 承接原 `AgentMachine` 的确定性 Checkpoint/Rewind 与 `octoii-script` 多天耐久工作流 |

### 5.3 `ProcDriver` Trait 族精确 Rust 契约

内核编译期只需注册 **6 个实现**：`PtyDriver`（读取全部 L0 `agents/*.md`）、`ExtensionDriver`（加载全部 L1 `driver.toml` 社区扩展）、`CodexDriver`、`ClaudeDriver`、`AgyDriver`、`NativeAgentDriver`。

**跨端同步数据 vs 本机私有运行态严格分离**：
- **`ProcRecord`（进 Siphon）**：仅保存逻辑身份、父子树、驱动层级、注意力状态与摘要。
- **`HostProcRuntime`（仅存本机本地索引，绝不进 Siphon 同步流）**：保存宿主机私有的 `pid`、`holder_socket_path`、`start_time` 与原生 `provider_session_id`，专供 `octoii-daemon` 重启后的 `reclaim` 使用，避免向其他设备泄露本机路径或进程号。

```rust
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DriverCaps {
    pub terminal_io: bool,             // 支持真 VT attach / detach / keys / resize（L0 = true）
    pub structured_events: bool,       // 产出结构化消息/工具/Diff（L1/L2 = true）
    pub structured_approvals: bool,    // 支持 Action Dock / SecuritySurface 审批
    pub steer_in_flight: bool,         // 运行中直接 steer
    pub native_resume: bool,           // 重启后可按原生 session handle 续接
    pub native_rewind: bool,           // 支持按轮回滚（如 NativeAgentDriver）
    pub survives_daemon_restart: bool, // 由独立 holder 托管跨 daemon 重启存活
}

pub enum DeliveryMode {
    Queue,      // 等待当前轮次/人类输入结束后投递（L0 触发 draft_wait）
    Steer,      // 仅当 caps.steer_in_flight == true 时运行中转向
    Immediate,  // 立即投递（人工直接敲入或紧急信号）
}

pub enum KillReason {
    UserRequested,
    ParentExited,
    Timeout,
    HostShutdown,
}

pub struct ProcSpawnSpec {
    pub proc_id: ProcId,
    pub session_id: SessionId,
    pub kind: ProcKind,                       // Agent vs Plain
    pub cwd: PathBuf,
    pub account_mode: AccountMode,            // AmbientLocal vs IsolatedProfile
    pub injection: Option<AgentInjection>,    // 仅 kind == ProcKind::Agent 时装配
    pub initial_input: Option<ProcInput>,
    pub initial_pty_size: Option<PtySize>,
    pub env_overrides: BTreeMap<String, String>,
}

pub struct AgentInjection {
    pub token: ProcToken,                      // 绑定 proc_id、session_id、ToolAccess 上限与有效期
    pub uds_path: PathBuf,                     // L0 CLI & `octoii exec` 入口
    pub mcp_endpoint: Option<LocalMcpBinding>, // L1/L2 自动挂载的 2 入口本地 MCP
    pub skill_prompt: Option<String>,          // 精简 --skill 引导
    pub direct_syscall: Option<Rc<dyn Syscall>>, // NativeAgentDriver 进程内直调快路径
}

pub trait ProcDriver {
    fn id(&self) -> &str; // "pty" | "ext" | "codex" | "claude" | "agy" | "native"
    fn tier(&self) -> DriverTier;
    fn declared_caps(&self) -> DriverCaps;

    fn spawn(&self, spec: ProcSpawnSpec)
        -> LocalFuture<'_, Result<Box<dyn ProcHandle>, DriverError>>;

    /// daemon 重启后认领活着的 holder 或按原生句柄恢复；绝不静默重发不确定请求
    fn reclaim(&self, record: &ProcRecord, local_rt: Option<&HostProcRuntime>)
        -> LocalFuture<'_, Result<ReclaimOutcome, DriverError>>;
}

pub enum ReclaimOutcome {
    Reattached(Box<dyn ProcHandle>),
    AlreadyExited { exit_code: Option<i32>, final_snapshot: Option<String> },
    LostOrUnknown { reason: String },
}

pub trait ProcHandle {
    fn caps(&self) -> &DriverCaps;
    fn send(&self, input: ProcInput, mode: DeliveryMode)
        -> LocalFuture<'_, Result<SendReceipt, DriverError>>;
    fn interrupt(&self) -> LocalFuture<'_, Result<(), DriverError>>;
    fn kill(&self, reason: KillReason) -> LocalFuture<'_, Result<(), DriverError>>;
    fn events(&self) -> ProcEventStream;

    /// 正交可选能力面（无假实现，混合型驱动可同时返回 Some）
    fn as_terminal(&self) -> Option<&dyn TerminalSurface> { None }
    fn as_structured(&self) -> Option<&dyn StructuredSurface> { None }
}

/// L0（octoii-term holder）及交互式终端驱动实现
pub trait TerminalSurface {
    /// Rex 式分层接入：立即返回当前首屏快照 + 实时字节流 + 后台 scrollback 补齐句柄
    fn attach(&self, viewer: ViewerId, role: ViewerRole)
        -> LocalFuture<'_, Result<TerminalAttachment, DriverError>>;

    /// 显式脱离观察/控制（幂等；TerminalAttachment Drop 或连接断开时亦自动触发）。
    /// 语义约束：
    /// 1. 绝不杀死进程（哪怕是最后一个 viewer 脱离）；
    /// 2. 若当前 Controller 脱离，控制权归为 None（保持原 PTY 尺寸继续后台运行），
    ///    不自动抢交给被动 Observer，等待下一次显式 set_owner / attach(Controller)。
    fn detach(&self, viewer: ViewerId)
        -> LocalFuture<'_, Result<(), DriverError>>;

    fn set_owner(&self, viewer: ViewerId) -> LocalFuture<'_, Result<(), DriverError>>;
    fn resize(&self, viewer: ViewerId, size: PtySize) -> LocalFuture<'_, Result<(), DriverError>>;
    fn send_keys(&self, viewer: ViewerId, keys: &[KeyInput]) -> LocalFuture<'_, Result<(), DriverError>>;
    fn read_screen(&self, tail_lines: usize) -> LocalFuture<'_, Result<ScreenSnapshot, DriverError>>;
}

/// L1（ACP 扩展）与 L2（Codex / Claude / AGY / NativeAgentDriver）实现
pub trait StructuredSurface {
    fn resolve_interaction(&self, resolution: InteractionResolution)
        -> LocalFuture<'_, Result<(), DriverError>>;
    fn configure(&self, patch: DriverConfigPatch) -> LocalFuture<'_, Result<(), DriverError>>;
    fn rewind(&self, target_seq: u64) -> LocalFuture<'_, Result<(), DriverError>> {
        Err(DriverError::Unsupported("rewind"))
    }
}

pub enum ProcEvent {
    AttentionChanged(AttentionState),
    LiveDelta(LiveDelta),               // 仅走 Live Bus，永不写 Siphon
    DurableEvent(ProcLogEntry),         // 写 Session 分区 log/<proc_id>/<seq>
    InteractionRequested(PendingInteraction),
    /// 纯观测配额上报（协议事件 / 响应头 / 429 错误），由非热路径 QuotaTracker 消费
    QuotaObserved(QuotaObservation),
    Exited { exit_code: Option<i32>, final_snapshot: Option<String> },
}
```

### 5.4 统一角色文件（`agents/*.md`）、精简配置轴、引导词装配与双层权限交集

为避免配置概念叠床架屋、同时拒绝造通用动态表单引擎，角色配置、引导与权限收敛为最简四点：

1. **全 OS 唯一角色文件（`~/.config/octoii/agents/<name>.md`）**：
   - 将 L0 模板与 L1/L2 档案彻底合二为一：frontmatter 写 `command:` 即为 L0 裸 PTY 角色（可附 `submit` / `stop` / `sync_snapshot`），写 `driver: codex | claude | agy | native | ext:<id>` 即为 L1/L2 角色；正文即角色开场/追加指令。
   - 非敏感元数据同步进 `Catalog`，人类在 UI/CLI 与父 Agent 调 `proc.agents` / `proc.spawn` 共享同一套唯一文件。
2. **4 个核心旋钮 + 极简 `extra` 透传（不造动态表单 Schema 引擎）**：
   - 日常 99% 只调 4 个 OS 通用旋钮：`model`、`effort: ReasoningEffort::{Minimal, Low, Medium, High, Max}`、`interaction_mode: InteractionMode::{Default, Plan}`、`runtime_mode: RuntimeMode::{Explorer, Default, Auto, FullAccess}`（外加 `account`）。
   - 每个 `ProcDriver` 通过轻量 `DriverDescriptor { models, effort_levels, supported_modes }` 上报可用集合，不支持的值在 UI 明确置灰或直接返回 `Unsupported`，绝不静默假装生效。
   - 各驱动极少数专有开关（如 `fast_mode` / `web_search`）仅用简单透传表 `extra: BTreeMap<String, Value>` 承载（L1 直接透传 ACP `configOptions`），不为两三个冷门选项造通用表单类型系统。
3. **四层引导词装配（`ContextBuilder`）**：
   - 按优先级装配 **① OS 底座引导**（仅 `ProcKind::Agent`，含 `OCTOII_PROC_ID` 与 `--skill` 指针）→ **② 项目与记忆规则**（`AGENTS.md` / 项目规则 / `Memory` 召回 / `SKILL.md`）→ **③ 角色正文**（`agents/<name>.md` 正文）→ **④ 交接上下文**（`Handoff` 叙事与懒加载锚点）。
   - **硬约束**：严禁覆写外部 Agent 官方系统提示词，严禁修改本机 `~/.claude` / `~/.gemini` 目录；L1/L2 仅走官方追加指令通道（如 `--append-system-prompt`、`developer_instructions`、ACP context），且按驱动声明的 `native_context_files` 去重（如已原生读取 `CLAUDE.md` 则不重复注入）；L0 合并为就绪后投递的开场消息。
4. **双层权限交集（`OS Ceiling ∩ Driver Native Mode`）**：
   - **OS 侧（硬强制）**：所有经 `Syscall` 入口的能力与扩展严格受 `Gate`（`RuntimeMode ∩ Workspace Grants ∩ Parent Fence`）约束，子进程派生强制 `child.mode <= parent.mode`。
   - **驱动原生侧（显式映射 + 诚实边界）**：L2/L1 将 `(RuntimeMode, InteractionMode)` 精确映射为原生权限模式，不支持即 `Reject`；L0 裸 PTY 的本机文件访问边界由宿主 OS Sandbox（Seatbelt / Landlock / 只读挂载）兜底，未启用沙盒时在 UI 诚实标注 `Host-Native (Unsandboxed)`。

### 5.5 `QuotaTracker`（多窗口订阅配额追踪器）与 `BudgetPolicy` 联动

面向 Codex / Claude / AGY 等订阅制普遍存在的 **5 小时滚动窗口、7 天周限额与模型独立子桶**，`QuotaTracker` 作为非热路径观察者向 `Gate` 提供水位状态，**严禁后台静默轮询 OAuth 接口**（避免自致 `429`），仅从四条零副作用通道采集：`ProcEvent::QuotaObserved`（L2 协议原生事件与响应头）、被动 `429` 撞墙捕获、`Kernel` 定时器在 `resets_at_ms` 到点零请求触发 `RateLimitRecovered`、以及用户显式手动刷新（带冷却）。

```rust
pub struct QuotaKey {
    pub host: HostId,
    pub driver: String,
    pub account_mode: AccountMode,
    /// None = 全账号共享池；Some("opus") / Some("gpt-5.4") = 厂商独立模型子桶
    pub bucket: Option<String>,
}

pub enum WindowKind {
    Rolling { duration_secs: u64 },      // 5h = 18_000s, 7d = 604_800s
    Calendar { period: CalendarPeriod }, // Daily / Weekly / Monthly
}

pub enum QuotaMeasure {
    PercentUsed { used_pct: f32 },
    Budget { used: u64, limit: u64, unit: QuotaUnit }, // Requests | Tokens | MicroUsd
    ExhaustedOnly,
}

pub struct QuotaWindow {
    pub label: String,                   // "5h" | "weekly" | "opus_weekly"
    pub kind: WindowKind,
    pub measure: QuotaMeasure,
    pub resets_at_ms: Option<u64>,
    pub observed_at_ms: u64,
    pub source: ObservationSource,
}

/// 用户主观预算护栏（由 Gate 结合 QuotaTracker 在派发/每步前评估）
pub struct BudgetPolicy {
    pub max_turns: Option<u32>,
    pub max_wall_time_secs: Option<u64>,
    pub max_tokens_or_cost: Option<CostLimit>,
    pub max_delegation_depth: Option<u8>,
    /// 订阅制配额水位红线：仅保留精准的绝对水位（不设并发下归因不准的单 Proc 增量百分比）
    pub quota_guards: Vec<QuotaBudgetGuard>,
}

pub struct QuotaBudgetGuard {
    pub window_label: String, // 如 "5h" 或 "weekly"
    /// 绝对水位红线（如 85.0）：该窗口总用量达到 85% 即暂停，为人类手工工作预留余量
    pub max_window_pct: f32,
}
```

- **有效健康度合并**：取 `(bucket: None) ∪ (bucket: Some(model_family))` 中最紧的未过期窗口，生成 `Healthy | Pressured | Exhausted | Unknown`，低频节流写入 `Catalog` 分区供 `proc.agents`、桌面状态栏与 iOS 远程派活查看（零敏感凭证）。
- **撞墙 / 触碰护栏处置**：`Proc` 立即进入 `Blocked { kind: QuotaExhausted | BudgetReached }`，严禁死循环重试，提供三种一键路径：**① 经 `Kernel` 定时注册 `resets_at_ms` 持久唤醒到点自动续跑**；**② 在同一 `Session` 内起新 `Proc` 换账号/换驱动携共享 `Artifact` 与 `Handoff` 无缝接力**；**③ 暂停/结束**。若某窗口尚无百分比观测（`Unknown`），`BudgetPolicy` 诚实退回 `max_turns` / `max_wall_time_secs`，绝不凭空估算百分比。

---

## 6. 共用工具分层、自动注入机制与自描述 OS

人类在外部终端（Ghostty / tmux / SSH）中敲的命令、Agent 在进程内调用的 CLI、以及 `octoii_execute` 共享同一套心智模型、同一套工具注册表（`Registrar`）与同一条安全调用网关（`Syscall` + `Gate`）。

### 6.1 工具边界划分：哪些「不注入」，哪些「所有 Agent Proc 共用」

#### ① 不重复注入外部 Agent 的私有手脚（`ToolExposure::NativeOnly`）
- `fs.*`、`shell.*`、`web.*`：外部自治 Agent（Claude Code、Codex、AGY、OpenCode、Pi 等）自带深度优化的本地文件与 shell 工具，重复注入只会污染上下文与工具选择。
- 这些工具仅默认提供给 **`NativeAgentDriver`**（跨机操作远端文件/命令则通过 OS 统一的 `proc` / 跨机执行原语提供）。

#### ② OS 内核标配 7 家族（`ToolExposure::OsCore` — 自动对所有 `ProcKind::Agent` 按权限开放）

| 家族 | 核心动词 | 共用价值 |
| --- | --- | --- |
| **`proc`** | `spawn`、`ls`、`get`、`send`、`keys`、`interrupt`、`wait`、`read`、`attach`、`detach`、`peek`、`kill`、`agents` | 跨 L0/L1/L2 统一进程编排：派生子 Agent、后台跑慢构建/服务不阻塞自身、跨机 `vps/p3`、`wait --children all`、人工接管/脱离、L0 `draft_wait` 礼让人类 |
| **`session`** | `list`、`read`、`search`、`create`、`fork`、`handoff` | 跨工作现场检索上下文、读取授权历史、分叉探索与结构化交接 |
| **`workspace`** | `list`、`read`、`hosts`、`worktree`、`git` (`diff`/`checkpoint`)、`relocate` | 在受授权的项目边界内操作 Worktree、跨机主机清单与异步 Git 检查点 |
| **`artifact`** | `list`、`read`、`create`、`update` | 跨不同厂商 Agent 交接长文档、方案、评审报告与大对象的共享版本化媒介 |
| **`memory`** | `list`、`read`、`search`、`write`、`edit`、`delete` | `global` / `project` / `session` 三级加密记忆与共享 Scratchpad（Claude ↔ Codex ↔ Pi 共用同一份记忆） |
| **`ui`**（合并原 `view`） | `ls`、`status`、`open` (`diff`/`files`/`artifact`/`browser`/`scene`/`html`/`proc`)、`send_to_user`、`shot` | 将高带宽视觉面推给 Octara Display Server、渲染声明式 `ScenePacket`、并用带安全遮罩的 `shot` 自检 |
| **`secret` & `schedule`** | `secret.list` / `secret.request`（直连 `SecuritySurface`）；`schedule.*` | 零明文凭证授权 + 跨重启持久定时/Webhook/外部事件触发 |

#### ③ 自动按策略注入的公共扩展（`ToolExposure::PlatformExtension` — 一次配置，全 OS 所有 Agent 共用）
凡是在 Octoii 中启用且当前 `Workspace` / `Proc` 获授权的扩展，均**自动透明注入所有 `ProcKind::Agent`**，用户彻底告别「给 Claude 配一遍 MCP、给 Codex 配一遍、给 Pi 再配一遍」：
- **Class A（宿主原生扩展，`octoii-ext-host`）**：`preview`（浏览器预览与 DOM/console 抓取）、`device`（iOS/Android 模拟器）、`notify`（原生与 iOS 推送）、`ssh`（显式授权的 Agentless SSH）。
- **Class B（开源标准扩展与统一托管 MCP）**：`forge`（PR / Review / CI）、`issues`（Linear / Jira / GitHub Issues）、`workflows`（可复用耐久脚本）、以及用户在 Octoii 中统一托管的外部 MCP Server（统一走 `ToolAccess` + `SecretRef` 零明文代理）。

### 6.2 面向所有 `ProcKind::Agent` 的统一自动注入机制（三路归一）

无论底层是 L0、L1 还是 L2，内核在启动 `ProcKind::Agent` 时自动装配对应的传输桥接，最终**全部收敛到同一个 `Syscall` 网关**（经 `Gate` 统一执行 `ProcToken` 鉴权、`ToolAccess` 交集、预算与签名审批裁决，以及幂等回执）：

| Agent 进程层级 | 启动时自动注入方式（用户零配置） | Agent 侧调用形态 | 上下文开销 |
| --- | --- | --- | --- |
| **L2 · `NativeAgentDriver`** | 进程内直连 `Syscall` | 内建 QuickJS-NG `execute`（`search()` + `tools.*`）+ 直连 `secret.request` | 极低（按需 `search()`） |
| **L1 / L2 · 支持 MCP 的外部 Agent**（Claude / Codex / AGY / OpenCode / ACP） | Daemon 动态挂载每进程隔离的本地受控 MCP 端点（绑定短生命周期 `ProcToken`）+ 注入精简 OS `--skill` 提示 | 仅暴露 **2 个极简入口**：`octoii_execute(code)`（CodeMode 发现并批量调 OS 7 家族 + 所有已启用扩展/托管 MCP）+ `octoii_request_secret(...)`（直连宿主 `SecuritySurface`） | 极低（不把 80 个工具定义塞进上下文） |
| **L0 · 裸 PTY Agent（无 MCP / 任意 CLI）** | Daemon 自动注入进程环境变量：<br>`OCTOII_PROC_ID`、`OCTOII_SESSION_ID`、`OCTOII_SOCK`、`OCTOII_TOKEN`；`agents/*.md` 首条消息自动附带 `octoii --skill` 引导 | 直接执行人机同构的 `octoii proc/artifact/memory/ui ...` CLI，或通过 `octoii exec "<js/ts>"` 调用完整 CodeMode 与全部公共扩展 | 极低（一页式 `--skill` 按需阅读） |

> **子进程权限衰减律与 L0 环境变量最小权限（不可绕过）**：
> 1. 当父 `Proc` 通过 `proc.spawn` 派生任何子 `Proc`（包括 L0 裸终端 Agent）时，内核为子进程签发的 `OCTOII_TOKEN` / MCP 能力边界强制满足 **`child.mode <= parent.mode`**（权限只能收敛，绝不可提权）；跨机转发同时携带不可篡改的 `origin_fence`。
> 2. **L0 vs L1/L2 安全等级诚实区分**：L0 的 `OCTOII_TOKEN` 位于进程环境变量中，会被其启动的子命令（如 `npm install`、`build.rs`、`pytest`）继承；因此 **L0 `OCTOII_TOKEN` 默认仅授予最小能力子集**（`proc` 自身子树、`artifact`、`ui(open)`、`session(read_self)`），**默认不授予全局 `memory:read` 与 `ui:shot`**（需在 `agents/<name>.md` 中显式开启）。而 L1/L2 通过私有本地 MCP 通道持有令牌、绝不暴露进 shell 子进程环境变量，天然具备更高的隔离等级。

### 6.3 自描述 OS（`--skill`）

提供精简、始终与当前二进制版本一致的自描述手册：
- `octoii --skill`（Kernel 与共享扩展手册）：教会任意 L0/L1/L2 Agent 如何用 `octoii proc spawn/send/wait/read` 派生子任务、如何避免阻塞自身（慢构建/CI 放后台 `proc`）、如何通过 `octoii exec` 发现并调用统一托管扩展，以及如何使用跨机地址与共享 `Artifact/Memory`。
- `octoii ui --skill`（Display Server 手册）：教会 Agent 如何在获得授权的前提下把 `Diff / Files / Artifact / Browser / ScenePacket` 呈现给用户并用 `octoii ui shot` 自检渲染结果。

---

## 7. 跨主机执行与 `octoii-term` 统一底座

- **零损耗整合执行与沙盒底座**：将原 `siphon-sandbox` 移出 Siphon 后**零损耗拆分归位**——XNU PTY 退出防死锁与 PID 防复用防护迁入 `octoii-term`、Seatbelt/Landlock/Seccomp 与 FD-Safe `PathPolicy` 迁入 `octoii-sandbox`、防调包签名远端执行状态机（`remote/managed/output`）直接升级为 `octoii/exec/v1` 核心实现，彻底替代过去分散的四套并行进程路径。
- **分级重启恢复语义（诚实区分 L0 与 L1/L2）**：
  - **L0 持久终端（`octoii-term-holder`）**：由独立哑 `holder` 托管，关闭 GUI、SSH 断网或重启/升级 `octoii-daemon` 均**真正保持子进程存活且 0 字节丢失**（`survives_daemon_restart = true`）；
  - **L1/L2 结构化 Agent**（依赖 stdio JSON-RPC + daemon 内本地 MCP 端点）：正常升级采用 **`GracefulDrain`**（停止接新轮次、等活跃轮次完成后重启，通过本机 `HostProcRuntime` 中保存的 `provider_session_id` 执行 `native_resume` 续接）；若 daemon 在轮次中途硬崩溃，诚实标记该轮为 `Unknown` 并在重启后对账/恢复，**绝不强造“stdio + MCP 透明跨硬崩代理”**。
- **多机统一寻址**：通过 `octoii-tunnel`（E2EE QUIC）或 `Remote-SSH`（复用 `~/.ssh/config`、`ProxyJump`、自动 bootstrap 远端 daemon），远端机器上的进程统一以 `<host>/<proc_id>`（如 `vps/p3`）进入同一进程表与注意力流。
- **输入控制权与执行授权分离**：借鉴 Rex `own_block`，多客户端可同时观察同一 L0 PTY，显式接手决定键盘输入与窗口尺寸；而受保护的远程执行仍严格校验 `octoii/exec/v1` 租约与 `SignedApproval`。

---

## 8. Octara Display Server 化与终端互补联动

在 Agent-OS 视角下，不再陷入「TUI 与 GUI 谁当主界面」的对立，而是 **Kernel 无头常驻 + Display Server 专攻高带宽视觉面**：

### 8.1 职责互补
- **终端 / CLI / 轻量伴侣 TUI**：在 Ghostty / tmux / SSH 中提供零摩擦键盘操作、进程编排、管道组合与状态雷达。
- **Octara Display Server（macOS + iOS）**：专注终端天生吃力的 4+2 视觉与安全能力：
  1. **Browser**（网页/本地服务实时预览与调试）
  2. **Diff / Changes**（代码改动审阅与行级评论）
  3. **Files**（文件树、大文件与图片浏览）
  4. **Artifacts & `ScenePacket`**（长文档共创、排版与 120Hz 原生图表）
  5. **真交互 VT 终端窗格**（升级现有 [terminal.rs](../../crates/octoii-ui-views/src/views/terminal.rs)，使单窗口内也可直接运行全屏 TUI 与 Peek）
  6. **宿主独占 `SecuritySurface`**（Touch ID / Face ID 生物审批与 `Redacted<T>` 凭证录入）

### 8.2 双向联动与受控可编程性
- **TUI / Agent → Display Server**：
  - `octoii ui open <diff|files|artifact|browser|proc> [--session <id>] [--target <ref>] [--focus false]`：在终端里按一个快捷键（或由 Agent 调用），立即在 Octara 窗口中打开对应视觉面；支持 **Stage 视觉伴随模式**（隐藏冗余对话栏，100% 面积展示 Browser/Diff/Files/Artifact 并可选自动跟随当前 `Session`）。
  - `octoii ui shot [path]`：导出 Display Server 当前帧 PNG 供 Agent 视觉自检；**安全硬约束**：截屏路径必须由宿主强制剔除/遮罩任何 `SecuritySurface` 与 `Redacted<T>` 区域，防止凭据泄漏。
  - **全 OS 唯一脚本引擎（不引入 Lua）**：不引入第二套 C 虚拟机（如 Lua），也不引入 Herdr 式无沙盒任意 JS Mods；全 OS 统一使用 **`octoii-script`（QuickJS-NG v0.18.0，擦除式 TS/JS + 自动生成 `octoii.d.ts`）**，一套引擎通吃 CodeMode、耐久工作流、沙盒扩展与用户本机工作台配置（`~/.config/octoii/init.ts`，支持快捷键、布局与受控面板；人类有 IDE 补全、Agent 修改配置零障碍）。Agent 与社区扩展的动态 UI 统一走声明式 `ScenePacket`（`octara.scene/1`）。
- **Display Server → TUI / Proc（反向回流）**：
  - 在 GUI 的 `Changes` 中写行级评语、在 `Artifact`/`Files` 中划词点 `Cite`、或在 `Browser` 中抓报错/截图，结果直接通过 `octoii-daemon` 注入当前活跃 `Session` / `Proc` 的暂存草稿区或直接 `proc.send`。

---

## 9. 开源与闭源分层边界（渐进式 Open-Core 策略）

遵循 **「组件级先行开源（模式 C），为未来可选开源无头本地内核（模式 A）保留清晰边界」** 的策略，避免架构高速演化期的跨仓维护地狱，同时把生态飞轮与核心商业护城河彻底分清。

### 9.1 仓库与组件归属矩阵

| 类别 | 组件 / 仓库 | 许可与定位 | 战略目的 |
| --- | --- | --- | --- |
| **开源层（MIT OR Apache-2.0）** | `octoii-e2ee` · `octoii-tunnel` · `octoii-ai` | 已有开源基础库（crates.io） | 加密与传输层**公开可审计**（建立用户信任），模型与传输词汇标准统一 |
| **开源层（MIT OR Apache-2.0）** | `siphon-sdk`（新增极薄安全绑定 crate） | 封装预编译 `libsiphon` 的稳定 C-ABI（`siphon_abi_v1`），暴露安全 `StateStore` 实现 | 让 Octoii 与开源部分零私有 Siphon 源码依赖，上层 0 行 `unsafe` |
| **开源层（MIT OR Apache-2.0）** | `octoii-term`（新增独立 crate） | 跨平台持久 PTY holder + OSC 7501/7577 解析 + VT 快照协议 | 完全产品无关的底层基础设施，借助社区打磨 macOS / Linux / WSL / Windows 终端细节并获取开发者口碑 |
| **开源层（MIT OR Apache-2.0）** | `octoii-harness-*`（`octoii-works/octoii-harness`） | L1/L2 外部 Agent 协议适配器（ACP 最新协议兼容 v1 / Codex / Claude / Plugin） | 社区协同跟进外部 CLI 协议变更，零内核侵入接入新 Agent |
| **开源层（MIT OR Apache-2.0）** | `octoii-extensions` + `agents/*.md` 角色库 + `--skill` 规范 | 社区扩展（`forge` / `issues` / `workflows` / L1 Driver 扩展）与统一角色档案库 | 建立繁荣的扩展与角色生态；可选同步开源 `octoii-script`（QuickJS-NG 沙盒层）便于社区本地调试 |
| **闭源层（核心护城河）** | **Siphon**（瘦身聚焦后的加密状态与 E2EE 同步引擎 + Blind Hub） | 私有核心引擎 | PackStore、E2EE 多端增量同步、冷归档、在线 GC、托管盲中继——最硬的技术壁垒与订阅付费底座 |
| **闭源层（商业产品）** | **Octoii 产品内核集成**（`ProcKernel` + Siphon 适配 + 安全围栏 + `octoii-daemon`） | 私有产品仓库 | 现阶段保持单仓高速演进；通过抽象 `StateStore` Trait 隔离 Siphon，为未来按需开源「本地无同步版无头内核 + CLI」留出零重构出口 |
| **闭源层（商业产品）** | **Octara Display Server（macOS 原生桌面 + iOS App）** & `octoii-ext-host` | 私有旗舰客户端 | 120Hz Metal Glass 视觉工作台（Browser / Diff / Files / Artifacts / 真终端 / Stage 联动）、iOS 口袋控制塔、Touch ID / Face ID `SecuritySurface` 与本地 OS 集成 |
| **闭源层（商业服务）** | **Cloud Sync / Blind Relay / Cloud Node / 团队 Roster** | 托管 SaaS 服务 | 个人多端云同步中继、云端常驻执行节点、企业/团队审计与权限管理 |

### 9.2 依赖方向硬不变量

1. **开源 crate 严禁反向依赖闭源组件**：`octoii-term`、`octoii-harness-*`、`octoii-extensions`、`octoii-e2ee`、`octoii-tunnel`、`octoii-ai` 绝不依赖 Siphon 或任何 Octoii 闭源 crate。
2. **内核通过抽象 `StateStore` Trait 接入 Siphon**：`ProcKernel` 仅面向抽象状态与信箱 Trait 编程（同步满足第 3.1 节的双向隔离约束）。闭源发行版注入 Siphon 后端；若未来决定将本地单机版无头内核与 CLI 开源以扩大分发，只需替换轻量本地存储后端即可，完全不触及 Siphon、桌面端与 iOS 闭源资产。

---

## 10. 资产保留与演进路线（换心脏、保肌肉）

| 现有资产 | 处置方式 |
| --- | --- |
| **Siphon**（PackStore / Blob / 自动冷归档 / `siphon-node` 多分区总管 / E2EE Sync / Blind Hub / 灾备） | **9 个核心 crate 全部保留并藏于极简 FFI 之后**（仅删 `siphon-durable` Turn 执行器主体，将 `siphon-sandbox` 与 `siphon-octoii-bridge` 零损耗迁回 Octoii，实现与业务 Scope 双向解耦） |
| **安全体系**（`octoii-e2ee` / `octoii-tunnel` / `Secrets` / `SecuritySurface` / `ToolAccess`） | **完整保留**，作为 `ProcKernel` 与 Display Server 的不可绕过底座 |
| **Octara 四层 UI 与 iOS 基础** | **完整保留**，从绑定 `Thread` 泛化为绑定 `Session/Proc`，补充 Display Server IPC、Stage 模式与真 VT 终端 |
| **`octoii-harness-*` & `octoii-script`** | **完整保留并精准归位**：前者成为 L1/L2 Driver 实现，后者继续承担沙盒脚本与耐久工作流 |
| **`octoii-core` + `octoii-runtime` 调度中心** | **核心重构**：将 `AgentMachine` 拆解并降级为内置 L2 驱动 `NativeAgentDriver`，新建极简 `ProcKernel` 统一管理 `Session`、`Proc`、IPC 与注意力流 |

### 建议分阶段推进（垂直切片优先，待里程碑授权后启动）
1. **Slice 1（最快日常自用闭环 — 先用纯 Rust `LocalStateStore`，不急背 FFI 发布税）**：落地独立开源组件 `octoii-term` + `octoii-term-holder`、极简 `ProcKernel`、`AmbientLocal` 账号与 `agents/*.md`、`octoii proc` CLI/`--skill`、以及 Octara **Stage 视觉伴随模式**（`ui open/do/shot` + Follow + 反向回流）。在日常 Ghostty + Stage 使用中把 `StateStore` / `ProcDriver` 契约彻底打磨稳定。
2. **Slice 2（契约稳定后一刀切 Siphon 收束 + `siphon-sdk` C-ABI）**：按 [RFC-0002](0002-siphon-slimming-and-state-store.md) 清理 `siphon-durable` Turn 执行器、将 `siphon-sandbox` 与 `siphon-octoii-bridge` 零损耗迁回 Octoii、将 `siphon-node` 收编至 `siphon-ffi` 内部并构建开源 `siphon-sdk`（9 数据面原语默认逆序 scan + 自动冷归档 + `StorageAdmin` 含 `drop_partition` 与离线灾备），以 `SiphonSdkStateStore` 无缝替换 `LocalStateStore`，一次性点亮 E2EE 多端同步、Blind Hub 与 `QuotaTracker` 跨端可见。
3. **Slice 3（L1/L2 完整归位与 `NativeAgentDriver`）**：将 `Codex`/`Claude`/`AGY`/ACP（最新协议兼容 v1）/`NativeAgentDriver` 全面接入新内核与 `Syscall`；补齐本地派生跨 Session 全文搜索索引。
4. **Slice 4（跨机 `vps/p3` + 内置真 VT 终端 + iOS 适配）**：统一 Remote-SSH / Tunnel `octoii/exec/v1`、升级 Octara 内置 GPU 真 VT 终端窗格、完成 iOS 对 `Blocked`、L0 停稳快照、在线实时终端与 Face ID 离线 `Mailbox` 的完整适配。

---

## 11. 已拍板的关键设计决议（Decision Log）

以下 6 项原 Open Questions 已全部达成共识并锁定为新架构契约：

### D-1：Siphon 底层术语与分区粒度
- **术语去 `Scope` 化**：Siphon 底层统一采用纯存储视角的中性命名 **`Partition`**（`PartitionId` / `PartitionSpec`），与 `StateStore` 契约完全对齐，杜绝与业务概念混淆。
- **分区粒度**：应用层映射坚持 **「1 个 `Session` = 1 个 `Partition`」**（外加 `Catalog` / `Secrets` / `Memory` 三个全局分区），确保 iOS 按需只拉取活跃任务、历史任务独立归档与 GC、且各任务 Lease 互不阻塞。

### D-2：L0 进程停稳快照触发时机与防泄密（极简无启发式）
- **触发规则**：
  - L0 Agent 仅在 **OSC 7501 `blocked / done / error`**、**进程退出**、或**人类手动触发**时精准截取 1 份去重纯文本可见屏快照（≤16 KiB）写入 Siphon；**不引入静默计时器启发式**。
  - `ProcKind::Plain`（`zsh` / `nvim` / `cargo watch` 等）：默认**不自动拍快照进 Siphon**。
- **防泄密**：每角色/每进程提供 `sync_snapshot = true | false` 开关；冷快照写入 Siphon 前仅校验当前 Vault 已知 `Redacted<T>` 哨兵值精确命中替换，不做易误伤的复杂正则脱敏引擎。

### D-3：跨机混合 `Session`（本机 + `vps/p3`）的 Lease 与离线同步（零脑裂）
- **唯一硬规则：永远不跨机抢占 Lease**：
  - **主控机在线时**：`Session` 的唯一写入 Lease 归主控机（如 Mac），远端 `vps/p3` 通过 `octoii/exec/v1` 实时推送热流与冷事件，由主控机统一落盘。
  - **主控机离线时（已配对 Siphon 远端节点）**：远端 `vps` **绝不抢占 Lease**，只通过 `MailboxStore::enqueue` 追加写入 `Blocked` 状态与停稳快照，经 Blind Hub 同步至 iOS；**iOS 读侧自动把 `Session` 主流与 `Mailbox` 待处理最新状态合并呈现**，彻底杜绝分布式 Lease 抢占脑裂；主控机重新上线后通过 `WriteOp::AckMailbox` 原子收敛进主流。
  - **临时 Remote-SSH 节点**（未加入 Roster）：远端本地暂存缓冲，待主控机重连后补交。

### D-4：L1 社区 Driver Extension 的协议策略
- **唯一 L1 协议栈为 ACP**：**默认协商 ACP 最新稳定协议，同时向下兼容 ACP v1**（按握手协商出的协议版本与能力渐进启用高级特性），不在内核中额外引入第二套 QuickJS 行协议解析器。
- 未支持 ACP 的 CLI 工具由 **L0 Raw PTY + Markdown 模板**零成本兜底；需要结构化体验时由社区通过薄 ACP shim 接入。

### D-5：Octara Display Server 焦点礼仪与 `ui shot` 权限
- **焦点礼仪**：Agent 调用 `octoii ui open / do` 时**默认强制 `focus = false`**（仅静默更新 Stage 面板或在侧栏轻提示，绝不强抢用户输入焦点）；人类手动在终端执行 CLI 则默认 `focus = true`。
- **`ui shot` 权限与安全遮罩**：对 `Artifact / Diff / Files / ScenePacket` 视图归入 `view:read`；对 `Browser` 视图单独要求 `preview:capture` 且仅限受控 preview tab；宿主渲染输出层**硬性遮罩/剔除所有 `SecuritySurface` 与 `Redacted<T>` 区域**。

### D-6：桌面端推进顺序（外部终端 + Stage 优先，再补内置真 VT）
- **Slice 1 优先落地「外部终端（Ghostty / tmux）跑 `octoii` CLI/伴侣 TUI + Octara Stage 视觉伴随窗（Browser / Diff / Files / Artifacts）」**，复用 M4B 现有视觉能力以最快速度闭环日常工作流；
- **Slice 4 再补齐 Octara 内置 GPU 真 VT 终端窗格**，实现单窗口一体化体验；两阶段 100% 共用同一套 `octoii-term` 与 `ProcKernel` 底座。
