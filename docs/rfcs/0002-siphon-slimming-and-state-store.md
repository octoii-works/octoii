# RFC-0002：Siphon 瘦身与 `StateStore` 适配规格

- **状态**：Proposed（配套 [RFC-0001](0001-agent-os-proc-kernel.md) 子规格；不影响当前 v4 代码与锁文件）
- **日期**：2026-12-04
- **实测基线**：Siphon `v0.0.1 @ 13c09cea87d3ec9a5b20ab1e8be12b1b264a8091`（12 crates，约 107.6K 行 Rust）

---

## 1. 目标与核心结论

在 [RFC-0001](0001-agent-os-proc-kernel.md) 将 Octoii 重构为 **平等 `Proc` 微内核** 后，Siphon 不再需要承担 LLM Turn 执行器、远程进程沙盒或产品桥接职责；**但经逐文件极端场景审查（Chesterton's Fence），Siphon 既有的存储、多分区冷热调度、E2EE 同步、盲中继 GC、自动冷归档与弱网/云端加速护城河全部保留，并通过极简 C-ABI 开箱自动运转**。

本次边界重整聚焦达成四个硬目标：
1. **只拆错位边界、零误伤核心护城河**：仅删除 `siphon-durable` 的 LLM Turn 执行器主体（抽离完整 `mailbox` 与通用 `archive` 进 `siphon-db`），并将 `siphon-sandbox`（零损耗拆分迁回 `octoii-term` / `octoii-sandbox` / `octoii/exec/v1`）与 `siphon-octoii-bridge` 移出 Siphon 仓库；**保留 9 个核心 crate（含 `siphon-node` 藏于 `siphon-ffi` 之后作为内部多分区引擎总管）**。
2. **彻底去 `Scope` 化与双向不泄露**：Siphon 底层统一采用纯存储视角术语 **`Partition`**；Octoii 领域层不再裸用任何 Siphon 类型，仅通过 `StateStore` 4 个极简数据面 Trait（**9 方法**）+ 1 个控制面 Trait（`StorageAdmin`）交互。
3. **默认逆序扫描 + 自动冷归档 + 离线灾备**：`SnapshotView` 默认采用 **`ScanOrder::Desc`（逆序，最新在前）**；热转冷归档通过 `PartitionSpec::ColdArchiveRule` 内置在 Siphon 中由 `siphon-node` P2 自动封存、读侧 100% 透明；离线全密文灾备导出/恢复收口在 `StorageAdmin`。
4. **机制内聚、零旋钮最优默认**：上层只需选择 `TargetProfile::{Desktop, Mobile, CloudNode}`，所有核心机制（冷热休眠、MLFQ P0/P1/P2、Group Commit、TOAST 大值溢出、自动冷归档、自动在线/盲存储 GC、离线 `GcPublicationFenced` 自动重基、持久双向双车道同步）全部默认启用最优参数运转。

---

## 2. Siphon 12 个 Crate 精确归位与零误伤清单（基于 `13c09ce` 实测）

