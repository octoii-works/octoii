# RFC-0001：Octoii Agent-OS 内核与 Siphon 边界设计

- **状态**：Proposed（面向 Slice 1 实施基线；不影响当前 [ARCHITECTURE.md](../ARCHITECTURE.md) 活跃里程碑代码与锁文件）
- **日期**：2026-12-04
- **关联文档**：[ARCHITECTURE.md](../ARCHITECTURE.md) · [HARNESS.md](../HARNESS.md) · [TOOLS.md](../TOOLS.md) · [UI_DESIGN.md](../UI_DESIGN.md) · [RFC-0002](0002-siphon-slimming-and-state-store.md) · [RFC-0003](0003-octoii-term-spec.md) · [RFC-0004](0004-octara-display-server.md)

---

## 1. 背景与问题诊断

Octoii 在 [ARCHITECTURE.md](../ARCHITECTURE.md) 中将自身定位为 **local-first, end-to-end encrypted personal AI OS**，并在 M1–M4B 建立了扎实的基础设施：Siphon 加密同步底座、安全围栏（`ToolAccess` / `Secrets` / `SignedApproval` / `SecuritySurface`）、Octara 120Hz Metal GUI（`Changes` / `Files` / `Artifact` / `Browser`）以及 `octoii-harness` 适配器。

但在真实使用与调研 Herdr（`herdr-core` + `herdr-app`）及 Rex 后，v4 内核暴露出三个根本性的结构摩擦：

1. **内核抽象倒置（ReAct 循环绑架了 OS）**：v4 以 `AgentMachine`（自研 Durable ReAct 循环）作为内核中心，再把 `codex app-server`、`claude stream-json`、`agy acp`、`opencode` 等外部 Agent 塞成 `StepDriver`。而这些工具本身就是自带账号配置、自带上下文与工具循环的**完整自治进程**，强行纳入统一 ReAct 状态机造成极高阻抗，同时把 shell、构建服务、裸跑的 CLI/TUI Agent 排除在内核一等公民之外。
2. **Siphon 职责过载且与产品概念双向渗透**：当前 [Cargo.toml](../../Cargo.toml) 引入了 11 个 Siphon crate，让存储与同步底座背负了 `siphon-durable`（LLM Turn 状态机）、`siphon-sandbox`（RE v3 进程执行，与 `octoii-term` / `remote_exec` 重复）、`siphon-node`（MLFQ Actor 调度）和 `siphon-octoii-bridge`（产品桥接）。同时，`siphon_store::ScopeId` 直接渗透进 `octoii-core` 多个领域模块，产品层的 `Scope` 概念与底层存储边界耦合过紧。
3. **GUI 与终端/Agent 的协作不够 OS 化**：Octara GUI 拥有极强的视觉审阅能力（Browser / Diff / Files / Artifacts / Touch ID），但尚未作为「可被人类与 Agent 共同编排的 Display Server」开放受控命令面；终端侧也缺少人机同构的进程控制动词与自描述能力（`--skill`）。

### 核心转向

将 Octoii 从 **「以 Durable ReAct 为中心的 AI Workbench」** 重构为 **「以平等 `Proc` 为中心、Siphon 收束为加密 `Volume` 引擎、Octara 作为受控 Display Server 的 Agent-Native OS」**。

### 全栈统一术语锚点（冻结词表）

- **顶层工作组织**：**`Workspace` → `Session` → `Proc`**（磁盘静态角色定义叫 **`Agent`** = `agents/*.md`；外部 Agent 原生会话 ID 显式命名为 `provider_session_id`）。
- **进程驱动四类**：**`Pty`**（任意 CLI / TUI / Shell）· **`Acp`**（开放协议驱动，默认优先协商 ACP v2（`protocolVersion = 2`），向下兼容稳定 ACP v1（`protocolVersion = 1`），含 `agy acp` / `opencode` / `gemini` / `goose` / `kimi` / `kiro` 及社区扩展）· **`Direct`**（官方专有协议深度集成：`Codex` / `Claude`）· **`Builtin`**（内置循环，支持确定性 Checkpoint/Rewind 与 `octoii-script`）。
- **内核四模块**：**`Kernel`** · **`Gate`** · **`Syscall`** · **`Drivers`**。
- **Siphon 底层存储**：**`Volume`**（独立加密卷）· **`VolumeStore` / `VolumeAdmin`**（`siphon-sdk` 拥有的通用存储契约）· **`OctoiiStore`**（`octoii-storage` 拥有的产品领域存储契约）· **`Cursor`**（私有不透明、绑定 `VolumeId` 的已验证水位）· **`ReadView`**（全异步只读视图）· **`StagedBlob` → `BlobRef`**（两阶段原子 GC pin 移交与不透明能力句柄）· **`Inbox` / `Outbox`**（脱机入站提案箱 vs 跨 `Session` 持久出站队列）· **`tombstone_volume`**（前台立墓碑 + 后台 GC 回收）· **`Archive`**（自动热转冷分段归档）vs **`Backup`**（离线全密文灾备包）。
- **终端与 GUI**：**`octoii-term-holder`**（单控源哑持有器）· **`Observer` / `Controller` / `Injector` / `Kill`** · **`draft_wait`** · **`Display Server`** · **`Stage`** · **`Peek`** · **`Blocked`** · **`AnchoredDraft`** · **`SecuritySurface`**。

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
│  Pty:     Raw PTY + agents/*.md（任意 CLI/TUI/Shell，零代码复用宿主环境）      │
│  Acp:     ACP v2 优先 / v1 兼容（agy acp · opencode · gemini · 社区 driver.toml）     │
│  Direct:  Proprietary Drivers（Codex app-server · Claude stream-json）         │
│  Builtin: BuiltinAgentDriver（内置循环 + 确定性 Checkpoint/Rewind + 脚本流）   │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 2 · Octoii ProcKernel（无头 OS 进程微内核 · 4 模块：Kernel/Gate/Syscall/Drivers）│
│  统一扁平 ProcTable（最多 1 层派生 · 授权 holder 跨重启保活）· 统一 IPC       │
│  统一状态机（ProcState: Blocked/Exited/NeedsHandoff）· 跨机 octoii/exec/v1     │
│  统一安全围栏（Gate: AccessMode · SignedApproval · DispatchLog · Secrets）   │
├──────────────────────────────────────────────────────────────────────────────┤
│ Layer 1 · Siphon（产品无关的加密本地优先状态与 E2EE 同步引擎 · VolumeStore）    │
│  本地段式 PackStore + FastCDC Blob + 自动 Archive · 加密 Volume (Fenced/LWW)  │
│  内部 siphon-node 多卷冷热总管/MLFQ/SyncMux/GC · E2EE Sync + Blind Hub + Backup│
└──────────────────────────────────────────────────────────────────────────────┘
```

---

## 3. Siphon 极简边界与「双向不泄露」原则

### 3.1 双向隔离与契约单一归属

1. **向下隔离（Octoii 领域不泄露进 Siphon）**
   - Siphon **彻底不知道** `Catalog`、`Secrets`、`Memory`、`Workspace`、`Session`、`Proc` 或 `Turn` 的存在。
   - 在 Siphon 视角下，它只管理由调用方声明的**不透明加密存储卷（`Volume`）**：16 字节不透明 `VolumeId` + 通用策略配置（`VolumePrivacy`、`MergeRule`、Lease、`ArchivePolicy`、`DeviceRoster`）。
   - 「1 个 `Session` = 1 个 `Volume`」「`Secrets` 使用 `VolumePrivacy::Strict`（禁压缩 + Padmé 填充）」「`procs/<proc_id>` 的键布局」全部归属产品存储适配层 **`octoii-storage`（`OctoiiStore`）**，而非 Siphon 内置概念。
2. **向上隔离（Siphon 原语不泄露进 Octoii 领域契约）**
   - `octoii-core` / `octoii-client` / UI / CLI / Extension 仅使用强类型领域标识（`WorkspaceId`、`SessionId`、`ProcId`、`ArtifactId`、`ApprovalId`），不再直接引入 `siphon_store::ScopeId` 或 `siphon_db::Scope`。
3. **单一契约 Owner（避免双头定义）**
   - **`siphon-sdk`**：仅拥有产品无关的通用存储接口 **`VolumeStore` / `VolumeAdmin`** 与预编译 `libsiphon` 的稳定 C-ABI 封装；
   - **`octoii-storage`**：作为唯一产品适配层，把 `VolumeStore` 映射为强类型业务接口 **`OctoiiStore`**，拥有键空间编码、确定性 `VolumeId` 派生、跨 `Session` 的 `Outbox` 与审批/效应协调。

### 3.2 Siphon 边界收束与零误伤归位清单

经逐模块核查极端场景设计，**不盲目大删 Siphon 既有护城河**：仅在最后一个消费者迁出后删除 `siphon-durable` 的 LLM Turn 执行器主体，并将非存储 crate 零损耗迁回 Octoii；**9 个核心 Siphon crate 全部保留并收编在 `VolumeStore` / `siphon-ffi` 之后**：

| 模块 / 能力 | 归属决策 | 理由与极端场景保全 |
| --- | --- | --- |
| `siphon-store` / `siphon-db` / `siphon-tokio` / `siphon-kernel` | **保留并默认开启最优机制** | 本地段式 `PackStore` 4 KiB 单日志 Group Commit、FastCDC Blob（`stage_blob` + `BlobRef` 原子 pin）、TOAST 大值溢出、3-Way Merge、Fenced CAS、LWW-HLC、Prefix Watch / `DeltaRing`、`ObjectChunkStore`/`TieredStore`、`O_DIRECT`/`io_uring` 与可选索引全部保留 |
| `siphon-sync` / `siphon-hub` / `siphon-net` | **保留并按 `TargetProfile` 自动装配** | 持久双向增量同步（SY v2 + 控制/批量双车道 + 可选 RIBLT）、Blind Hub 密文中继、`BinaryFuse` 盲存储 GC（含 `GcPublicationFenced`）与 `siphon-net` 移动弱网/云端加速层 |
| `siphon-node`（多卷引擎总管） | **保留在 Siphon 内部（藏于 FFI 后）** | 不再作为 Octoii 外部 Actor 调度器暴露；在「1 `Session` = 1 `Volume`」下承担 `libsiphon` 内部数千卷的 `Cold ↔ Warm ↔ Active` 休眠（64B 元数据）、`SyncMux` 信用复用、全盘 `GcCoordinator` 与 P0/P1/P2 公平调度 |
| `inbox` + 自动冷归档 `archive` | **从 `siphon-durable` 抽离并入 `siphon-db`** | 完整保留 `inbox.rs` 的整头确认、受控 `GcPublicationFenced` 重基与防篡改隔离消费；完整保留 `archive.rs` 条数+字节双限、覆盖校验与单笔 CAS 封存，内置为 `siphon-node` P2 自动冷归档 |
| `siphon-durable`（LLM Turn 执行器主体） | **待 Slice 3 最后一个消费者迁完后删除** | 外部 Agent 自带执行循环；原 `signal/outbox`、`alarm`、effect 失租取消迁入 `ProcKernel`；`Builtin` 与 `octoii-script` 的 Checkpoint/Rewind 使用普通 KV（`driver/<proc_id>/ckpt/<turn>`）+ `StagedBlob`/`BlobRef` + Fenced CAS，且严格隔离不回滚同 `Session` 兄弟工件 |
| `siphon-sandbox`（PTY / OS Sandbox / RE v3） | **移出 Siphon，零损耗拆分归位** | XNU `release_pty_exit` 与 `ProcessIdentity` → `octoii-term`；Seatbelt/Landlock/Seccomp/FD-Safe `PathPolicy` → `octoii-sandbox`（PTY 在 `pre_exec` 原子执行 `cwd FD → setsid/ctty → isolation.apply()`，非 PTY 批命令执行 `cwd FD → setpgid → isolation.apply()`）；`remote/managed/output` 防调包签名执行、执行宿主持久预留日志与跨 `fencing_epoch` 围栏 → `octoii/exec/v1` |
| `siphon-octoii-bridge` | **移出 Siphon 仓库** | 迁回 Octoii 作为可选 HTTP/SSE/MCP 外部桥接扩展，彻底消除 Siphon 对产品层的反向依赖 |

### 3.3 `VolumeStore` Trait 族精确 Rust 契约（通用存储 ABI）

遵循 **「机制（How）留在 `libsiphon` 内部按最优默认运转，语义（What）、不可变安全边界与声明式策略才过接缝」** 原则，`siphon-sdk` 暴露 **4 个数据面 Trait + 1 个控制面 Trait（`VolumeAdmin`）**，全部基于 `?Send` `LocalFuture` 与不透明 `VolumeId([u8; 16])` 工作；读侧客户端仅获签发其获授权的卷信封，编译期与运行期双重杜绝 UI 持写锁或越权读 `Secrets`：

```rust
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct VolumeId(pub [u8; 16]);

/// 私有不透明已验证水位：绑定 VolumeId，内部封装 (epoch, seq, key_epoch, head_hash)，
/// 防止跨卷互换游标、同位置分叉与密钥代次回退
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Cursor {
    volume: VolumeId,
    epoch: u64,
    seq: u64,
    key_epoch: u32,
    head_hash: [u8; 32],
}

/// 不透明可序列化持久 Blob 能力句柄：内部完整承载底层 64B 解密能力 + key_epoch + size，
/// 由 StagedBlob 经 commit 原子转正，跨设备读取与密钥轮换零信息丢失
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct BlobRef {
    /* opaque capability handle: 64B cap + key_epoch + size */
}