| Crate | `src/` 规模 | 处置决策 | 具体改造内容与极端场景保全 |
| --- | --- | --- | --- |
| **`siphon-kernel`** | 9 files / 2.1K 行 | **完整保留** | 保留 `aligned`、`arena`、`binary_fuse`、`radix`、`simd`、`timing_wheel`、`entity`、`metrics`（服务内部 `siphon-node` 与 `siphon-store`） |
| **`siphon-store`** | 19 files / 8.0K 行 | **完整保留并更名** | 保留 PackStore 4 KiB 单日志 Group Commit、加密帧（`Standard` / `HighSensitivity`）、`Lease`、`FenceInfo`、`ObjectChunkStore`/`TieredStore`/`NamespacedChunkStore`（云中继后端）、`O_DIRECT`/`io_uring`（云节点 feature）与 `fault`；`ScopeId` 统一更名为 **`PartitionId`** |
| **`siphon-db`** | 28 files / 11.8K 行 | **保留并吸收 2 个通用原语** | 保留 Prolly Tree、FastCDC `blob`、TOAST 透明大值溢出、3-Way Merge（`history.rs`）、`NodeCache`、`DeltaRing`、`snapshot_advance`、可选 `DerivedIndex`（`flat`/`trigram`/`gcs`）、`DbLimits` 写前 Fail-Fast；**从 `siphon-durable` 完整迁入去 Turn 化的 `mailbox` 与通用前缀自动冷归档 `archive`** |
| **`siphon-node`** | 12 files / 7.6K 行 | **保留并内部化（藏于 FFI 后）** | 不再作为 Octoii 外部 Actor 调度器暴露；在「1 Session = 1 Partition」下作为 `libsiphon` 内部总管，承担数千分区的 `Cold ↔ Warm ↔ Active` 休眠（64B `ScopeCore`）、`SyncMux` 信用复用、全盘 `GcCoordinator` 与 P0/P1/P2 公平调度；仅解除 `dev-dependencies` 对 `siphon-durable` 的依赖 |
| **`siphon-tokio`** | 6 files / 2.2K 行 | **保留** | 保留 `TokioPackReader`、credit 同步通道、`tunnel` 集成，移除 `durable`/`sandbox` 胶水 |
| **`siphon-sync`** | 9 files / 6.8K 行 | **完整保留** | 保留持久双向增量 `SyncSession`、SY v2、Negentropy、Snap-sync、Merkle 证明与可选 RIBLT（术语对齐 `PartitionId`） |
| **`siphon-hub`** | 7 files / 3.3K 行 | **完整保留** | 保留 Blind Hub 密文中继、`BinaryFuse` 盲存储 GC（含 `GcPublicationFenced { cutoff_ms }`）、`mirror` 与 `recovery` |
| **`siphon-net`** | 9 files / 3.5K 行 | **完整保留（按 Profile 装配）** | 保留插在 `octoii-tunnel` 4 个 SPI 上的商业加速层（移动 Wi-Fi↔5G Make-before-Break、弱网 P0 FEC、Relay Backbone、Linux GSO/`io_uring`、多租户 QoS） |
| **`siphon`** | 2 files / 0.3K 行 | **保留并精简** | 保留 `TargetProfile::{Desktop, Mobile, CloudNode, WasmEdge}` 最优默认预设门面，删除 `durable` / `sandbox` / `bridge` feature |
| **`siphon-durable`** | 14 files / 8.1K 行 | **抽离 2 模块后删除** | 完整抽离 `inbox.rs`（含 `rebase_detached_inbox`）→ `siphon-db::mailbox`、通用化 `archive.rs` → `siphon-db::archive`；删除 LLM Turn 状态机（`engine.rs` / `turn.rs` / `handler.rs` / `checkpoint.rs` / `record.rs` 等） |
| **`siphon-sandbox`** | 12 files / 7.7K 行 | **移出 Siphon、零损耗拆分归位** | **绝不丢弃任何极端场景代码**：<br>• `process/{macos,linux,unix,pty}.rs`（XNU `release_pty_exit` 防死锁、`TIOCPTYGNAME`/`TIOCGPTPEER`、fork 后 `CLOEXEC` 清理、`ProcessIdentity` 防 PID 复用误杀）→ 迁入开源 **`octoii-term`**<br>• Seatbelt（防 `DYLD_*` 注入）+ Landlock/Seccomp + FD-Safe `PathPolicy`（防 TOCTOU/symlink 逃逸）→ 迁入 **`octoii-sandbox`**<br>• `remote.rs` + `managed.rs` + `output.rs`（`AuthenticatedExecSession`、`action_digest` 服务端重算、防遗忘重试日志、信用流控与截断水位）→ 迁入 Octoii 作为 **`octoii/exec/v1`** 核心 |
| **`siphon-octoii-bridge`** | 5 files / 1.4K 行 | **移出 Siphon** | 迁回 Octoii 仓库作为可选外部 HTTP/SSE/MCP 桥接扩展，彻底移除 Siphon 对 `octoii-durable-*` 的反向依赖 |

---

## 3. `siphon-db` 内置两大自动化原语与开箱最优默认机制

### 3.1 通用脱机信箱（`siphon-db::mailbox`，完整保留极端场景重基）
- **定位**：允许**不持有写入 Lease** 的已授权设备（离线 iOS 批复 `SignedApproval`、主控离线时远端 `vps` 上报 `Blocked` 快照）向目标 `Partition` 投递带 16 字节幂等键的 `MailboxEntry`。跨机永远不抢占 Lease，读侧（`read_detached`）零写锁合并主流与待处理信箱。
- **撞上 Blind Hub GC 后的内部自动重基（核心极端场景防御）**：当离线设备重连投递撞上 `HubError::GcPublicationFenced { cutoff_ms }` 时，由 `libsiphon` 内部自动调用 `rebase_detached_inbox` 将本地离线意图重放到最新权威头（`hlc > cutoff_ms` + 新签名）后重投，上层无需写脏重试代码。
- **防篡改隔离 + 恰好一次消费**：主控端 `drain` **只提取并校验系统信箱前缀下的条目**（绝不盲目合入 detached 分支对其他业务键的修改），检测同 ID 异载荷冲突攻击，并在 `PartitionWriter::commit` 中与业务写入、幂等 `seen_key` 及 `WriteOp::AckMailbox` 放进**同一笔原子 CAS 事务**。

### 3.2 内置自动热转冷归档（`siphon-db::archive` + `siphon-node` P2）
- **声明式策略（零业务层键空间污染）**：通过 `PartitionSpec` 声明 `ColdArchiveRule`：
  - **默认最优参数**：`hot_tail_keys = 512`（远超首屏 48 turns / 256 events 窗口，日常 99% 读取只走热树）、`segment_keys = 1024`（每满 1024 条封存 1 个不可变 FastCDC `BlobLink`，兼顾压缩率与移动端按需拉取粒度）、`stream_delimiter = Some(b'/')`（按子流 `log/<proc_id>/` 各自维护独立归档水位，多 `Proc` 互不干扰且单 `Proc` 读保持 `O(limit)`）。
- **硬性 `AppendOnly` 约束（绝不搞冷热叠层 Tombstone）**：冷归档仅允许用于单调追加前缀（如 `log/`）；若写入尝试修改或删除 `<= archived_through_key` 的已封存历史键，在 `put` 阶段 **Fail-Fast 返回 `StoreError::ArchivedKeyImmutable`**。
- **后台无感封存**：`siphon-node` 的 `P2` 调度器在持租节点空闲时自动发起单笔 Fenced CAS 封存（写系统冷段索引 + 推游标 + 裁热键）；若期间前台 `P0` 写入推进了 Head，P2 自动让步，零阻塞、零损坏。
- **读侧 100% 透明（默认 `ScanOrder::Desc` 逆序）**：
  - `SnapshotView::scan_prefix` / `scan_range` **默认逆序（`ScanOrder::Desc`，最新在前）**，读取最新 N 条永远只碰热树 `O(limit)`；
  - 向上翻阅历史跨过归档水位时，Siphon 自动按需解码本地缓存冷段或向 Blind Hub 拉取对应加密冷段；若移动端离线且本地缺失该冷段，显式返回 `StoreError::ColdSegmentUnavailable { blob_ref }` 供 UI 优雅提示“联网加载更早历史”。

### 3.3 开箱最优默认机制总表（Zero-Knob Optimal Defaults）

调用方打开 `libsiphon` 时只需声明 `TargetProfile::{Desktop, Mobile, CloudNode}`，所有核心机制默认启用最优策略，不向业务层泄漏调参复杂度：

| 机制维度 | 默认最优行为 / 参数 | 说明 |
| --- | --- | --- |
| **扫描顺序** | `ScanOrder::default() = Desc`（逆序，最新在前） | 杜绝首屏误扫最老冷段，热尾读取恒为 `O(limit)` |
| **自动冷归档** | `hot_tail_keys = 512`、`segment_keys = 1024`、`delimiter = '/'` | `siphon-node` P2 自动单笔 CAS 封存，热树永不膨胀 |
| **多分区托管** | `Cold ↔ Warm ↔ Active`（冷分区 64B `ScopeCore`）+ 3 级 MLFQ | `P0` 交互/租约 > `P1` 定时/回执 > `P2` 后台归档/同步/GC；同 tick 并发写自动 Group Commit |
| **大值与写前校验** | TOAST/BlobDB 透明溢出默认开启 + `DbLimits` 写前 Fail-Fast | 杜绝 ≥64 KiB 值在 Prolly `rollup` 时砖分区；超限在 `put` 立即失败 |
| **在线 GC 与盲中继 GC** | `siphon-node` P2 按脏块比例/周期自动触发 | 全盘 `GcCoordinator` Mark-and-Sweep + 云端 `BinaryFuse` 摘要；删废弃 Session 直接走 `drop_partition` O(1) 物理回收 |
| **离线信箱重基** | 遇 `GcPublicationFenced { cutoff_ms }` 内部自动重基重试 | 离线端多天断网恢复后自动对齐权威头，上层零重试样板 |
| **同步与传输** | 持久双向增量 `SyncSession` + 控制/批量双车道 + Watch 30–60ms 合批 | `Desktop`：高速 PackStore + LZ4；`Mobile`：紧凑内存预算 + LZ4 + 弱网 `siphon-net` 切换；`CloudNode`：`O_DIRECT`/`io_uring` + 多租户 + `ObjectChunkStore`/`TieredStore` |
| **错误与恢复** | M9.1 结构化恢复错误全链路透传 + 跨段翻转显式 `ResyncRequired` | `Conflict`/`EpochFenced`/`GcPublicationFenced` 均带最新坐标实现 1-RTT 确定性恢复 |