/// 暂存态 Blob 句柄：持有本机内存活 GC pin；Drop 时若未随 commit 移交则自动释放 pin
/// （注意：本机内存 pin 对离线远端 Blind Hub 不可见，只有随 commit 发布后才进入 Hub GC 根）
pub struct StagedBlob { /* opaque engine pin handle */ }
impl StagedBlob {
    pub fn blob_ref(&self) -> &BlobRef { /* ... */ }
}

/// 随行登记的 Blob 引用集合：同时支持新暂存的 StagedBlob 与从已验证 ReadView 续链的既有 BlobRef
pub enum BlobAttach {
    Staged(StagedBlob),
    Existing(BlobRef),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VolumePrivacy {
    Standard,
    /// 映射到 Siphon FramingProfile::HighSensitivity（禁压缩 + Padmé 填充 + 独立信封授权）
    Strict,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MergeRule {
    Fenced,
    LastWriteWins,
}

/// 扫描方向：默认逆序（最新在前），命中单流热尾时高效定位，不误触冷归档段
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScanOrder {
    #[default]
    Desc,
    Asc,
}

/// 声明式自动冷归档策略（仅允许 AppendOnly 前缀；按定长二进制流前缀切分，绝不依赖 '/' 分隔符）
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchivePolicy {
    pub prefix: Bytes,             // 例如 b"log/"
    pub stream_prefix_len: usize,  // 例如 16（紧跟 prefix 后的定长 16B 二进制 ProcId）
    pub hot_tail_keys: u32,        // 默认参数：512
    pub segment_keys: u32,         // 默认参数：1024（条数上限）
    pub segment_max_bytes: u32,    // 字节上限（与条数双限，对齐 Siphon archive.rs 预算）
}

/// 扫描分页结果：遇未下载的离线冷段时可返回已读前缀 + 显式缺失冷段提示
pub struct ScanPage {
    pub entries: Vec<(Bytes, Bytes)>,
    pub next_cursor: Option<Bytes>,
    pub cold_gap: Option<BlobRef>, // 离线缺冷段时显式告知，绝不静默截断
}

pub enum AdvanceOutcome<V> {
    UpToDate,
    Advanced(V),
    /// Pack 跨段翻转或跳跃导致连续性不可证时显式要求重同步
    ResyncRequired { current: V },
    // 同位置异哈希或 key_epoch 回退直接返回 Err(StoreError::IntegrityViolation(...))
}

pub struct LeaseGuard {
    pub volume: VolumeId,
    pub epoch: u64,
    pub holder: HostId,
    pub expires_hlc: HlcTimestamp, // 完整保留底层 HLC (physical_ms, logical, node)，不截断精度
}

/// ① 纯读 + 原子起始订阅（供 octoii-client / UI / CLI / iOS 零写锁直读；仅能打开已获授权的 Volume 信封）
pub trait VolumeReader {
    type View: ReadView;

    fn open_view(&self, volume: VolumeId)
        -> LocalFuture<'_, Result<Self::View, StoreError>>;
    fn advance(&self, volume: VolumeId, from: &Cursor)
        -> LocalFuture<'_, Result<AdvanceOutcome<Self::View>, StoreError>>;
    /// 原子返回首个已验证视图 + 从该 Cursor 无缝续订的变更流（同时涵盖 canonical 推进与 detached Inbox 更新通知）
    fn watch_prefixes(
        &self,
        volume: VolumeId,
        from: Option<Cursor>,
        prefixes: Vec<Bytes>,
    ) -> LocalFuture<'_, Result<(Self::View, WatchStream), StoreError>>;
}

/// 全异步只读视图（透明跨越热树与自动冷归档段；底层可按需异步读盘或向 Blind Hub 拉取冷段）
pub trait ReadView {
    fn cursor(&self) -> &Cursor;
    fn get(&self, key: &[u8]) -> LocalFuture<'_, Result<Option<Bytes>, StoreError>>;
    fn scan_prefix(
        &self,
        prefix: &[u8],
        order: ScanOrder,
        cursor: Option<&[u8]>,
        limit: usize,
    ) -> LocalFuture<'_, Result<ScanPage, StoreError>>;
    fn scan_range(
        &self,
        start: &[u8],
        end: &[u8],
        order: ScanOrder,
        cursor: Option<&[u8]>,
        limit: usize,
    ) -> LocalFuture<'_, Result<ScanPage, StoreError>>;
    fn get_blob(&self, blob: &BlobRef) -> LocalFuture<'_, Result<Bytes, StoreError>>;
    /// 无需写 Lease：供离线 iOS 等只读端合并展示已授权卷的待处理 Inbox 提案
    fn read_inbox_pending(&self, limit: usize)
        -> LocalFuture<'_, Result<Vec<InboxHeadBatch>, StoreError>>;
}

/// ② 租约围栏原子写入（含新/既有 BlobRef 完整边集合登记与 Inbox 整头原子确认）
pub enum WriteOp {
    /// 覆盖行时声明该行的完整 Blob 边集合（支持新转正 StagedBlob 与从已验证 ReadView 续链的既有 BlobRef）
    Put { key: Bytes, value: Bytes, blobs: Vec<BlobAttach> },
    /// 删除行时同步解除该行登记的 BlobRef 边（由后续 GC 回收不可达块）
    Delete { key: Bytes },
    /// 键必须不存在（如审批唯一决议键 `approvals/dec/<id>` 与幂等回执键）
    ExpectAbsent { key: Bytes },
    /// 乐观并发状态转移（如 Pending → Decided，或 memory/scratch 编辑）
    ExpectHash { key: Bytes, blake3: [u8; 32] },
    /// 绑定写入者、分支头与整批校验摘要：原子确认该分支头并同步转移所需 detached BlobRef 边
    AckInboxHead { writer: HostId, head_hash: [u8; 32], batch_digest: [u8; 32] },
}

pub trait VolumeWriter {
    fn acquire_lease(&self, volume: VolumeId, ttl_ms: u64)
        -> LocalFuture<'_, Result<LeaseGuard, StoreError>>;
    fn renew_lease(&self, lease: &LeaseGuard, ttl_ms: u64)
        -> LocalFuture<'_, Result<LeaseGuard, StoreError>>;
    fn commit(
        &self,
        lease: &LeaseGuard,
        expected: Option<&Cursor>,
        ops: Vec<WriteOp>,
    ) -> LocalFuture<'_, Result<Cursor, StoreError>>;
}

/// ③ 脱机跨端入站提案箱（无 Lease 设备安全投递；读侧可无锁合并；主控按整头校验后经 AckInboxHead 原子收敛）
pub struct InboxEntry {
    pub id: [u8; 16],          // 业务幂等键
    pub sender: HostId,
    pub hlc_ms: u64,
    pub base_cursor: Option<Cursor>,
    pub expires_ms: Option<u64>,
    pub payload: Bytes,        // 含原始业务签名（如 SignedApproval / ProcSend / RemoteEvent）
    pub blobs: Vec<BlobRef>,   // 声明引用的 Blob，纳入 detached 分支 GC 根集合
}

pub struct InboxHeadBatch {
    pub writer: HostId,
    pub head_hash: [u8; 32],
    pub batch_digest: [u8; 32],
    /// 对齐 Siphon inbox.rs 有界整头模型：单分支头条目数有界，主控端一次读齐整头，绝不半批确认
    pub entries: Vec<InboxEntry>,
}

pub trait InboxStore {
    /// 无需持 Lease；撞上 Hub GC 时仅重签存储提案（保留原始业务签名与有效期），且校验可信时钟 now > cutoff_ms
    fn enqueue(&self, volume: VolumeId, entry: InboxEntry, blobs: Vec<BlobAttach>)
        -> LocalFuture<'_, Result<(), StoreError>>;
    /// 主控按 writer 分支头读取完整有界批次，校验后在同一笔 CAS 中写入各条目结果与 AckInboxHead
    fn peek_heads(&self, lease: &LeaseGuard, max_heads: usize)
        -> LocalFuture<'_, Result<Vec<InboxHeadBatch>, StoreError>>;
}

/// ④ 两阶段大对象暂存（pin 活到 commit 移交或 Drop 释放，彻底杜绝上传与提交之间的 GC 漏 pin）
pub trait BlobStaging {
    fn stage_blob(&self, volume: VolumeId, data: Bytes)
        -> LocalFuture<'_, Result<StagedBlob, StoreError>>;
}

/// ⑤ 引擎控制面（卷生命周期、同步、在线 GC、跨卷全密文 Backup 唯一入口）
pub trait VolumeAdmin {
    fn open_volume(&self, spec: VolumeSpec)
        -> LocalFuture<'_, Result<(), StoreError>>;
    /// 前台原子提交卷墓碑、撤销新访问并阻止旧端复活；底层共享 Pack 段的物理空间由后续 GC 回收
    fn tombstone_volume(&self, volume: VolumeId)
        -> LocalFuture<'_, Result<(), StoreError>>;
    fn configure_sync(&self, config: SyncConfig)
        -> LocalFuture<'_, Result<(), StoreError>>;
    fn sync_status(&self) -> LocalFuture<'_, Result<SyncStatus, StoreError>>;
    fn run_gc(&self, volume: Option<VolumeId>)
        -> LocalFuture<'_, Result<GcReport, StoreError>>;
    /// 跨卷全密文离线灾备：固定跨卷 manifest 与 GC 根；恢复先到隔离目录校验完整性、撤权与防回滚水位再切换
    fn export_backup(&self, dest_path: PathBuf, opts: BackupOptions)
        -> LocalFuture<'_, Result<BackupManifest, StoreError>>;
    fn restore_backup(&self, src_path: PathBuf, opts: RestoreOptions)
        -> LocalFuture<'_, Result<BackupManifest, StoreError>>;
    fn metrics_snapshot(&self) -> LocalFuture<'_, Result<StorageMetrics, StoreError>>;
}
```

> **结构化恢复错误全链路透传**：`StoreError` 必须把以下字段完整序列化穿透 `siphon-sdk` → `octoii-storage` → Daemon IPC → `octoii-client`，严禁压平为裸 `Rejected(String)`：
> - `HeadConflict { current_hash: Option<[u8; 32]>, current_epoch: Option<u64>, current_seq: Option<u64> }`（头版本竞争，可刷新后重评估）；
> - `PreconditionFailed { key: Bytes, kind: PreconditionKind }`（独立业务前置条件失败，如审批已败选或哈希过期，绝不套用“刷新头盲目重试”）；
> - `EpochFenced(FenceState)`（完整保留底层三态与 wire 字段：`Unobserved` / `NoLease { observed_epoch: Option<u64> }` / `Held { holder, epoch, expires_hlc }`）；
> - `GcPublicationFenced { cutoff_ms: u64 }`（附带可信时钟检查结果与截断时间戳）；
> - `IntegrityViolation(IntegrityKind)`（`ForkDetected` / `KeyEpochRollback` / `SignatureInvalid` / `CursorVolumeMismatch`）；
> - `ColdSegmentUnavailable { blob: BlobRef }`、`ArchivedKeyImmutable`、`VolumeTombstoned`、`Unauthorized`。

---

## 4. Octoii ProcKernel 核心数据模型

### 4.1 三层正交组织：`Workspace → Session → Proc`

```text
Workspace (注册项目 / 仓库 + 本机 workspace_registration & generation + 项目级 Grants)
  └─ Session (一个工作现场 = 侧栏一行 = 1 个应用层映射的加密 Volume)
       ├─ Shared Context: Worktree / Host 绑定、Artifacts、Views、Scratchpad、布局记忆
       └─ Procs (0..N 个平级进程，硬上限最多 1 层派生：depth 0 → depth 1，无嵌套树)
            ├─ p1 [Direct Codex · depth 0]
            ├─ p2 [Acp Reviewer · depth 1 · ← p1]
            ├─ p3 [Pty cargo test · depth 1 · ← p1]
            ├─ p4 [Direct Claude · depth 0]
            └─ p5 [Pty zsh / bun dev · depth 0]
```

- **保留 `Session` 作为轻量容器**：允许在同一 worktree 下自由切换或并存多个 Agent 与普通命令，**Artifacts、Diff、Browser、Scratchpad 纹丝不动**；单 `Proc` 时 UI 自动折叠为干净单行。
- **扁平进程表 + 硬上限最多 1 层派生 + 统一 `CallerPrincipal` 准入**：
  - `Session` 内所有 `Proc` 均为平级实体，仅保留只读来源字段 **`spawned_by: Option<ProcId>`**（由宿主认证的人类根凭据或宿主显式授权的独立计划启动为 `None` 即 **`depth = 0`**；由 `depth = 0` 的 `Proc` 经授权创建为 `Some(caller)` 即 **`depth = 1`**）；
  - **单一准入与 Fail-Closed 身份校验**：所有可能创建执行者的入口（`proc.spawn`、`session.create` / `fork` / `handoff`、新建独立 `schedule`）共用同一道 `Kernel` / `Gate` 准入校验；`spawned_by` 永远由 `Kernel` 按已认证的 `CallerPrincipal` 写入，外部请求无权指定；**缺失有效令牌的同 UID UDS 连接一律拒绝（绝不将无令牌视为人类根身份）**，人类 CLI 使用独立宿主根凭据且经 `EnvSanitizer` + `CLOEXEC` 不透传给任何子进程；
  - **常规 `schedule` 与 `resume` / `fork` / `handoff` 精确语义**：常规 `schedule.create` 沿用「唤醒原 `Proc`」语义（保留原 `spawned_by`、预算与权限，不新建 `depth = 0` 根）；`resume` 延续原 `Proc` 实例（保持 `spawned_by` 与深度）；`fork` / `handoff` 创建新 `Proc` 时受发起者 `CallerPrincipal` 能力边界约束（`depth == 1` 的 `ProcToken` 不具备任何新建执行者的能力，无法经 `proc.spawn`、`schedule`、`fork` 或 `session.create` 绕过 1 层上限），同时配合 §5.6 诚实约束外部驱动原生子代理；
  - **生命周期归属 `Session` + 串行 `--cascade` 止损**：派生 `Proc` 独立归属所属 `Session`（主 Agent 正常 `Exited` 后，其启动的 `bun dev` 等后台服务照常存活）；权限在 `spawn` 瞬间一次性衰减（`child.access_mode <= caller.access_mode`）且永不回升；主动强杀 `depth = 0` 进程时提供 `proc.kill --cascade`（UI 默认勾选连带停止其派生活跃 `Agent`，`Command` 类服务可选保留），并在单 writer 下串行执行「封锁新 `spawn` → 锁定已接受的 `(proc_id, instance_gen)` 派生集合 → 按实例停止」，未确认停止的远端派生项保留待停止状态直至对账收敛。
- **本机 `workspace_registration + generation` 为执行唯一权威**：同步的 `SessionMeta`（LWW）和 `cwd` 仅用于展示与定位；所有执行与审批均以宿主机本地注册表及 `generation` 为准。
  - **Workspace 迁移（`relocate`）**：严格遵循 **Prepare → Fence → Commit → Recover** 四步状态机；迁移期间暂停新执行，旧审批因 `checkout_generation` 不匹配自动失效；
  - **Workspace 注销（`unregister`）**：立即拒绝新执行，并要求显式处置活跃 `Proc`（`Drain` / `Stop` / `RetainReadOnly`）；因注册状态翻转无法撤销存活进程已打开的可写 FD，**`RetainReadOnly` 仅保留只读历史投影**，无法证明隔离的存活进程必须完成 `Drain`、`Stop` 或显式标为未解决；
  - **外部 Provider 路径失效**：当运行中 `Direct`/`Acp` 进程因 cwd 失效无法原地继续时，显式转入 **`ProcState::NeedsHandoff`**，引导在同 `Session` 内带 `Handoff` 续跑。
- **同 Worktree 轻量并发约定（无内核硬写锁）**：不强加内核文件锁，靠 `--skill` 分工约定、`proc.ls` 暴露同 Worktree 活跃进程清单，以及异步隐藏 Git Checkpoint 兜底回滚。

### 4.2 核心概念类型草案

```rust
pub struct WorkspaceId(pub [u8; 16]);
pub struct SessionId(pub [u8; 16]);

/// 不可变二进制存储主键（ULID / UUIDv7，定长 16 字节），专供存储键、归档定长流前缀与防复用
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ProcId(pub [u8; 16]);

/// 人类与 CLI 寻址短柄（如本机 "p7"、别名 "review"、跨机 "vps/p7"），仅用于展示与解析，绝不作存储主键
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ProcRef {
    pub host: Option<HostId>,
    pub handle: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DriverKind {
    /// 通用原始终端：任意 CLI / TUI Agent / Shell / Server
    Pty { agent: Option<String> },
    /// 开放协议驱动：默认优先协商 ACP v2（`protocolVersion = 2`），向下兼容稳定 ACP v1（`protocolVersion = 1`）（含 agy acp / opencode / gemini / goose / kimi / kiro 及社区扩展）
    Acp { extension_id: String },
    /// 官方专有协议深度集成（Codex / Claude）
    Direct { provider: DirectProvider },
    /// 内置循环驱动（支持确定性 Checkpoint/Rewind 与 octoii-script 耐久工作流）
    Builtin,
}

pub enum AccessMode {
    ReadOnly, // 只读探索，禁止任何写入与副作用
    Ask,      // 遇受保护副作用询问审批
    Auto,     // 授权边界内自动执行
    Full,     // 宿主机显式授权的完全访问（跨机仍受 origin_fence 与目标端 grant 约束）
}

pub enum WorkMode {
    Execute,  // 执行模式
    Plan,     // 规划模式
}

pub enum AccountSource {
    /// 复用宿主机默认 CLI / 环境变量 / 登录配置（经宿主显式一次授权后生效）
    Default,
    /// 独立隔离的配置与凭证目录（工作/个人多账号双开、高敏任务或无人值守自动化）
    Isolated(String),
}

pub enum ProcState {
    Starting,
    Running,
    /// 统一汇入侧栏 Blocked 分组、Action Dock 与 iOS 推送
    Blocked { reason: BlockReason, summary: String },
    /// Workspace 迁移或 cwd 失效导致原外部进程无法原地继续，需交接
    NeedsHandoff { reason: String },
    Idle,
    Exited { code: Option<i32> },
    Failed { reason: String },
    Lost,
    Unknown,
}

pub enum BlockReason {
    Approval { approval_id: String },
    Question { request_id: String },
    Secret { request_id: String },
    Terminal,
    Quota { window: String, resets_at_ms: Option<u64> },
    Budget { rule: String },
}

pub enum ProcKind {
    /// 智能体进程：自动装配 OS 共享工具注入包（MCP/Token + --skill + 已授权扩展）
    Agent,
    /// 普通命令/终端/服务（zsh、nvim、cargo watch、bun dev 等）：仅注入轻量环境身份，不注入 Agent 工具
    Command,
}

pub struct ProcRecord {
    pub id: ProcId,
    pub instance_gen: u64,           // 防重放与远端事件去重代次
    pub display_ref: String,         // 如 "p7"
    pub alias: Option<String>,
    pub session_id: SessionId,
    pub kind: ProcKind,
    /// 扁平派生来源：None 表示 depth 0（人类/定时启动），Some(caller) 表示 depth 1（硬禁止再 proc.spawn）
    pub spawned_by: Option<ProcId>,
    pub host: HostId,
    pub driver: DriverKind,
    pub account_source: AccountSource,
    pub access_mode: AccessMode,
    pub work_mode: WorkMode,
    pub state: ProcState,
    pub cwd_hint: String,            // 仅展示提示；执行以本机 workspace_registration + generation 为准
    pub created_ms: u64,
    pub exited_ms: Option<u64>,
}
```

### 4.3 热层 vs 冷层分离（`Pty` 与 Siphon / iOS 边界）

为避免终端高频刷新污染加密同步，同时保证 iOS 与离线可回溯，对所有 `Proc` 统一实施热/冷分层，并延续 v4 的 **live → durable 收敛语义**（持久记录 `run_id` / `entry_id` / `dispatch_id`，使热流条目被权威冷事件确定性替换而不重复）：

执行引用属于 `Proc`，展示引用属于 Session 内的 `Block`。Direct、Acp v2/v1 与 Builtin 在驱动边界统一产出 [RFC-0004 的七类 `ProcEntry`](0004-octara-display-server.md#结构化-proc-条目)。以 `(proc_id, instance_gen, run_id, entry_id)` 确认条目身份，冷事件提交整项后替换同身份的 `EntryDelta` 投影，晚到热流不能覆盖已提交项。桌面及 iOS 在 Agent Block 中渲染这套语义，终端使用流式 `octoii proc watch [--json]`。原生 TUI 继续使用 Pty 和 `proc attach`。

| 层次 | 承载路径 | 适用对象与内容 |
| --- | --- | --- |
| **热层（Live / Ephemeral）** | `octoii-term` 引擎（daemon 内权威 VT 与 checkpoint）+ `octoii-term-holder`（PTY FD 与 1 MiB 字节尾环）+ 授权本地 UDS / 远程 `octoii/exec/v1` | **不写入 Siphon**。持有权威 VT 状态、有界 scrollback ring，以及 `Acp`/`Direct`/`Builtin` 的流式 token delta。桌面、外部 `attach`、在线时的 iOS 均直接消费热层。 |
| **冷层（Durable / Synced）** | `OctoiiStore` → Siphon 加密 `Volume` | **加密持久化并多端同步**：<br>- `authority`（Fenced CAS）：指定 writer 与单调 `writer_generation`（与 `LeaseGuard.epoch` 绑定，绝不放进 LWW）<br>- `meta`（LWW）：`SessionMeta` 展示元数据（标题、Workspace/Worktree/Host 提示、布局记忆）<br>- `procs/<proc_id_16B>`：`ProcRecord` 元信息与状态<br>- `log/<proc_id_16B>/<seq_be64>`（按定长 16B `ProcId` 分流严格连续自动冷归档；跨 `Proc` 聚合时间线在读侧做轻量 k-way 归并或写入本机派生只读索引，**不在同步卷中冗余双写 `timeline/`**）：<br>  • **`Acp`/`Direct`/`Builtin`**：结构化事件（带 `run_id`/`entry_id`/`dispatch_id`）<br>  • **`Pty`**：稀疏语义边界（`Spawned`、非敏感 `proc.send` 指令、`Exited`，以及经显式开启 `sync_snapshot` 后在停稳节点截取的去重纯文本可见屏快照 ≤16 KiB）<br>- `approvals/req/<id>` 与 `approvals/dec/<id>`、`dispatches/<dispatch_id>`（执行宿主日志的投影与对账视图）、`artifacts/...`、`views/...`、`scratch/...`、`outbox/...`、`alarms/...`、`driver/<proc_id_16B>/...` |

### 4.4 `AgentMachine` 的拆解与收束：4 个直白核心模块

彻底废弃臃肿的 `AgentMachine` 命名，干净收束为 **4 个核心模块**（完整承接原 `siphon-durable` 的持久 `Outbox`、定时器 `Alarm`、失租取消与单 `Proc` Rewind 隔离不变量）：

| 原模块 | 新归属（4 核心模块） | 职责与承接的不变量 |
| --- | --- | --- |
| `agent/{state,transition,io,watch,harness}.rs` + `siphon-durable` 调度部分 | **`Kernel`** | 管理 `Session`、扁平 `ProcTable`（硬上限 1 层派生与 `--cascade` 止损）、`send/wait`、跨 `Session` 持久 **`Outbox`**（源端持久写 + 目标端去重收敛）、持久 **`Alarm`**（定时唤醒/失租即取消）、`OctoiiStore` 落盘与 `Inbox` 整头消费；**不认识 `llm.turn`、ReAct 或 `Compaction`** |
| `agent/{approval,interceptor}.rs` + `remote/managed.rs` 效应预留 | **`Gate`** | 守在所有 Syscall / Effect / PTY 跨权输入入口的统一安全与硬预算闸门：`AccessMode` 权限交集、`SignedApproval` 唯一状态转移、**效应预留日志（DispatchLog：先持久预留 `dispatch_id` 再派发，崩溃后按原 ID 对账，证不明则标 `Unknown`）**、用户硬预算持久账本与非热路径 `QuotaTracker` 消费 |
| `agent/{codemode,script,tool_receipt}.rs` | **`Syscall`** | `Registrar` 工具注册表 + 统一调用网关 + 幂等回执 + **全 OS 唯一嵌入式脚本引擎 `octoii-script`**（每次运行绑定独立 `principal`、能力白名单、资源预算与持久化范围，每次 host call 重新过 `Gate`） |
| `agent/{transition,tools,checkpoint,compaction}.rs`（纯 ReAct 部分） | **`Drivers`** | 承载 `Pty` / `Acp` / `Direct`（`Codex`/`Claude`）/ `Builtin` 与四层 `ContextBuilder`。`Builtin` 的 `Rewind` 在新 Fenced Commit 中仅回滚该 `Proc` 私有状态（`driver/<proc_id>/...`），**绝不回滚同 `Session` 兄弟 `Proc` 的 `Artifact`、审批或执行回执** |

---

## 5. 渐进式四类 Driver 契约与账号策略

### 5.1 账号策略（默认开箱即用 + 可选隔离）

- **`AccountSource::Default`**（需宿主机显式一次授权）：直接复用宿主机默认 CLI 配置、本地登录或环境变量（如 `~/.claude`、`~/.codex`、`~/.config/opencode`、API Key 或本地模型端点），零额外搬迁成本。
- **`AccountSource::Isolated(profile_id)`**：为工作/个人多账号双开、高敏任务或无人值守自动化创建独立隔离的 `profile_dir`。
- 两种模式均**保留 `EnvSanitizer`**（清理嵌套会话干扰变量）与 `Gate` 安全边界；个人 OAuth 订阅遵循原契约（不提取/伪造 OAuth token，不篡改官方协议；无人值守长期循环要求显式 API Key 或 `Builtin`）。

### 5.2 四类驱动职责划分

| 驱动类别 | 定位与代表 | 维护主体 | 接入形态 |
| --- | --- | --- | --- |
| **`Pty`** | 任意 CLI/TUI Agent（`pi`、`aider`、新出的任意 CLI）、`zsh`、`nvim`、dev server、调试器 | **零代码，开箱即用** | 直接命令，或 `~/.config/octoii/agents/<name>.md`（frontmatter 声明 `command`、`description`、`submit`、`stop`、`requested_caps`；正文为开场指令） |
| **`Acp`** | `agy acp`、`opencode`、`gemini`、`goose`、`kimi`、`kiro` 及社区自研 Agent | **官方内置方言 + 开源社区共建**（`octoii-harness-acp` / `octoii-extensions`） | `AcpDialect` / `driver.toml` 清单 + **ACP v2 优先协商，兼容稳定 ACP v1**（stdio；首个 `initialize` 请求发送 `protocolVersion = 2`，按对端确认版本选用类型化会话。仅在明确返回 v1 时降级，拒绝未知版本） |
| **`Direct`** | **Codex (`app-server`)**、**Claude Code (`stream-json`)** | **官方深度定制（严格控制在 2 个专有协议）** | 专有协议深度集成：多路复用、原生 `steer`/队列、精确步骤 Diff、跨 Host `Handoff` |
| **`Builtin`** | **`BuiltinAgentDriver`**（内置 ReAct 驱动） | **官方内置核心** | 进程内直连 `Syscall`，提供确定性 `Checkpoint`/`Rewind` 与 `octoii-script` 多天耐久工作流 |

### 5.3 `ProcDriver` Trait 族精确 Rust 契约

ACP v2 目前通过 SDK 的 `unstable_protocol_v2` feature 启用。v2 的 `session/prompt` 响应仅确认接收输入，轮次完成由该会话的状态更新确认。v1 使用 v1 的 prompt 完成语义。如果 v1 实现需要的初始化参数与首个请求不一致，关闭探测连接并在新连接上以 v1 初始化，再开始会话。两个版本均以各自的协商结果和驱动实现求交集来生成 `DriverCaps`。

内核编译期注册 **5 个实现**：`PtyDriver`、`AcpDriver`（含 `agy` 等内置 `AcpDialect`）、`CodexDriver`、`ClaudeDriver`、`BuiltinDriver`。

**跨端同步数据 vs 本机私有运行态严格分离**：
- **`ProcRecord`（进 Siphon `Volume`）**：仅保存逻辑身份、派生来源（`spawned_by`）、驱动类别、状态与摘要。
- **`LocalProcState`（仅存本机私有索引，绝不进 Siphon 同步流）**：保存宿主机私有的 `pid`、`holder_socket_path`、`holder_gen`、`start_time` 与原生 `provider_session_id`，专供 `octoii-daemon` 重启后的 `reclaim` 使用。

```rust
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DriverCaps {
    pub terminal_io: bool,             // 支持真 VT attach / detach / keys / resize（Pty = true）
    pub structured_events: bool,       // 产出结构化消息/工具/Diff（Acp/Direct/Builtin = true）
    pub structured_approvals: bool,    // 支持 Action Dock / SecuritySurface 审批
    pub steer_in_flight: bool,         // 运行中直接 steer
    pub native_resume: bool,           // 重启后可按 provider_session_id 续接
    pub native_rewind: bool,           // 支持按轮回滚（Builtin）
    pub survives_daemon_restart: bool, // 由单控源授权 holder 托管跨 daemon 重启存活（仅 Pty）
    pub blocks_native_subagents: bool, // 对本次启动版本、配置与模式已验证硬禁用内部子 Agent（通用 Pty 默认 false）
}

pub enum DeliveryMode {
    Queue,      // 等待当前轮次/人类输入结束后投递（Pty 触发 draft_wait）
    Steer,      // 仅当 caps.steer_in_flight == true 时运行中转向
    Immediate,  // 立即投递（人工直接敲入或紧急信号）
}

pub enum KillReason {
    UserRequested,
    CascadeFromSpawner,
    Timeout,
    HostShutdown,
}

pub struct ProcSpawnSpec {
    pub proc_id: ProcId,
    pub instance_gen: u64,
    pub session_id: SessionId,
    pub kind: ProcKind,                          // Agent vs Command
    pub spawned_by: Option<ProcId>,              // None => depth 0；Some(_) => depth 1（硬禁再派生）
    pub workspace_id: WorkspaceId,
    pub checkout_generation: u64,                // 本机 workspace_registration 代次
    pub account_source: AccountSource,           // Default vs Isolated(String)
    pub access_mode: AccessMode,
    pub work_mode: WorkMode,
    pub injection: Option<AgentInjection>,       // 仅 kind == ProcKind::Agent 时装配
    pub initial_input: Option<ProcInput>,
    pub initial_pty_size: Option<PtySize>,
    pub env_overrides: BTreeMap<String, String>,
}

pub struct AgentInjection {
    pub token: ProcToken,                        // 绑定 proc_id、instance_gen、session_id、衰减能力集与有效期
    pub uds_path: PathBuf,                       // Pty CLI & `octoii exec` 入口
    pub mcp_endpoint: Option<LocalMcpBinding>,   // Acp/Direct 自动挂载的 2 入口本地 MCP
    pub skill_prompt: Option<String>,            // 可选 OS 底座引导（--skill 与委派口径，默认开启、可关闭）
    pub direct_syscall: Option<Rc<dyn Syscall>>, // Builtin 进程内直调快路径
}

pub trait ProcDriver {
    fn id(&self) -> &str; // "pty" | "acp" | "codex" | "claude" | "builtin"
    fn kind(&self) -> DriverKind;
    fn declared_caps(&self) -> DriverCaps;

    fn spawn(&self, spec: ProcSpawnSpec)
        -> LocalFuture<'_, Result<Box<dyn ProcHandle>, DriverError>>;

    /// daemon 重启后认领活着的 holder 或按原生句柄恢复；绝不静默重发未确认的外部副作用
    fn reclaim(&self, record: &ProcRecord, local: Option<&LocalProcState>)
        -> LocalFuture<'_, Result<ReclaimOutcome, DriverError>>;
}

pub enum ReclaimOutcome {
    Reattached(Box<dyn ProcHandle>),
    AlreadyExited { code: Option<i32>, final_snapshot: Option<String> },
    /// 无法证明崩溃瞬间外部副作用是否已发生时诚实标 Unknown，进入对账而非盲重发
    Unknown { reason: String },
    Lost { reason: String },
}

pub trait ProcHandle {
    fn caps(&self) -> &DriverCaps;
    /// 所有程序化投递均携带调用主体（principal）与目标代次，在效果边界过 Gate
    fn send(&self, caller: CallerPrincipal, input: ProcInput, mode: DeliveryMode)
        -> LocalFuture<'_, Result<SendReceipt, DriverError>>;
    fn interrupt(&self, caller: CallerPrincipal) -> LocalFuture<'_, Result<(), DriverError>>;
    fn kill(&self, caller: CallerPrincipal, reason: KillReason)
        -> LocalFuture<'_, Result<(), DriverError>>;
    fn events(&self) -> ProcEventStream;

    fn as_terminal(&self) -> Option<&dyn TerminalSurface> { None }
    fn as_structured(&self) -> Option<&dyn StructuredSurface> { None }
}

/// Pty（octoii-term 引擎 + 单控源 holder）及交互式终端驱动实现；
/// 四项能力分离：Observer（授权） / Controller（独占输入与尺寸，按 owner_epoch 排序） / Injector（程序化投递） / Kill（独立终止权）
pub trait TerminalSurface {
    fn attach(&self, viewer: ViewerId, role: ViewerRole)
        -> LocalFuture<'_, Result<TerminalAttachment, DriverError>>;
    /// 按连接代次（attachment_gen）脱离：防止同一 ViewerId 重连后旧连接迟到 detach 误踢新连接
    fn detach(&self, viewer: ViewerId, attachment_gen: u64)
        -> LocalFuture<'_, Result<(), DriverError>>;
    /// 须经 Gate 鉴权（向更高权限 Proc 接管 PTY 须重新裁决）；返回新 owner_epoch
    fn set_owner(&self, viewer: ViewerId, attachment_gen: u64)
        -> LocalFuture<'_, Result<u64, DriverError>>;
    fn resize(&self, viewer: ViewerId, attachment_gen: u64, owner_epoch: u64, size: PtySize)
        -> LocalFuture<'_, Result<(), DriverError>>;
    /// 写入 PTY 瞬间原子校验 (attachment_gen, owner_epoch)；切换 Owner 时立即取消滞留按键
    fn send_keys(
        &self,
        viewer: ViewerId,
        attachment_gen: u64,
        owner_epoch: u64,
        keys: &[KeyInput],
    ) -> LocalFuture<'_, Result<(), DriverError>>;
    fn read_screen(&self, tail_lines: usize)
        -> LocalFuture<'_, Result<ScreenSnapshot, DriverError>>;
}

/// Acp / Direct / Builtin 实现
pub trait StructuredSurface {
    fn resolve_interaction(&self, resolution: InteractionResolution)
        -> LocalFuture<'_, Result<(), DriverError>>;
    /// 驱动私有配置变更仍须过 Gate，严禁借 extra 参数暗度陈仓扩权
    fn configure(&self, patch: DriverConfigPatch) -> LocalFuture<'_, Result<(), DriverError>>;
    fn rewind(&self, target_seq: u64) -> LocalFuture<'_, Result<(), DriverError>> {
        Err(DriverError::Unsupported("rewind"))
    }
}

pub enum ProcEvent {
    StateChanged(ProcState),
    EntryDelta(EntryDelta),            // ProcEntry 的热增量，仅走 Live Bus
    EntryCommitted { position: EntryPosition, entry: ProcEntry },
    DurableEvent(ProcLogEntry),         // 写 Session Volume log/<proc_id_16B>/<seq_be64>
    InteractionRequested(PendingInteraction),
    /// 纯观测配额上报（协议事件 / 响应头 / 429 错误），由非热路径 QuotaTracker 消费
    QuotaObserved(QuotaObservation),
    Exited { code: Option<i32>, final_snapshot: Option<String> },
}
```

### 5.4 统一角色文件（`agents/*.md`）、精简配置轴、引导词装配与双层权限交集

1. **全 OS 唯一角色文件（`~/.config/octoii/agents/<name>.md`）**：
   - frontmatter 写 `command:` 即为 `Pty` 角色（可附 `submit` / `stop` / `sync_snapshot`），写 `driver: codex | claude | builtin | acp:<id>`（如 `acp:agy`、`acp:opencode`）即为结构化角色；正文即角色开场/追加指令。
   - **声明与授权分离**：角色文件里的 `requested_caps` / `sync_snapshot` **仅为能力请求声明**，实际生效的能力边界必须来自**宿主机显式授权与当前 `AccessMode` 交集**（防止仓库/第三方角色文件自授高权）。
2. **4 个核心旋钮 + 极简 `extra` 透传**：
   - 日常 99% 只调 4 个 OS 通用旋钮：`model`、`effort: ReasoningEffort::{Minimal, Low, Medium, High, Max}`、`work_mode: WorkMode::{Execute, Plan}`、`access_mode: AccessMode::{ReadOnly, Ask, Auto, Full}`（外加 `account_source`）。
   - 每个 `ProcDriver` 通过 `DriverDescriptor { models, effort_levels, supported_modes }` 与 `DriverCaps` 上报可用集合及能力位（含 `blocks_native_subagents`），不支持即 `Reject`，绝不静默假装生效；驱动私有透传 `extra: BTreeMap<String, Value>` 经 `Gate` 校验，禁止绕过权限边界。
3. **四层引导词装配（`ContextBuilder`）**：
   - **① OS 底座引导**（仅 `ProcKind::Agent`）→ **② 项目与记忆规则**（`AGENTS.md` / `Memory` / `SKILL.md`）→ **③ 角色正文** → **④ 交接上下文**（`Handoff`）。
   - **硬约束**：严禁覆写外部 Agent 官方系统提示词，严禁修改 `~/.claude` / `~/.gemini`；按驱动声明的 `native_context_files` 去重，避免重复注入。
4. **双层权限交集（`OS Ceiling ∩ Driver Native Mode`）**：
   - **OS 侧（硬强制）**：所有 `Syscall` 入口严格受 `Gate`（`AccessMode ∩ Workspace Grants ∩ Spawner Fence`）约束；`depth = 0 → 1` 派生强制 `child.access_mode <= caller.access_mode`，`depth = 1` 硬禁 `proc.spawn`。
   - **驱动原生侧（诚实边界 + 拒绝降级启动）**：`Direct`/`Acp` 将 `(AccessMode, WorkMode)` 精确映射为原生模式，不支持即 `Reject`；`Pty` 的文件/网络隔离由宿主 `octoii-sandbox`（Seatbelt / Landlock / Seccomp）兜底——**当某委派任务显式要求文件或网络隔离而宿主无法落实该隔离时，必须拒绝启动该任务**；人类主动启动未沙盒化本地 `Pty` 时在 UI 诚实标注 `Host-Native (Unsandboxed)`。
   - **跨 `Proc` 输入与接管重裁决**：向更高权限 `Proc` 发送 `proc.send` / `send_keys` 或接管其 PTY `Controller` 时，必须在效果边界重新经过 `Gate` 裁决，防止低权 Agent 通过向高权终端敲命令完成提权。

### 5.5 `QuotaTracker`（纯观测订阅配额追踪器）与持久硬预算账本分工

严格区分**「纯观测订阅配额（`QuotaTracker`）」**与**「强制用户硬预算（`BudgetLedger`）」**（遵守 v4 Observer 离热路径原则）：

1. **`QuotaTracker`（非热路径纯观测，不作为强一致分布式账本）**：
   - 仅从被动通道采集：`ProcEvent::QuotaObserved`（协议事件/响应头）、被动 `429` 撞墙、以及用户显式手动刷新（带冷却）；**严禁后台静默轮询 OAuth 接口**。
   - 观测键区分跨主机共享账号维度（如 `AccountSource::Isolated(id)` 或带账号指纹的观测桶；`AccountSource::Default` 无法识别本机静默切号时诚实标 `Unattributed` 并在新观测到来时覆盖）；**Slice 1 不引入跨设备配额强一致协议**。
   - **诚实的恢复语义**：`resets_at_ms` 到点仅由 `Kernel` 定时唤醒调度器并将窗口标为 **`Retryable`（可重新尝试）**；**只有真正收到新一次成功观测后，才解除 `Exhausted` 状态**。
2. **`BudgetPolicy` + 持久 `BudgetLedger`（由 `Gate` 硬强制）**：
   - `max_turns`、`max_wall_time_secs`、`max_tokens_or_cost`、`max_spawned_procs`（单 `Proc` 最多派生的平级进程数）等用户硬预算由 `Session` 内的持久账本精确记账并由 `Gate` 硬拦阻；
   - 针对订阅制窗口的 `QuotaBudgetGuard { window_label, max_window_pct }`（仅绝对水位，如 `85%`），在已有有效百分比观测时作为软/硬护栏生效，观测为 `Unknown` 时诚实退回 `max_turns` / `max_wall_time_secs`。
   - 撞墙或触碰预算后立即进入 `ProcState::Blocked { reason: Quota | Budget }`，严禁死循环重试，支持定时到点唤醒重试、同 `Session` 换驱动/换账号带 `Handoff` 接力或结束。

### 5.6 驱动原生子 Agent 禁用机制（诚实能力位 + 可选提示词引导）

为了守住 **「Octoii 内最多 1 层派生（`depth <= 1`），并尽可能将受管驱动的内部子代理收口到 `octoii proc.spawn`」**，采用零新增类型的极简机制，并严格诚实界定边界：

1. **驱动层默认禁用（内核零厂商工具名硬编码）**：
   - 凡是 Octoii 托管的 `ProcKind::Agent`，各驱动默认禁用其内部子 Agent，具体实现完全收口在驱动/方言内部（优先启动屏蔽、兜底必经事前回调拒批）：
     - **`Builtin`**：`Registrar` 不注册独立内部子代理工具；`depth == 1` 不授予任何新建执行者能力；
     - **`Direct` · Claude Code**：启动 argv 注入 `--disallowedTools`（屏蔽 `Agent` / `Task` 等原生子代理）+ `stream-json` 权限回调兜底拒批；
     - **`Direct` · Codex**：按实测 CLI/app-server 版本关闭官方 `multi_agent` / 子代理配置开关，并在协议层拒批对应工具；
     - **`Acp`（含 `agy acp` / `opencode` 等）**：在 `AcpDialect` / `driver.toml` 中通过启动参数 / `configOptions` 屏蔽；若仅依赖协议权限回调，仅当该方言/版本经实测确认每次内部委派必经事前权限请求时才视为硬拦截；
     - **`Pty`**：不新增 frontmatter 字段；若用户希望某通用 CLI 关闭内部子代理，直接将该 CLI 的原生参数写在 `agents/<name>.md` 的 `command` 中即可。
2. **1 个诚实能力位（`DriverCaps.blocks_native_subagents: bool`）**：
   - **`true` 的精确含义**：仅表示针对本次启动的**驱动版本、有效配置与运行模式**，启动屏蔽或必经事前回调已得到验证；验证必须早于首条任务输入，并在 `resume` 与配置变更（`configure`）时重新执行；
   - **`false` 的精确边界**：通用 `Pty`（以及未通过上述验证的外部驱动）默认上报 `false`。此时 `Gate` 依然严格约束该主体创建**登记在 Octoii 的 `Proc`** 深度与 `ProcToken` 权限，但**不宣称能拦截外部 CLI 内部黑盒调用**；凡任务显式要求硬隔离原生委派或精确子任务预算时，直接拒绝准入（Fail-Closed）；人类显式启动的通用 `Pty` 则按已知边界的宿主本地程序运行。
3. **1 段可选引导词（复用 `AgentInjection.skill_prompt: Option<String>`）**：
   - 挂在 §5.4 Layer ① OS 底座引导中，**默认开启、允许关闭或自定义**（遵守严禁覆写外部 Agent 官方系统提示词约束）：
     - **`depth == 0`**：引导需要并行、分工或切换模型时统一调用 `octoii proc.spawn`，不要使用内置子代理；
     - **`depth == 1`**：告知作为派生执行者直接独立完成任务，不再委派子进程；
     - **`skill_prompt = None` 绝不改变任何安全准入结果**（提示词只做协作导流，不替代硬能力位校验）。

---

## 6. 共用工具分层、自动注入机制与自描述 OS

人类在外部终端中敲的命令、Agent 在进程内调用的 CLI、以及 `octoii_execute` 共享同一套 `Registrar` 与同一条安全调用网关（`Syscall` + `Gate`）。

### 6.1 工具边界划分（`ToolExposure`）

1. **`ToolExposure::BuiltinOnly`（不重复注入外部自治 Agent）**：
   - `fs.*`、`shell.*`、`web.*` 仅默认提供给 **`Builtin`** 驱动，避免污染 Claude / Codex / AGY / OpenCode / Pi 自身的本地工具集。
2. **`ToolExposure::Core`（OS 内核标配 7 家族 — 自动按权限对 `ProcKind::Agent` 开放）**：
   - **`proc`**：`spawn`（仅 `depth = 0`）、`ls`、`get`、`send`、`keys`、`interrupt`、`wait`、`read`、`attach`、`detach`、`peek`、`kill`（支持 `--cascade`）、`agents`
   - **`session`**：`list`、`read`、`search`、`create`、`fork`、`handoff`
   - **`workspace`**：`list`、`read`、`hosts`、`worktree`、`git` (`diff`/`checkpoint`)、`relocate`
   - **`artifact`**：`list`、`read`、`create`、`update`
   - **`memory`**：`list`、`read`、`search`、`write`、`edit`、`delete`
   - **`ui`**（合并原 `view`）：`ls`、`status`、`open`、`focus`、`do`、`send_to_user`、`shot`
   - **`secret` & `schedule`**：`secret.list` / `secret.request`（直连宿主 `SecuritySurface`）；`schedule.*`
3. **`ToolExposure::Extension`（一次配置，全 OS 所有 Agent 共用）**：
   - **Class A（宿主原生扩展）**：`preview`、`device`、`notify`、`ssh`；
   - **Class B（开源标准扩展与统一托管 MCP）**：`forge`、`issues`、`workflows` 及用户在 Octoii 中托管的外部 MCP Server（统一走 `Gate` + `SecretRef` 零明文代理）。

### 6.2 面向所有 `ProcKind::Agent` 的统一自动注入与 `Pty` 进程树安全边界

| 驱动类别 | 启动时自动注入方式 | Agent 侧调用形态 |
| --- | --- | --- |
| **`Builtin`** | 进程内直连 `Syscall` | 内建 QuickJS-NG `execute` + 直连 `secret.request` |
| **`Acp` / `Direct`** | Daemon 动态挂载每进程隔离的本地受控 MCP 端点（绑定短生命周期 `ProcToken`）+ 精简 `--skill` 提示 | 仅暴露 2 入口：`octoii_execute(code)` + `octoii_request_secret(...)` |
| **`Pty`** | 注入环境变量 `OCTOII_PROC_ID`、`OCTOII_SESSION_ID`、`OCTOII_SOCK`、`OCTOII_TOKEN` + 开场 `--skill` 引导 | 直接执行 `octoii proc/artifact/memory/ui ...` CLI 或 `octoii exec "<js/ts>"` |

> **安全边界硬规则**：
> 1. **`Pty` 的安全主体是能接触到 `OCTOII_TOKEN` 的整个进程树**（含其派生的 `npm install`、`build.rs`、`pytest` 等任意子进程），而非仅内核通过 `proc.spawn` 创建的逻辑子进程。
> 2. 因此 `Pty` 令牌必须按**目标资源、动作集合、期限与 `instance_gen` 严格衰减**：默认仅授予最小安全子集（自身 `Session` 的 `artifact`、`session(read_self)`、`ui(open)`、自身及自身派生 `proc` 的只读查询），**默认禁止全局 `memory:read`、`ui:shot`、修改配置与向其他高权 `Proc` 注入输入**；扩展能力须由宿主显式授予，角色文件无权自授。
> 3. **单控源 `octoii-term-holder` 鉴权**：holder **仅接受 `octoii-daemon` 的唯一受认证控制连接**（`HolderAuthToken` 托管于宿主安全存储用于重启认领），所有 Viewer / `Injector` 均经 daemon 接入并过 `Gate`，绝不开放多客户端直连 holder；强隔离场景叠加 `octoii-sandbox` 阻断子进程访问 holder 路径。
> 4. **跨机转发强制携带 `origin_fence`**：无论 `AccessMode` 为何（包括 `AccessMode::Full`），跨机接收方逐次校验原始调用者上限、`origin_fence`、目标端 grant、本机 `workspace_registration + generation`、会话 challenge 与精确 `action_digest`。

### 6.3 自描述 OS（`--skill`）

- `octoii --skill`（Kernel 与共享扩展手册）：始终与当前二进制版本一致，教任意 Agent 用 `proc` 编排后台任务与子进程、用 `octoii exec` 发现共享扩展，以及使用跨机寻址与 `Artifact`/`Memory`。
- `octoii ui --skill`（Display Server 手册）：教 Agent 在授权范围内调用 `octoii ui open / do / shot`。

---

## 7. 跨主机执行、`octoii-term` 统一底座与重启恢复语义

- **零损耗整合执行与沙盒底座**：原 `siphon-sandbox` 拆分归位——XNU `release_pty_exit` 与 `ProcessIdentity` → `octoii-term`；Seatbelt/Landlock/Seccomp 与 FD-Safe `PathPolicy` → `octoii-sandbox`；防调包签名远端执行与执行宿主持久化 `DispatchLog`（含同 ID 异摘要拒绝与跨 `fencing_epoch` 未决围栏）→ `octoii/exec/v1`。
  - **`pre_exec` 原子序列不变量**：只要需要 OS 隔离，必须在最终 `fork/exec` 的同一 `pre_exec` 原子序列内按顺序完成隔离，绝不可拆成跨进程两段执行——**PTY 分支**执行 **`verified cwd FD → setsid/ctty → isolation.apply()`**，**非 PTY 批命令分支**执行 **`verified cwd FD → setpgid → isolation.apply()`**。
  - **保留非 PTY 命令路径与失败清理**：批处理受保护命令继续支持无 PTY 的 stdout/stderr 精确捕获，以及 managed journal 持久化失败时的确定性清理。
- **审批唯一胜出、跨机授权与至多派发一次（三项独立保证）**：
  1. **审批唯一胜出**：待处理审批请求（`approvals/req/<id>`）与唯一裁决（`approvals/dec/<id>`）分键存储，在线持租宿主落盘裁决前复核请求仍待决、摘要一致且未过期，通过 `ExpectAbsent` 保证唯一胜出；
  2. **跨机执行授权与停派边界**：执行宿主以可验证的新鲜授权（含 `(session_id, proc_id, instance_gen, request_id, writer_generation, lease_epoch, checkout_generation, action_digest, expires_ms)`）或既有许可的有限期限裁决；无法联系权威且许可过期即停派；离线 Face ID 仅签发待审意图写入 `Inbox`，**绝不延长已过期的执行许可**；新增 Secret 须在 `Secrets` 卷提交使 `SecretRef` 可消费后，才向请求方回报成功；
  3. **同一 `dispatch_id` 至多派发一次**：受保护外部执行必须在**执行宿主**先持久化预留 `dispatch_id`（拒绝同 ID 异摘要，并在旧代次存在未决 `Running/Orphaned/Interrupted` 记录时围栏新代次）后才允许启动进程；`Session` 卷的 `dispatches/<dispatch_id>` 作为结果投影与对账视图。崩溃恢复按原 `dispatch_id` 对账，无法证明外部副作用是否已发生时诚实标为 **`Unknown`**，绝不盲目重发；**UI 仅在收到权威执行回执后才显示已执行**。
- **分级重启恢复语义**：
  - **`Pty`（`octoii-term-holder`）**：详见 [RFC-0003](0003-octoii-term-spec.md)，诚实区分**进程存活 / 字节连续 / 画面连续**三层承诺；若 holder 自身崩溃则标记 `Lost`/`Unknown`。
  - **`Acp` / `Direct`**：正常升级走带明确截止时间的 **`GracefulDrain`**（停止接新轮次、允许既有轮次完成所需回调后重启；截止时间到期时须为未决步骤留下确定结果 `Unknown`，再按 `LocalProcState.provider_session_id` 执行 `native_resume`——仅恢复 `provider_session_id` 不能判定上一次工具调用已成功）；不支持 `native_resume` 的驱动与硬崩溃时处于未确认副作用中的步骤，均产出独立确定的恢复状态（`Unknown` / `Lost`）。

---

## 8. Octara Display Server 化与终端互补联动

在 Agent-OS 视角下，**`ProcKernel` 永远无头常驻，Octara GUI 作为 OS 图形显示服务器（Display Server）专攻高带宽视觉与安全面**：

1. **职责互补**：终端/CLI/伴侣 TUI 负责高频键盘流与进程调度；Octara（macOS 120Hz Metal + iOS）负责 **Browser · Diff/Changes · Files · Artifacts/`ScenePacket` · 内置真 VT 终端 · 宿主独占 `SecuritySurface`**。
2. **双向联动**：
   - 正向：`octoii ui open / do / shot` + Stage 视觉伴随模式 + Follow 自动跟随；
   - 反向：Changes 行级评语、Artifact/Files 划词 `Cite`、Browser 截图均为 **`AnchoredDraft`**——在**创建时静态绑定 `(session_id, proc_id, instance_gen, source_cursor, range)`**，即便随后 Follow 切换了活跃工作现场也绝不投错目标。
3. **全 OS 唯一脚本引擎与权限隔离**：
   - 不引入 Lua，也不引入无沙盒 JS Mods；统一使用 **`octoii-script`（QuickJS-NG v0.18.0，擦除式 TS/JS + `octoii.d.ts`）** 承载 CodeMode、耐久工作流、沙盒扩展与 `~/.config/octoii/init.ts`。
   - **安全隔离**：每次脚本执行绑定明确的 `principal`、模块目录、允许调用的 host 方法白名单、资源预算与持久化范围；每次 host call 重新过 `Gate`；`init.ts` 的安装与重载必须由宿主显式授权，UI 按键事件绝不可充当生物审批或持久化提权通道；脚本 checkpoint 绑定脚本与模块内容摘要及待决 call ID，恢复时按当前权限重新校验。

---

## 9. 开源与闭源分层边界（渐进式 Open-Core 策略）

遵循 **「组件级先行开源（模式 C），同时为未来可选开源单机无头内核（模式 A）保留清晰接缝」**：

| 类别 | 组件 / 仓库 | 许可与定位 |
| --- | --- | --- |
| **开源层（MIT OR Apache-2.0）** | `octoii-e2ee` · `octoii-tunnel` · `octoii-ai` | 加密与传输层公开可审计，模型词汇统一 |
| **开源层（MIT OR Apache-2.0）** | `siphon-sdk` | 封装 `libsiphon` 稳定 C-ABI（`siphon_abi_v1`），仅拥有产品无关的 **`VolumeStore` / `VolumeAdmin`** 通用存储契约 |
| **开源层（MIT OR Apache-2.0）** | `octoii-term`（含 `octoii-term-holder`） | 跨平台持久 PTY 运行时 + 授权 holder + OSC 7501/7577 + VT 快照协议（100% 产品无关） |
| **开源层（MIT OR Apache-2.0）** | `octoii-harness-*` | 外部 Agent 协议适配器（ACP v2 优先协商、兼容稳定 v1 / Codex / Claude / Plugin） |
| **开源层（MIT OR Apache-2.0）** | `octoii-extensions` + `agents/*.md` 角色库 + `--skill` 规范 | 社区扩展与统一角色库（可选同步开源 `octoii-script` 沙盒层） |
| **闭源层（核心护城河）** | **Siphon**（瘦身聚焦后的加密 `Volume` 状态与 E2EE 同步引擎 + Blind Hub） | 本地段式 `PackStore`、FastCDC Blob、自动 `Archive`、多卷 `siphon-node`、SY v2 同步、盲中继 GC 与离线 `Backup` |
| **闭源层（商业产品）** | **Octoii 产品内核集成**（`ProcKernel` + `octoii-storage::OctoiiStore` + `Gate` + `octoii-daemon`） | 单仓演进，面向 `VolumeStore` 编程，保留本地无同步开源出口 |
| **闭源层（商业产品）** | **Octara Display Server（macOS + iOS）** | 120Hz Metal Glass 视觉工作台、iOS 口袋控制塔、Touch ID / Face ID `SecuritySurface` |
| **闭源层（商业服务）** | **Cloud Sync / Blind Relay / Cloud Node / 团队 Roster** | 托管 SaaS 服务 |

**依赖方向硬不变量**：开源 crate 严禁反向依赖闭源组件；`ProcKernel` 通过 `OctoiiStore` → `VolumeStore` 接缝隔离 Siphon。

---

## 10. 资产保留与分阶段演进路线

演进顺序坚持 **「Slice 1 跑通本机垂直闭环 → Slice 2 在真实固定版 Siphon 上跑通新适配路径与双端故障验证 → Slice 3 迁完最后一个旧消费者后删除 `siphon-durable`、清零全仓私有 Siphon Git 依赖并公开冻结 `siphon_abi_v1` → Slice 4 开放跨机执行与内置真 VT 混合截屏」**，全程保留 `-O0` 参考路径与 `StateVerifier` 作为等价判据：

| 切片 | 核心交付内容 | 强制退出与验收条件 |
| --- | --- | --- |
| **Slice 1** | 本机 `Pty` 驱动 + 单控源 `octoii-term-holder` + 单写入者本地内核（统一 `CallerPrincipal` 准入与扁平 `Proc`）+ `AccountSource::Default` / `agents/*.md` + 外部终端 Ground-State `attach` + Octara **Stage 单 Pane**（1 个宿主生成的受控 Artifact、`AnchoredDraft` 回流与该 Artifact 的 `ui shot`） | 验通：① 同一 `depth = 1` 主体走直接/延迟/跨 Session/无令牌入口权限上限一致；② `blocks_native_subagents` 首条输入前验证与失败拒入；③ 杀 daemon 后经宿主凭据认领 holder + 旧连接滞留写拒绝 + 背压换主取消未写字节；④ 跨帧控制序列中途 `attach` 无花屏；⑤ Stage 受控 Artifact `AnchoredDraft` 防 Follow 漂移与 `ui shot` |
| **Slice 2** | **在固定版本真实 Siphon 上落地 `VolumeStore` / `OctoiiStore` 适配路径**；明确 4 种打开权限（daemon 写者、桌面只读 reader 卷信封、iOS 嵌入 runtime、Blind Hub）；完成双端故障与实验 ABI 等价验证（不要求在此阶段清除 Slice 3 才迁移的旧 crate 依赖） | 实测跑通 **2 设备同步 + 1 轮撤权 + 1 次 GC 重基 + 1 次跨段 `ResyncRequired` + 1 次含附件事件归档→删热引用→换钥 GC→对端读回附件本体** + **四步黄金故障序列**（手机离线签批 → 主控失租 → Hub GC → 主控与手机反向重连：原意可查、旧授权不可执行、UI 不误显为已执行） |
| **Slice 3** | 迁移真实外部驱动（`Direct` / `Acp` v2 优先、兼容稳定 v1）与 `Builtin` 驱动；贯通执行端 `DispatchLog`、`Outbox`、`Alarm`、单 `Proc` 隔离 `Rewind`、失租取消与 `Unknown`；补齐本地派生跨 `Session` 全文索引；**最后一个旧消费者迁完后删除 `siphon-durable`、落实全仓零私有 Siphon Git 依赖并正式冻结 `siphon_abi_v1`** | 用旧基线全部故障用例验证新 owner；通过 `tools/check_layers.py` 全仓依赖门禁与 C-ABI 生命周期三时序+关闭后释句柄测试；保持 `-O0` 参考路径与 `StateVerifier` 等价通过 |
| **Slice 4** | 开放跨机 `octoii/exec/v1`（`vps/p3`）、iOS 离线审批与停稳快照、Octara 内置 GPU 真 VT 终端窗格、完整图层重合成 `ui shot`（含终端独立 `terminal:capture` 权限） | 验通主控失联期间远端退出、换钥撤权后旧手机重连、`Workspace` 迁移期间收到旧审批、以及混合窗口（受控 Browser + 终端 + `SecuritySurface` + `Redacted<T>`）安全截屏与逐像素断言 |

Slice 3 同时验证三类结构化驱动的 Proc 条目同形、冷热重放去重及权限边界。Slice 4 的 Window Manager 按 `BlockRef` 组合各内容通道，具体验收见 RFC-0004。

---

## 11. 已拍板的关键设计决议（Decision Log）

### D-1：Siphon 底层术语与卷粒度
- Siphon 底层统一采用 **`Volume`**（`VolumeId` / `VolumeSpec` / `VolumeStore` / `VolumeAdmin`）。
- 产品层映射坚持 **「1 个 `Session` = 1 个 `Volume`」**（外加 `Catalog` / `Secrets` / `Memory` 三个全局卷），保证按需拉取、独立 `Archive` 与独立 `Lease`；`Session` 卷不双写同步态 `timeline/`，跨 `Proc` 聚合在读侧归并或落本机派生索引。

### D-2：`Pty` 停稳快照触发时机与防泄密
- **触发规则**：`Pty` Agent 仅在 **OSC 7501 `blocked / done / error`**、**进程退出**、或**人类手动触发**时截取 1 份去重纯文本可见屏快照（≤16 KiB）；`ProcKind::Command` 默认不自动拍快照进 Siphon；不引入静默计时器启发式。
- **源头防泄密**：未知终端内容的跨设备同步快照需宿主显式启用（`sync_snapshot`）；高敏输入（密码/密钥提示、秘密收集路径）从源头禁止进入冷日志、本地搜索索引与终端快照；冷快照落盘前额外对已知 Vault `Redacted<T>` 哨兵做精确替换。

### D-3：跨机混合 `Session` 的 Lease、离线 `Inbox` 与永久失主恢复
- **常规运行不跨机抢占 Lease**：
  - **主控在线**：`Session` 唯一写租约归指定主控，远端通过 `octoii/exec/v1` 推送热流与带 `(proc_id, instance_gen, source_seq)` 序号的持久事件，远端保留缓冲直至主控确认（超缓冲上限显式记 `Gap`）；
  - **主控暂时离线**：已配对远端节点与 iOS 不抢租，通过 `InboxStore::enqueue` 投递未核验提案（含 `Blocked`、退出事件、执行回执或离线签批意图）；iOS 读侧通过 `ReadView::read_inbox_pending` + detached 通知零写锁合并呈现，清晰标注为**「待主控处理」**并按 `(proc_id, instance_gen, source_seq)` 折叠，避免晚到 `Blocked` 覆盖已提交 `Exited`；主控上线后按整头校验并 `AckInboxHead` 原子收敛，单条过期记录 `Expired` 且不阻塞同批其余合法条目；
  - **临时未配对 Remote-SSH 节点**：仅在本地暂存缓冲，**绝不允许自行延长受保护执行许可**。
- **永久失主与旧主回归恢复**：
  - 指定 writer 与单调 `writer_generation` 存储在独立 Fenced CAS 键 `authority`（绝不放在 LWW `meta`）并与 `LeaseGuard.epoch` 绑定；失租即停止派发新副作用；
  - 当原主控永久损毁/丢失时，允许保持只读，或由可信权威（如另一受信任设备经显式权威移交）通过单调 CAS 发布更高 `writer_generation` 接管并隔离旧代次；旧主即便从历史备份上线，其旧租约与旧代次也会被立即围栏拒绝。

### D-4：`Acp` 开放协议与 `Direct` 专有驱动边界
- 唯一 `Acp` 协议栈默认优先协商 **ACP v2**（`protocolVersion = 2`），向下兼容稳定 **ACP v1**（`protocolVersion = 1`）（含 `agy acp`、`opencode`、`gemini`、`goose`、`kimi`、`kiro` 及社区扩展）；按实际协商的协议和已实现能力生成 `DriverCaps`；未获证实的权限模式、恢复与硬隔离能力保持关闭；`Direct` 严格聚焦 `Codex` 与 `Claude` 两个专有协议驱动；无 ACP 的 CLI 由 `Pty` + `agents/*.md` 零成本兜底。

### D-5：Octara Display Server 焦点礼仪与图层重合成 `ui shot`
- Agent 调用 `octoii ui open / do` 默认强制 `focus = false`；人类 CLI 默认 `focus = true`。
- Slice 1 仅开放宿主生成的指定受控 Artifact 的 `ui shot`；Slice 4 混合窗口 `ui shot` 必须从同一冻结帧的**已授权图层重新合成**：逐 Pane 校验资源类型（`Artifact/Diff/Files/ScenePacket` 需 `view:read`，受控 `Browser` 需 `preview:capture`，终端默认排除并单列 `terminal:capture` 权限）与所属 `Session`，未知图层、采样敏感背景的缓存纹理、`SecuritySurface` 与 `Redacted<T>` 默认硬排除；写入目标文件前另行校验输出路径写权限。

### D-6：桌面端推进顺序
- Slice 1 优先落地「外部终端 + Octara Stage 视觉伴随窗（1 个受控 Artifact + `AnchoredDraft` 回流）」；Slice 4 补齐 Octara 内置 GPU 真 VT 终端窗格与全混合图层 `ui shot`，全程共享同一套 `octoii-term` 与 `ProcKernel` 底座。

### D-7：扁平 `Proc` 模型、最多 1 层派生与原生子 Agent 禁用机制
- **扁平模型 + 统一 `CallerPrincipal` 准入**：`Session` 内所有 `Proc` 平级归属 `Session`，只读来源 `spawned_by: Option<ProcId>` 永远由 `Kernel` 根据已认证主体写入（无令牌连接 Fail-Closed）；所有新建执行者路径共享同一能力校验（`depth = 1` 不具备新建执行者能力，常规 `schedule` 只唤醒原 `Proc`）；强杀 `depth = 0` 通过单 writer 串行化的 `kill --cascade` 连带止损派生活跃 `Agent`。
- **驱动原生子 Agent 禁用（诚实能力位 + 可选提示词）**：托管 `Agent` 默认在驱动层禁用内部子 Agent，通过 `DriverCaps.blocks_native_subagents: bool` 诚实上报当前启动版本/配置/模式是否已通过首条输入前验证（`resume`/`configure` 重验）；`false` 时不宣称拦截外部 CLI 内部黑盒，要求硬隔离或精确子任务预算的委派直接拒绝准入；`AgentInjection.skill_prompt: Option<String>` 仅作可选协作引导，不影响准入裁决。