---

## 4. `StateStore` Trait ↔ Siphon 1:1 映射表

[RFC-0001 第 3.3 节](0001-agent-os-proc-kernel.md#L81-L231) 定义的 **4 个数据面 Trait（9 个方法）+ 1 个控制面 Trait（`StorageAdmin`）** 与收束后 Siphon 的精确映射关系如下：

| `StateStore` Trait 方法 | 对应 Siphon 原语 | 关键不变量 |
| --- | --- | --- |
| `PartitionReader::snapshot` | `siphon_db::PartitionReader::open_snapshot` | 零写锁验证读（Canonical Watermark），默认 `ScanOrder::Desc` 透明跨热/冷段 |
| `PartitionReader::advance` | `siphon_db::PartitionReader::snapshot_advance` | 增量延伸返回 `Advanced(snap)`；跨段翻转/跳跃显式返回 `ResyncRequired` |
| `PartitionReader::watch_prefixes` | `siphon_db::PartitionWatch` + `DeltaRing` + `RadixTree` | 30–60ms 合批，仅推送命中前缀的 key-only 变更 |
| `PartitionWriter::acquire_lease` | `siphon_store` 签名 `Lease` + `FenceInfo` | 单主控持租（跨机不抢占，离线端仅走 `Mailbox`）；租约失效携带 `FenceInfo` |
| `PartitionWriter::commit` | `siphon_db::PartitionTx` 原子 CAS + `siphon-node` Group Commit | 校验 `lease.epoch`、`expected_rev`、`ExpectAbsent`/`ExpectHash`、拒绝修改已归档旧键，同事务 `AckMailbox` |
| `MailboxStore::enqueue` | `siphon_db::mailbox::enqueue` + 自动 `rebase_detached_inbox` | 无需持 Lease；幂等去重；撞上 Hub GC 自动重基 |
| `MailboxStore::peek` | `siphon_db::mailbox::peek` / `read_detached` | 仅读取受隔离验证的信箱条目，配合 `AckMailbox` 原子消费；读侧支持离线合并呈现 |
| `BlobStore::put_blob` / `get_blob` | `siphon_db::blob`（FastCDC `BlobCap`） | 内容寻址大对象，支持离线懒加载与全盘 GC 可达性追踪 |
| `StorageAdmin::open_partition` / `drop_partition` | `siphon_node::NodeHost` + `siphon_store` 分区注册/删除 | 声明加密帧、`PrefixMerge` 与 `ColdArchiveRule`；删废弃 Session 走 `drop_partition` O(1) 物理回收 |
| `StorageAdmin::configure_sync` / `sync_status` | `siphon_node::SyncMux` + `siphon_sync` + `siphon_hub` + `siphon_net` | 按 `TargetProfile` 自动装配最优传输/弱网策略；`MasterRootKey` 仅在打开引擎时经安全存储注入 |
| `StorageAdmin::run_gc` | `siphon_node::GcCoordinator` + `siphon_hub::gc` | 正常由 P2 自动触发；保护全部活跃分区根、冷段索引与 `BlobRef` |
| `StorageAdmin::export_backup` / `restore_backup` | `siphon_store` 一致 `GcEpoch` 快照导出 + `siphon_hub::recovery` | 导出全密文可校验离线灾备包（可安全存 NAS/硬盘/iCloud），恢复前验证全部 Merkle 与签名头 |
| `StorageAdmin::metrics_snapshot` | `siphon_kernel::MetricsSink` 内部原子聚合 | 一次性拉取观测快照，零热路径跨 FFI 回调 |

---

## 5. Octoii 存储适配层（`octoii-storage`）：领域 ID 到 Siphon 分区的唯一桥梁

为严格守住 **「Siphon 不向上泄露，业务 Scope 不向下泄露」**，在 Octoii 中设立单一存储适配层（对外只暴露强类型业务接口，对内实现 `StateStore` 映射）：

### 5.1 确定性分区派生（全局仅 4 类分区）

| 业务分区 | `PartitionId` 派生公式（取 BLAKE3 前 16 字节） | `Sensitivity` | 合并规则（`PrefixMerge`） |
| --- | --- | --- | --- |
| **`Catalog`** | `blake3("octoii/v1/partition/catalog" \|\| authority_id)` | `Standard` | 默认 `LwwHlc`（Workspaces、Devices、Session 摘要、`agents/*.md` 元数据、Grants；**`QuotaTracker` 态势严格按状态跃迁或 ≥5 分钟节流写入，避免高频刷写引发多余多端同步**） |
| **`Secrets`** | `blake3("octoii/v1/partition/secrets" \|\| authority_id)` | **`HighSensitivity`** | 默认 `FencedOnly`（禁压缩 + Padmé 填充，独立加密域） |
| **`Memory`** | `blake3("octoii/v1/partition/memory" \|\| authority_id)` | `Standard` | `LwwHlc` + 乐观 `ExpectHash`（长期记忆与可复用 Skills） |
| **`Session(id)`** | `blake3("octoii/v1/partition/session" \|\| session_id)` | `Standard` | 见 5.2 节键空间表（**1 `Session` = 1 `Partition`**，落实 `D-1`） |

> **跨 `Session` 长期规模化搜索**：`Catalog` 仅保存标题、标签与近期摘要；面对数千条历史 `Session` 的全文检索，由每台设备维护一份**本机派生的只读全文索引**（从本地 PackStore 异步增量构建，**不参与跨端同步**），避免一次搜索打开数百个加密分区。

### 5.2 `Session` 分区键空间规范（完整、正交、零冗余）

| 键前缀 | 合并策略 | 写入内容与说明 |
| --- | --- | --- |
| `meta` | `LwwHlc` | `SessionMeta`：标题、`workspace_id`、worktree/host 绑定、窗口布局提示、创建时间 |
| `procs/<proc_id>` | `FencedOnly` | `ProcRecord`：逻辑身份、父子树、`DriverTier`、`AttentionState`、摘要（**严禁写入本机 PID / holder UDS / 本地凭证路径**） |
| `log/<proc_id>/<seq_be64>` | `FencedOnly` + 自动冷归档（按 `/` 子流） | L1/L2 结构化事件流或 L0 稀疏语义节点；`AppendOnly` 声明 `ColdArchiveRule`（默认热尾 512 / 每段 1024），`ScanOrder::Desc` 读侧透明跨冷热段 |
| `approvals/<approval_id>` | `FencedOnly` | 待处理审批与唯一胜出裁决（通过 `WriteOp::ExpectAbsent` 原子防多端脑裂） |
| `receipts/<proc_id>/<tool>/<idem_key>` | `FencedOnly` | Syscall / 扩展幂等执行回执（通过 `WriteOp::ExpectAbsent` 防重放） |
| `artifacts/<artifact_id>` | `FencedOnly` | 版本化 Artifact 清单，大文件内容指向不可变 `BlobRef`（Session 内所有 `Proc` 共享） |
| `views/<view_id>` | `FencedOnly` | 持久 `ScenePacket` / 视图状态（Session 内共享） |
| `scratch/<key>` | `FencedOnly` | Session 共享草稿本（通过 `WriteOp::ExpectHash` 乐观并发编辑） |
| `driver/<proc_id>/<key>` | `FencedOnly` | 驱动私有耐久状态（例如 `NativeAgentDriver` 回滚检查点 `ckpt/<turn>` + `BlobRef`、`octoii-script` 的 `ScriptCheckpoint`） |
| `_mailbox/`（系统保留） | `Mailbox` | 跨端脱机指令（iOS `SignedApproval` / `ProcSend` / `Interrupt`，或主控离线时已配对 `vps` 投递的 `Blocked` 停稳快照） |

### 5.3 双后端可插拔（支撑测试、DST 与未来模式 A 开源出口）
1. **`SiphonSdkStateStore`（闭源生产后端，经 C-ABI 接入）**：通过开源极薄封装 `siphon-sdk` 绑定预编译 `libsiphon`，提供完整 E2EE、PackStore、FastCDC、SY v2 同步、Blind Hub 与在线 GC。
2. **`MemStateStore` / `LocalStateStore`（轻量本地后端）**：~300 行纯内存/本地文件实现同一套 4 个 Trait，用于 `octoii-core` 毫秒级单元测试、`SimCluster` 确定性仿真，以及开源单机无同步版无头内核（RFC-0001 模式 A）时的默认零私仓后端。

---

## 6. Siphon 稳定 C-ABI 边界（`siphon-ffi` + `siphon-sdk`）

正因为 `StateStore` 已经收敛为 **4 个数据面 Trait（仅 9 个方法）+ 1 个 `StorageAdmin` 控制面 Trait**，Siphon 通过稳定 **C-ABI（`siphon_abi_v1`）** 独立分发预编译产物，彻底消除 Octoii 对私有 Siphon Git 源码仓的依赖（替代 v4 的私有 Cargo Git 依赖约定）：

```text
Octoii 仓库（零 Siphon 私有 Git 依赖）
  octoii-storage::SiphonSdkStateStore
        │  依赖开源极薄绑定 crate `siphon-sdk`（~400 行，封装全部 unsafe）
        ▼  稳定 C-ABI (`siphon_abi_v1`，`siphon-sdk.lock` SHA-256 校验)
Siphon 私有仓库
  crates/siphon-ffi ──产出──▶ libsiphon.a / libsiphon.dylib / Siphon.xcframework + siphon.h
```

### 6.1 四条 FFI 工程红线
1. **绝不跨边界传递 Rust 类型或 Tokio Future**：`libsiphon` 内部自持 Tokio runtime、`siphon-node` 多分区调度总管与内存分配器；对外仅暴露不透明句柄（`SiphonEngine*` / `SiphonSnapshot*` / `SiphonLease*` / `SiphonWatch*`）、带 M9.1 结构化恢复坐标的错误载荷 `SiphonError`（保留 `Conflict` / `EpochFenced` / `GcPublicationFenced { cutoff_ms }` / `ColdSegmentUnavailable`）与配对释放的 `SiphonBytes { ptr, len, cap }` + `siphon_bytes_free`。异步接口走 `extern "C" fn(user_data, status, result)` 回调，在 `siphon-sdk` 内部桥接回 `LocalFuture`，上层 0 行 `unsafe`。
2. **ABI 版本强握手与 Fail-Closed**：强制导出 `siphon_abi_version() -> u32` 与 `siphon_capabilities() -> u64`；主版本不匹配直接拒绝初始化。
3. **粗粒度批处理与合批回调**：`commit` 的 `WriteOp` 列表一次编码成紧凑二进制块跨 FFI 提交；`watch_prefixes` 在 FFI 内部完成前缀过滤与 30–60ms 合批后再回调。
4. **全平台合法交付**：macOS / Linux 开发期支持动态链接 `libsiphon.dylib/.so`（改 Siphon 无需重编 Octoii）；正式发布版按平台静态链接 `libsiphon.a` 或打入已签名 `.app` / **`Siphon.xcframework`（iOS App Store 完全合规）**，通过 `siphon-sdk.lock` 锁定产物 SHA-256。

---

## 7. 零历史包袱基线与验证门禁

由于产品尚未对外部用户开放，**所有协议、存储格式与领域派生域全部归零回到干净的 `v1` 初始化基线**（如 `octoii/v1/partition/*`、`siphon_abi_v1`、`octoii/exec/v1`），**不保留任何旧格式兼容垫片、双轨解析或历史迁移工具**。

### 验证门禁
1. **架构边界门禁**：`tools/check_layers.py` 强制禁止 `octoii-core` / `octoii-client` / `octoii-ui*` / 全部开源 crate 直接依赖私有 Siphon；Octoii 全仓通过 `siphon-sdk` + `StateStore` 唯一接缝通信。
2. **契约等价测试**：同一套 `StateStore Conformance Suite` 同时跑通 `MemStateStore` 与真实预编译 `libsiphon`（覆盖 `ExpectAbsent` 审批防脑裂、`AckMailbox` 与 `GcPublicationFenced` 离线重基、`ScanOrder::Desc` 透明跨自动冷归档读、离线 `ColdSegmentUnavailable`、`drop_partition` O(1) 回收、`export_backup`/`restore_backup` 往返、以及 iOS 静态链接烟雾测试）。
3. **双层 DST 分工**：
   - **Siphon 仓内**：纯 Rust + `siphon-store::fault` 验证 PackStore 恢复、同步、盲中继 GC 与故障注入；
   - **Octoii 仓内**：纯 Rust `MemStateStore`（带故障注入钩子）跑 `ProcKernel` / `Session` / 跨端 `Blocked` 审批 / `QuotaTracker` 的高速 `SimCluster` 确定性仿真。
