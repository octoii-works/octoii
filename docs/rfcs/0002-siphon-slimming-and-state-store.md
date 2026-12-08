# RFC-0002：Siphon 瘦身与 `VolumeStore` / `OctoiiStore` 适配规格

> 当前 Store 所有者线程、持久化信封和 SDK 模块边界见 [RFC-0011](0011-non-ui-architecture-overhaul.md)。

- **状态**：Accepted。`siphon_abi_v1` 已在 Slice 3 退出时冻结。
- **Slice 3 落地**：已配置的 daemon 卷经 SDK 使用 Blind Hub 租约、可信时钟和 CAS。真实 Hub 验收覆盖历史信封、换钥 GC 后冷附件复读，以及从嵌入式移动签批入口经 daemon 到桌面投影的两种重连顺序。失效签批保留原始签名且不会派发，合法签批完成后才投影为 `Executed`。
- **执行边界**：本地隔离、旧受管进程的输出捕获和 `octoii/exec/v1` 由 `octoii-sandbox` 持有。持久 PTY holder 继续由 `octoii-term` 持有。标准工具通过 Octoii 的存储接口接收快照和 SDK Blob pin。
- **日期**：2026-12-04
- **实测基线**：Siphon `v0.0.1 @ 13c09cea87d3ec9a5b20ab1e8be12b1b264a8091`（12 crates，约 107.6K 行 Rust）

---

## 1. 目标与核心结论

在 [RFC-0001](0001-agent-os-proc-kernel.md) 将 Octoii 重构为 **平等 `Proc` 微内核** 后，Siphon 不再需要承担 LLM Turn 执行器、远程进程沙盒或产品桥接职责；但经逐文件极端场景审查，Siphon 既有的存储引擎（含本地段式后端 **`PackStore`** 与云端对象/分层后端）、多卷冷热调度、E2EE 同步、盲中继 GC、自动冷归档与弱网/云端加速护城河全部保留。

本次边界重整聚焦达成四个硬目标：
1. **只拆错位边界、按安全构建顺序退场**：`siphon-durable` 的 LLM Turn 执行器主体**延后至 Slice 3 最后一个消费者迁完后再删除**（先抽离完整 `inbox` 与通用 `archive` 进 `siphon-db`）；`siphon-sandbox`（零损耗拆分迁回 `octoii-term` / `octoii-sandbox` / `octoii/exec/v1`）与 `siphon-octoii-bridge` 移出 Siphon 仓库；**保留 9 个核心 crate（含 `siphon-node` 藏于 `siphon-ffi` 之后作为内部多卷引擎总管）**。
2. **统一 `Volume` 术语与单一契约 Owner**：
   - Siphon 与开源 **`siphon-sdk`** 底层统一使用纯存储视角术语 **`Volume`**，只拥有产品无关的通用存储接口 **`VolumeStore` / `VolumeAdmin`** 与稳定 C-ABI；
   - Octoii 侧由唯一适配层 **`octoii-storage`（`OctoiiStore`）** 拥有领域映射、确定性 `VolumeId` 派生、键编码与产品级不变量（如跨 `Session` 的 `Outbox` 与审批协调）。
3. **补齐全部存储正确性闭环**：用 **`StagedBlob` → `BlobRef`** 原子移交 GC pin；用不透明已验证 **`Cursor`** 与原子 `watch_prefixes` 消除分叉、回退与订阅空窗；将 **`ReadView`** 全面异步化以匹配透明冷段拉取；用整头 **`AckInboxHead`** 与受控重基闭合脱机 `Inbox`；用定长二进制键与条数+字节双限修复自动 **`Archive`**；用前台 **`tombstone_volume`** 与独立跨卷 **`Backup`** 取代不实承诺。
4. **机制内聚、区分默认参数与性能基准**：调用方按 `TargetProfile::{Desktop, Mobile, CloudNode}` 装配默认策略；明确区分**默认参数**（如 `hot_tail_keys = 512`、`segment_keys = 1024`、Watch 合批 `30–60 ms`）与**指定硬件上的实测基准**，不把默认参数包装成无条件硬性能承诺。

---

## 2. Siphon 12 个 Crate 精确归位与跨模块迁移不变量清单

### 2.1 Crate 归位总览（基于 `13c09ce` 实测）

| Crate | `src/` 规模 | 处置决策 | 具体改造内容与极端场景保全 |
| --- | --- | --- | --- |
| **`siphon-kernel`** | 9 files / 2.1K 行 | **完整保留** | 保留 `aligned`、`arena`、`binary_fuse`、`radix`、`simd`、`timing_wheel`、`entity`、`metrics` |
| **`siphon-store`** | 19 files / 8.0K 行 | **完整保留并更名** | 保留本地段式存储后端 **`PackStore`**（4 KiB 扇区对齐单日志 Group Commit、`PackReader`）与云端 `ObjectChunkStore`/`TieredStore`/`NamespacedChunkStore`、加密帧（`Standard` / `Strict`）、`Lease`、`FenceInfo`、`O_DIRECT`/`io_uring` 与 `fault`；`ScopeId` 统一更名为 **`VolumeId`** |
| **`siphon-db`** | 28 files / 11.8K 行 | **保留并吸收 2 个通用原语** | 保留 Prolly Tree、FastCDC `blob`（`stage_blob` + `BlobRef` 原子 pin）、TOAST 透明大值溢出、3-Way Merge（`history.rs`）、`NodeCache`、`DeltaRing`、`snapshot_advance`、可选 `DerivedIndex`、`DbLimits` 写前 Fail-Fast；**从 `siphon-durable` 完整迁入通用 `inbox` 与通用定长前缀冷归档 `archive`** |
| **`siphon-node`** | 12 files / 7.6K 行 | **保留并内部化（藏于 FFI 后）** | 不再作为 Octoii 外部 Actor 调度器暴露；作为 `libsiphon` 内部多卷总管，承担数千 `Volume` 的 `Cold ↔ Warm ↔ Active` 休眠（64B 元数据）、`SyncMux` 信用复用、全盘 `GcCoordinator` 与 P0/P1/P2 公平调度（含 P2 最低进展与磁盘压力策略） |
| **`siphon-tokio`** | 6 files / 2.2K 行 | **保留** | 保留 `TokioPackReader`、credit 同步通道、`tunnel` 集成，移除 `durable`/`sandbox` 胶水 |
| **`siphon-sync`** | 9 files / 6.8K 行 | **完整保留** | 保留持久双向增量 `SyncSession`、SY v2、Negentropy、Snap-sync、Merkle 证明与可选 RIBLT（术语对齐 `VolumeId`） |
| **`siphon-hub`** | 7 files / 3.3K 行 | **完整保留** | 保留 Blind Hub 密文中继、`BinaryFuse` 盲存储 GC（含 `GcPublicationFenced { cutoff_ms }`）、`mirror` 与认证拒绝原因编解码（`siphon_hub::recovery`，注：它不是整机备份协议） |
| **`siphon-net`** | 9 files / 3.5K 行 | **完整保留（按 Profile 装配）** | 保留插在 `octoii-tunnel` SPI 上的移动弱网切换、P0 FEC、Relay Backbone、Linux GSO/`io_uring` 与多租户 QoS |
| **`siphon`** | 2 files / 0.3K 行 | **保留并精简** | 保留 `TargetProfile::{Desktop, Mobile, CloudNode, WasmEdge}` 预设门面，待 Slice 3 后移除 `durable` / `sandbox` / `bridge` feature |
| **`siphon-durable`** | 14 files / 8.1K 行 | **Slice 2 抽离 2 原语，Slice 3 迁完后删除** | 抽离 `inbox.rs` → `siphon-db::inbox`、`archive.rs` → `siphon-db::archive`；其余不变量按 2.2 节迁入 `ProcKernel` / `OctoiiStore` / `Builtin` 后，于 Slice 3 最后一个消费者退场后删除 |
| **`siphon-sandbox`** | 12 files / 7.7K 行 | **移出 Siphon、零损耗拆分归位** | 按 2.2 节拆分迁入开源 `octoii-term`、`octoii-sandbox` 与 `octoii/exec/v1` |
| **`siphon-octoii-bridge`** | 5 files / 1.4K 行 | **移出 Siphon** | 迁回 Octoii 仓库作为可选外部 HTTP/SSE/MCP 桥接扩展 |

### 2.2 跨模块迁移不变量清单（防止拆分丢契约）

| 原模块与原子操作 | 目标 Owner | 失败 / 异常结果契约 | 必须继承验证的故障用例 |
| --- | --- | --- | --- |
| `siphon-durable`：跨 `Session` 持久 `signal` / `outbox` | `ProcKernel::Kernel` + `OctoiiStore` | 源端写入 `outbox/<id>` 持久留痕，目标端按幂等键去重收敛；失租即停止投递，不丢不重 | 源端发后崩溃恢复、目标端重复接收去重 |
| `siphon-durable`：持久 `alarm`（定时唤醒） | `ProcKernel::Kernel` | 持久化于 `Session` 卷；失租立即取消本机触发；到点唤醒必须复核当前租约与状态 | 失租后旧主控禁止触发定时副作用、重启后按时恢复唤醒 |
| `siphon-durable`：运行中 effect 确认与失租取消 | `ProcKernel::Gate` + `DispatchLog` | 先持久预留 `dispatch_id` 再派发；失租取消未发副作用；已发未确认恢复后按原 ID 对账，无法证明标 `Unknown` | 派发后回执落盘前崩溃、失租瞬间并发派发拦阻 |
| `siphon-durable`：`checkpoint` 与 `rewind` | `Drivers::Builtin`（`driver/<proc_id>/...`） | 在新 Fenced Commit 中仅恢复该 `Proc` 私有 KV 与 `BlobRef`，保留当前历史与系统队列；**绝不回滚同 `Session` 兄弟 `Proc` 的 `Artifact`、审批或回执** | 同 `Session` 双 `Proc` 并发写 Artifact 后单个 `Builtin` 执行 Rewind |
| `siphon-sandbox`：`process/{macos,linux,unix,pty}.rs` | 开源 `octoii-term`（`octoii-term-holder`） | 保留 `TIOCPTYGNAME`/`TIOCGPTPEER`、`CLOEXEC` 清理、XNU `release_pty_exit` 与 `ProcessIdentity`；明确区分非子进程组平台差异（Linux `pidfd` vs macOS `Unsupported`） | XNU 强退不卡死、PID 回绕防误杀、FD 泄漏检查 |
| `siphon-sandbox`：Seatbelt / Landlock / Seccomp + `PathPolicy` | `octoii-sandbox`（经 `pre_exec` 钩子交由最终 `fork/exec` 方） | PTY 分支在同一 `pre_exec` 原子序列内执行 **`verified cwd FD → setsid/ctty → isolation.apply()`**，非 PTY 批命令分支执行 **`verified cwd FD → setpgid → isolation.apply()`**；无法落实所请求的隔离策略时拒绝启动 | symlink/TOCTOU 逃逸拦截、`DYLD_*` 清理、未落实隔离拒启 |
| `siphon-sandbox`：`remote.rs` + `managed.rs` + `output.rs` | Octoii `octoii/exec/v1` | 执行宿主先持久预留 `dispatch_id` 再启动进程（拒绝同 ID 异摘要，旧代次存在未决 `Running/Orphaned/Interrupted` 时围栏新代次）；保留非 PTY 命令输出捕获与截断水位、`action_digest` 服务端重算与 journal 写失败确定性清理 | journal 写失败清理、跨 `fencing_epoch` 未决围栏、断连重连按原 `dispatch_id` 对账、防调包拒绝 |

---

## 3. `siphon-db` 核心自动化原语与完整正确性契约

### 3.1 `StagedBlob` → `BlobRef` 两阶段 GC 根保全

彻底废弃“先独立 `put_blob` 再裸写业务字节”的漏 pin 路径，改为引擎内可枚举的两阶段所有权与边集合管理：
1. **暂存态（`BlobStaging::stage_blob`）**：返回 `StagedBlob`（持有本机内存活 GC pin；注意：本机内存 pin 对离线远端 Blind Hub 不可见，只有随 `commit` 发布后才进入 Hub GC 根）。调用方通过 `staged.blob_ref()` 读取**不透明能力句柄 `BlobRef`**（内部完整承载底层 64B 解密能力 + `key_epoch` + `size`，跨设备与密钥轮换零信息丢失）；未提交而取消时 `StagedBlob::drop` 自动释放本机 pin。
2. **原子转正与既有引用续链（`VolumeWriter::commit` / `InboxStore::enqueue`）**：
   - `WriteOp::Put { key, value, blobs: Vec<BlobAttach> }` 同时支持新转正的 `BlobAttach::Staged(StagedBlob)` 与从已验证 `ReadView` 续链的 `BlobAttach::Existing(BlobRef)`；
   - **覆盖行定义完整边集合**：覆盖某键时，引擎将 `blobs` 视为该行的新完整 `BlobRef` 边集合（例如更新 Artifact 标题但保留旧附件，只需传入 `Existing(old_ref)` 即可保边）；`WriteOp::Delete { key }` 同步解除该行登记的 `BlobRef` 边；
   - **归档与确认自动转移边**：冷归档 CAS 封存并删除热行时，引擎同步将段内事件引用的附件 `BlobRef` 边原子转移到归档段根；`AckInboxHead` 原子转移所需 detached 附件 `BlobRef` 边。
3. **完备的 GC 根集合**：全盘 `GcCoordinator` 与盲中继 `BinaryFuse` 必须联合保护 5 类根——① 全部活跃卷主头可达的 Prolly 节点与行级登记 `BlobRef`、② 活跃冷归档段及其转移保留的段内附件 `BlobRef`、③ 未确认 detached `Inbox` 分支声明的 `BlobRef`、④ 本机内存存活的 `StagedBlob` 与 `ReadView` 快照 pin（仅限本机 GC 可见）、⑤ 进行中的同步传输与 `Backup` 导出 pin。

### 3.2 通用脱机入站提案箱（`siphon-db::inbox`）

- **无写租约的授权只读合并与 detached 通知**：不持有 `LeaseGuard` 的离线端（如 iOS）既可通过 `InboxStore::enqueue` 追加提案，也可通过 **`ReadView::read_inbox_pending`** 在无写锁状态下读取本卷已授权的待处理 `Inbox` 分支，并由 `watch_prefixes` 同时覆盖 detached 分支更新通知与已消费水位，供 UI 与权威主流合并展示（显式标为**「待主控处理」**）。
- **有界整头校验与 `AckInboxHead` 原子收敛**：
  - 沿用 Siphon `inbox.rs` 的有界整头模型，主控端调用 `InboxStore::peek_heads(lease, max_heads)` 按写入者分支头一次读齐完整批次 `InboxHeadBatch { writer, head_hash, batch_digest, entries }`，完成防篡改/同 ID 异载荷冲突校验后，在同一笔 Fenced CAS 中落盘各条目处理结果 + 幂等 `seen_key` + **`WriteOp::AckInboxHead { writer, head_hash, batch_digest }`**，同时转移所需 detached `BlobRef` 边；
  - **四态分开投影与单条容错**：`Acked` / `Expired` / `Rejected` / `Executed` 分开投影；单条已过期条目记录 `Expired` 结果（保持用户原意可查），绝不阻塞同批其余合法条目继续收敛。
- **受控离线重基（遇 `GcPublicationFenced { cutoff_ms }`）**：
  - 重基**只重签存储层的 detached 提案包装**，原样保留内嵌的原始业务签名、目标坐标、`base_cursor` 与 `expires_ms`；
  - 严格执行可信时钟检查：若 `trusted_now <= cutoff_ms` 明确返回 `StoreError::GcPublicationFenced { cutoff_ms }` 而非强行伪造时间戳；设备已撤权返回 `Unauthorized`，业务动作已过 `expires_ms` 返回 `Expired`。

### 3.3 内置自动热转冷归档（`siphon-db::archive` + `siphon-node` P2）

- **定长二进制流前缀 + 严格连续序号 + 双预算封存**：
  - 通过 `VolumeSpec::ArchivePolicy { prefix, stream_prefix_len, hot_tail_keys, segment_keys, segment_max_bytes }` 声明（如 `prefix = b"log/"`, `stream_prefix_len = 16` 精确切分 16B 二进制 `ProcId`，后缀为严格连续递增的 `seq_be64`）；
  - 封存同时受**条数上限（默认参数 `1024`）**与**字节上限（`segment_max_bytes`）**双重约束，封存前验证整数序号区间连续覆盖（对齐 Siphon `archive.rs`）并原子转移段内事件引用的 `BlobRef` 边，热尾默认保留 `hot_tail_keys = 512`。
- **强不变量与无幻影删除**：
  - 仅允许用于严格连续 `AppendOnly` 前缀；CAS 写入时复核归档水位，尝试修改/删除已归档键立即返回 `StoreError::ArchivedKeyImmutable`；
  - P2 后台搬移热键进不可变冷段属于物理存储重排，**绝不向 `WatchStream` 发射逻辑 `Delete` 事件**；
  - **P2 最低进展与磁盘压力策略**：当某卷持续存在前台 P0 高频写入导致 P2 连续让步时，按磁盘水位/滞后阈值触发短暂 P0 节流或微批封存，确保冷归档永不饿死。
- **全异步 `ReadView` 透明读与离线部分返回**：
  - `ReadView::get` / `scan_prefix` / `scan_range` 全部异步化，默认 `ScanOrder::Desc`；在**单流、命中热尾且底层具备逆向定位能力**的常见首屏查询下实现 `O(limit)` 读取；
  - 翻页跨过归档水位若遇离线缺失冷段，返回 `ScanPage { entries: 已读热前缀, next_cursor, cold_gap: Some(blob_ref) }`，允许 UI 立即呈现已读部分并提示联网补拉。

### 3.4 `tombstone_volume` 与独立跨卷离线 `Backup` 协议

- **`tombstone_volume(volume)`**：
  - 由于本地 `PackStore` 的多个 `Volume` 共用物理 pack segment，且活跃快照、detached 分支与同步 pin 可能仍引用旧块，前台 `tombstone_volume` 的完成条件严格定义为：**原子提交卷墓碑、撤销新读写访问、阻止旧同步端复活该卷**；
  - 底层共享段中的不可达密文块由后续全盘 `GcCoordinator` 在安全 `GcEpoch` 下异步压缩回收。
- **独立跨卷离线全密文 `Backup` / `Restore` 协议**：
  - 与 `siphon_hub::recovery`（Hub 认证拒绝原因编解码）彻底区分；
  - **`export_backup`**：固定跨卷 `BackupManifest`（包含各卷签名头、引用根集合、导出时刻的 `DeviceRoster` 与撤权水位、缺失冷段策略：`RequireComplete` 或显式记录 `incomplete_cold_segments`），在导出期间 pin 住全部所需块；导出包全密文且不含明文根密钥，新设备恢复历史密钥需具备受信任主密钥恢复材料或已授权设备移交；
  - **`restore_backup`**：备份本身仅能证明**导出时刻**的撤权状态。恢复先在**隔离暂存目录**验证签名与 Merkle 完整性，再向独立可信水位或在线权威核验最新撤权状态与防回滚水位；**若离线无法联系权威核验最新撤权状态，仅允许隔离只读恢复，待完成联网重授权后才启用写者**，严禁复活在备份完成后被撤权的设备、旧租约或旧执行许可。

### 3.5 默认参数与运行策略总表

调用方按 `TargetProfile::{Desktop, Mobile, CloudNode}` 装配默认策略（下表数值为**默认参数**，具体吞吐/延迟由目标硬件基准门禁实测验证）：

| 机制维度 | 默认参数 / 行为 | 说明 |
| --- | --- | --- |
| **扫描顺序** | `ScanOrder::default() = Desc` | 单流命中热尾逆向读取不误触冷归档段 |
| **自动冷归档** | `hot_tail_keys = 512`、`segment_keys = 1024` + `segment_max_bytes` | 定长二进制 `stream_prefix_len`，P2 含最低进展与磁盘压力保护 |
| **多卷托管** | `Cold ↔ Warm ↔ Active`（64B 元数据）+ 3 级 MLFQ | `P0` 交互/租约 > `P1` 定时/回执 > `P2` 归档/同步/GC；同 tick 写 Group Commit |
| **大值与写前校验** | TOAST/BlobDB 透明溢出 + `DbLimits` 写前 Fail-Fast | 杜绝超大值在 Prolly `rollup` 时砖卷 |
| **在线与盲中继 GC** | `siphon-node` P2 自动触发 + 5 类完备根集合 | 保护 `StagedBlob`、已登记 `BlobRef`、冷段、detached `Inbox` 与活跃 `ReadView` |
| **同步与传输** | 持久双向增量 `SyncSession` + 控制/批量双车道 + Watch 合批（默认 `30–60 ms`） | `Desktop`：`PackStore` + LZ4；`Mobile`：紧凑内存 + 弱网切换；`CloudNode`：`O_DIRECT`/`io_uring` + `ObjectChunkStore`/`TieredStore` |
| **错误与恢复** | M9.1 结构化错误全链路透传 + `Cursor` 连续性验证 | 严格区分 `HeadConflict` / `PreconditionFailed` / `EpochFenced(三态)` / `ResyncRequired` / `IntegrityViolation` |

---

## 4. `VolumeStore` Trait ↔ Siphon 1:1 映射表

[RFC-0001 §3.3](0001-agent-os-proc-kernel.md) 定义的通用存储 ABI 与收束后 Siphon 的精确映射如下：

| `VolumeStore` 方法 | 对应 Siphon 原语 | 关键不变量 |
| --- | --- | --- |
| `VolumeReader::open_view` | `siphon_db` 签名验证读 | 仅打开已获授权的卷信封；返回携带 `Cursor` 的全异步 `ReadView` |
| `VolumeReader::advance` | `siphon_db::snapshot_advance` | 连续可证返 `Advanced`；跨段连续性未知返 `ResyncRequired`；分叉/密钥回退返 `IntegrityViolation` |
| `VolumeReader::watch_prefixes` | 原子快照 + `VolumeWatch` / `DeltaRing` + detached 通知 | 单次调用原子返回 `(ReadView, WatchStream)`，同时覆盖 canonical 推进与 detached `Inbox` 更新 |
| `ReadView::get / scan_* / get_blob` | 异步热树 + 冷归档段 + FastCDC Blob 读 | `BlobRef` 内部携带完整 64B 能力；遇离线缺冷段返回已读前缀 + `cold_gap: Some(BlobRef)` |
| `ReadView::read_inbox_pending` | 授权只读 detached 分支读 | 无需写 Lease；供离线 iOS 合并展示未确认提案 |
| `VolumeWriter::acquire_lease / renew_lease` | `siphon_store` 签名 `Lease` + `FenceInfo` | 失效返回完整保留三态与 HLC 精度的 `EpochFenced` |
| `VolumeWriter::commit` | `siphon_db` 原子 CAS + `siphon-node` Group Commit | 原子校验绑定卷的 `Cursor`、登记 `BlobAttach`（新 `StagedBlob` + 既有 `BlobRef`）完整边集合、`ExpectAbsent`/`ExpectHash`、`AckInboxHead`（含 detached 边转移），并复核归档水位 |
| `InboxStore::enqueue` | `siphon-db::inbox::enqueue` + 受控重基 | 无需 Lease；登记 `blobs` 边；遇 Hub GC 仅重签存储包装并验 `trusted_now > cutoff_ms` |
| `InboxStore::peek_heads` | `siphon-db::inbox::peek_heads` | 按 writer 分支头一次读齐有界整头批次与 `batch_digest`，严禁半批确认 |
| `BlobStaging::stage_blob` | `siphon-db::blob::stage_blob` | 返回持有活 GC pin 的 `StagedBlob`，Drop 自动释放 |
| `VolumeAdmin::open_volume / tombstone_volume` | `siphon-node` 卷注册与墓碑提交 | `tombstone_volume` 前台立墓碑+撤权防复活，GC 异步回收共享段 |
| `VolumeAdmin::configure_sync / sync_status` | `siphon-node::SyncMux` + `siphon-sync` / `hub` / `net` | `MasterRootKey` 仅在宿主打开引擎时经安全存储注入 |
| `VolumeAdmin::run_gc` | `siphon-node::GcCoordinator` + `siphon-hub::gc` | 枚举 5 类完备 GC 根集合 |
| `VolumeAdmin::export_backup / restore_backup` | 独立跨卷 `Backup` 编排器 | 隔离恢复 + 完整性/撤权/防回滚校验后再切换，不复活旧租约 |
| `VolumeAdmin::metrics_snapshot` | `siphon-kernel::MetricsSink` 原子聚合 | 一次性拉取只读快照，零热路径回调 |

---

## 5. Octoii 产品存储适配层（`octoii-storage::OctoiiStore`）

`octoii-storage` 是领域模型与 `VolumeStore` 之间的**唯一桥梁**，负责强类型业务契约、确定性卷派生与授权边界控制：

### 5.1 确定性卷派生与授权信封隔离（全局仅 4 类卷）

| 业务卷 | `VolumeId` 派生公式（BLAKE3 前 16 字节） | `VolumePrivacy` | `MergeRule` 与打开权限边界 |
| --- | --- | --- | --- |
| **`Catalog`** | `blake3("octoii/v1/volume/catalog" \|\| authority_id)` | `Standard` | `LastWriteWins`（Workspaces、Devices、Session 摘要、`agents/*.md` 元数据、Grants、Vault 非敏感元数据） |
| **`Secrets`** | `blake3("octoii/v1/volume/secrets" \|\| authority_id)` | **`Strict`** | `Fenced`（禁压缩 + Padmé 填充）；**仅宿主安全进程持有密钥信封，桌面只读 `VolumeReader` / UI 严禁获发 `Secrets` 卷访问权，UI 只读 `Catalog` 中的获准 Vault 元数据** |
| **`Memory`** | `blake3("octoii/v1/volume/memory" \|\| authority_id)` | `Standard` | `LastWriteWins` + 乐观 `ExpectHash` |
| **`Session(id)`** | `blake3("octoii/v1/volume/session" \|\| session_id_16B)` | `Standard` | 见 5.2 节键空间表（**1 `Session` = 1 `Volume`**） |

> **四种打开权限模型（Slice 2 明确落实）**：
> 1. **Daemon 写者**：持有宿主主密钥、读写全量授权卷与 `Secrets` 消费权；
> 2. **桌面只读 Reader（UI / CLI 读侧）**：仅获签发授权卷（`Catalog` / `Memory` / 获准 `Session`）的只读卷信封，**无法解密或打开 `Secrets` 卷**；
> 3. **iOS 嵌入 Runtime**：通过 Secure Enclave / Face ID 解锁宿主身份，按需拉取活跃 `Session` 卷，离线写 `Inbox` 并通过 `ReadView::read_inbox_pending` 零写锁合并呈现；
> 4. **Blind Hub**：零明文、仅持密文块、签名头与 `BinaryFuse` 盲存储 GC 摘要。
>
> **跨 `Session` 全文搜索**：每台设备从本地已解密状态异步维护一份**本机派生只读全文索引**（不参与同步，源头排除高敏输入与 `Secrets`）。

本机桌面信封由 daemon 针对独立的 X-Wing 接收密钥签发，并绑定卷、当前 `key_epoch` 与受信 roster 检查点。SDK 只在只读 pack 观察器接受这类委托。桌面从本地卷直接合并 `Inbox`，启动时无需等待 daemon 的 IPC 连接。

只读副本拉取使用独立的 roster 设备签名和经过宿主认证的 Hub 传输。SDK 接收按 revision 连续的签名名册链，以调用方信任的最新名册 hash 为锚，并装载该接收者获准的历史 epoch 信封。历史信封用于解密保留根和旧附件，当前写权限以最新名册为准。SDK 验证并持久写入可达密文后才发布本地 ref。

daemon 对已预置名册的卷读取 `proc.v1/hub-endpoints.json`。文件由 daemon 用户持有，权限为 `0600`。配置将小写十六进制卷 ID 映射至 HTTPS Hub。配置卷的规范写入以 Hub 租约和 CAS 为准，Hub 不可达时拒绝该卷的规范写入。离线 `Inbox` 保留本地提案，恢复连接后使用 Hub 时钟验证 `trusted_now > cutoff_ms`，然后重基和发布。

### 5.2 `Session` 卷键空间规范（权威分离、二进制编码与零冗余时间线）

| 键前缀（二进制精确布局） | 合并策略 | 写入内容与不变量 |
| --- | --- | --- |
| `authority` | `Fenced` | 指定 writer 与单调 `writer_generation`（与 `LeaseGuard.epoch` 绑定，经单调 CAS 发布移交，绝不放进 LWW） |
| `meta` | `LastWriteWins` | `SessionMeta` 展示元数据：标题、`workspace_id`、worktree/host 提示、布局记忆 |
| `procs/<proc_id_16B>` | `Fenced` | `ProcRecord`（不含本机 PID / holder UDS / `provider_session_id`） |
| `log/<proc_id_16B>/<seq_be64>` | `Fenced` + `ArchivePolicy`（`stream_prefix_len = 16`） | 单 `Proc` 严格连续事件流（含 `run_id`/`entry_id`/`dispatch_id`）；定长 16B 二进制 `ProcId` 彻底避免 `/` 碰撞 |
| `approvals/req/<approval_id>` | `Fenced` | 待处理审批请求（含目标 `proc_id`/`instance_gen`/`checkout_generation`/`action_digest`/`expires_ms`） |
| `approvals/dec/<approval_id>` | `Fenced` | 唯一胜出裁决（通过 **`ExpectAbsent`** 保证唯一胜出；请求与决议分键彻底消除同键写冲突） |
| `approvals/receipt/<sender_32B><approval_id_16B>` | `Fenced` | 保存移动端签名原意和主控裁决。整头确认只产生 `Accepted`、`Expired` 或 `Rejected`。`Executed` 与 Proc 的持久完成回执在同一笔提交中写入。 |
| `dispatches/<dispatch_id>` | `Fenced` | 执行宿主持久化 journal 的投影与对账视图（实际派发预留与跨 `fencing_epoch` 围栏由执行宿主负责，证不明标 `Unknown`） |
| `outbox/<msg_id_16B>` | `Fenced` | 跨 `Session` 持久出站队列（与目标端幂等去重收敛） |
| `deliveries/<dispatch_id_16B>` | `Fenced` | 目标卷先以唯一派发 ID 记录已送达消息，源端再确认移除出站记录。送达只证明目标收到了消息。 |
| `alarms/<alarm_id_16B>` | `Fenced` | 持久定时唤醒（失租即取消本机触发） |
| `artifacts/<artifact_id>` | `Fenced` | 版本化 Artifact 清单，大载荷经 `StagedBlob` 转正或 `Existing(BlobRef)` 续链保边 |
| `views/<view_id>` | `Fenced` | 持久 `ScenePacket` / 视图状态 |
| `scratch/<key>` | `Fenced` | Session 共享草稿本（经 `ExpectHash` 乐观并发编辑） |
| `driver/<proc_id_16B>/<key>` | `Fenced` | 驱动私有耐久状态（如 `Builtin` 回滚检查点 `ckpt/<turn>` + `BlobRef`；Rewind 严格限定在此前缀内） |
| `_inbox/`（系统保留） | `Inbox` | 跨端脱机提案箱（有界整头 `AckInboxHead` 收敛 + 四态投影） |

> **跨 `Proc` 时间线（零同步冗余）**：在扁平 `Proc` 模型（`depth <= 1`）下，`Session` 卷**不双写同步态 `timeline/` 索引**；跨 `Proc` 聚合时间线在读侧对各活跃 `Proc` 的 `log/<proc_id_16B>/<seq_be64>` 热尾做轻量 k-way 归并，或写入本机派生只读索引。

### 5.3 双后端可插拔（明确验证分工）
1. **`SiphonVolumeStore`（生产后端）**：Slice 2 先直接对接固定版本的真实 Rust Siphon 完成新适配路径与双端故障验收；Slice 3 迁完最后一个旧消费者后统一切换至 `siphon-sdk` 稳定 C-ABI 对接预编译 `libsiphon`。
2. **`MemVolumeStore` / `LocalVolumeStore`（测试与单机后端）**：实现同一套 `VolumeStore` Trait，用于 `octoii-core` 单元测试、故障注入 `SimCluster` 状态机验证与未来开源单机版出口（**明确界定**：纯内存后端仅验证上层状态机，**不能替代真实 `PackStore` 崩溃一致性或 C-ABI 生命周期验证**）。

---

## 6. Siphon 稳定 C-ABI 边界与完整所有权/生命周期协议

待 Slice 2 跑通新适配路径与双端故障验证、且 Slice 3 最后一个旧消费者迁出后，正式冻结 **`siphon_abi_v1`**，通过开源 `siphon-sdk` 封装全部 `unsafe`，实现全仓零 Siphon 私有 Git 编译期依赖：

```text
Octoii 仓库（Slice 3 冻结 C-ABI 后全仓零 Siphon 私有 Git 依赖）
  octoii-storage::OctoiiStore
        │  依赖开源 `siphon-sdk`（仅拥有通用 VolumeStore/VolumeAdmin ABI 与安全封装）
        ▼  稳定 C-ABI (`siphon_abi_v1`，`siphon-sdk.lock` SHA-256 校验)
Siphon 私有仓库
  crates/siphon-ffi ──产出──▶ libsiphon.a / libsiphon.dylib / Siphon.xcframework + siphon.h
```

### 6.1 六条 FFI 所有权与生命周期红线（令 `?Send` + C 回调内存安全成立）

1. **输入借用截止点**：所有跨 FFI 传入的字节切片与结构体指针**仅在同步发起调用返回前有效**；`libsiphon` 若需异步持有，必须在返回前拷贝或接管所有权，绝不在异步回调中解引用调用方栈指针。
2. **请求 ID、一次性完成与线程交接**：
   - 每个异步操作在 `siphon-sdk` 侧分配单调 `request_id` 登记进线程安全的完成槽（`Arc<CompletionSlot>`），跨 FFI 仅传递 `(request_id, registry_ptr)`；
   - `libsiphon` 工作线程完成操作后，**严格调用一次** `extern "C" fn(request_id, status, result)`，回调内部**只向线程安全队列写入结果并触发 Waker**，由原 `?Send` 执行器唤醒 `LocalFuture`，绝不在 C 工作线程执行业务逻辑或直接释放 `!Send` 状态。
3. **取消与提交竞态（Drop-Safe）**：若调用方丢弃 `LocalFuture`，`siphon-sdk` 标记该槽已取消并可发出尽力而为的 `siphon_cancel(request_id)`；若底层提交恰好已落盘，迟到回调到达时安全释放结果载荷并丢弃，**绝不产生 UAF**，且明确取消不回滚已落盘事务。
4. **Watch 流终止（不依赖被阻塞的本地执行器）**：退订 `WatchStream` 调用 `siphon_watch_close(watch_id)`，引擎独立推进并保证发送最后一次终止标记 `WATCH_CLOSED` 后不再对该 `watch_id` 触发任何回调（关闭过程不依赖调用方本地执行器继续轮询）；`siphon-sdk` 收到 `WATCH_CLOSED` 确认点后才回收关联上下文。
5. **逻辑关闭与最终资源销毁解耦**：
   - `SiphonReadView*` / `SiphonStagedBlob*` / `SiphonBytes` / `SiphonError` 均持有引擎内部分配器与资源引用计数；引擎发起逻辑关闭或卷被 `tombstone_volume` 后，后续读返回确定错误（`EngineClosed` / `VolumeTombstoned`），绝不悬垂；
   - **`siphon_engine_close` 严格分为两层**：逻辑关闭立即拒绝新请求并等待全部在途回调与 Watch 到达静默确认点（`quiesced`）；底层引擎分配器与共享资源的最终销毁**延迟至最后一个返回对象（`SiphonBytes` / `SiphonError` / `StagedBlob` / `ReadView`）被调用方配对 `free/drop` 之后**，彻底杜绝关闭后释放对象触发 UAF。
6. **ABI 强握手与全平台交付**：导出 `siphon_abi_version() -> u32` 与 `siphon_capabilities() -> u64`（主版本不匹配 Fail-Closed）；开发期支持动态链接 `libsiphon.dylib/.so`，发布版静态链接 `libsiphon.a` / `Siphon.xcframework` 并以 `siphon-sdk.lock` 校验 SHA-256。

Proc daemon 默认从可执行文件所在目录加载 `siphon-sdk.lock`，开发和测试可以用 `OCTOII_SIPHON_LOCK` 指向可信部署目录中的锁文件。锁的两行分别为 `siphon_abi_v1` 和 `sha256 <64 位十六进制摘要>`。SDK 校验与锁同目录的 `libsiphon.dylib` 或 `libsiphon.so`，再从私有副本握手并加载。缺少锁、摘要不符或能力不足时，daemon 启动失败。

PQC-3 保留 C ABI 主版本 1，卷访问字段 `recipient_seed` 传入 32 字节 X-Wing 原始种子。SDK 对 v2 / suite 1 的 roster 按长度前缀拼接，信封以 `KeyEnvelope::ENCODED_LEN` 定长拼接。可信部署须固定支持该格式的 Siphon 产物。部署前重建旧格式的 pack，并重新签发与新 roster 绑定的材料。

Session 卷的键由 `octoii_storage::StoreKey` 编码，键前缀独立于 Rust 类型名称。

iOS 宿主在构建时校验专用 `libsiphon.a` 的 `siphon-sdk.lock`，再把校验过的归档链接到签名主可执行映像。Rust 宿主对 ABI v1 符号逐个指定链接器 `-u`，并使用 `-export_dynamic` 保留导出。SDK 只从主映像解析符号并校验 ABI 版本及能力。发布工程须对参与链接的实际归档校验摘要。

从当前 Siphon Slice 3 提交构建动态库后，可用以下命令为已审核的部署制品生成锁。把 `libsiphon.dylib` 换成目标平台实际生成的库文件名。

```sh
python3 tools/siphon_sdk_lock.py "$ARTIFACT_DIR/libsiphon.dylib" > "$ARTIFACT_DIR/siphon-sdk.lock"
OCTOII_SIPHON_LOCK="$ARTIFACT_DIR/siphon-sdk.lock" cargo test --workspace --all-features
```

---

## 7. 零历史包袱基线与分阶段验证门禁

所有协议、卷派生域与存储键全部归零至干净的 `v1` 初始化基线（`octoii/v1/volume/*`、`siphon_abi_v1`、`octoii/exec/v1`），不保留历史兼容垫片。

### Slice 2 验证门禁（新 `OctoiiStore` / `SiphonVolumeStore` 路径与实验 ABI 等价性）

1. **四步黄金故障验收序列（同时检验 `Inbox`、Lease、审批、GC 与读侧投影）**：
   - 顺序执行：**① 手机离线签批写 `Inbox` → ② 主控失租 → ③ Blind Hub 完成 GC（推进 `cutoff_ms`）→ ④ 主控与手机按相反顺序重连**；
   - 合格标准必须同时满足：**用户原意仍可查；已失效的旧授权绝不被执行；UI 绝不把待处理意图显示为已执行；同批其余未过期条目正常收敛**。
2. **存储正确性专项矩阵**：
   - **Blob 全链路 GC（含既有引用与归档内嵌附件）**：覆盖 `stage_blob`、覆盖行续链 `Existing(BlobRef)`、**归档一条含附件的事件 → 删掉最后一个热引用 → 换钥（推进 `key_epoch`）并执行 GC → 第二台设备通过冷事件读出完整附件本体**；
   - **二进制键、游标与错误透传**：两卷互换 `Cursor` 拒绝、三态 `EpochFenced`（含 `observed_epoch` 与 HLC 精度）经 SDK → IPC 往返无损、含 `0x2F ('/')` 序号与 `segment_max_bytes` 触发封存、离线跨冷段返回已读前缀 + `cold_gap`、归档搬移不发逻辑删除通知；
   - **备份与防回滚**：构造**备份完成后才撤权**的设备，验证 `restore_backup` 在离线无法核验最新撤权时仅允许隔离只读恢复，联网重授权后拒绝复活已撤权设备、旧租约与旧执行许可。
3. **双层 DST 分工**：Siphon 仓内用 `siphon-store::fault` 验证 `PackStore` 崩溃恢复、同步与盲中继 GC；Octoii 仓内用可注入故障的 `MemVolumeStore` 跑 `ProcKernel` / `Session` / 跨端 `Blocked` 的高速 `SimCluster` 仿真，并保留 `-O0` 参考路径与 `StateVerifier`。

### Slice 3 公开冻结门禁（迁完最后一个旧消费者后，冻结 `siphon_abi_v1` 前必过）

1. **全仓架构边界门禁**：最后一个旧消费者从 `siphon-durable` / `siphon-db` 迁出并删除 `siphon-durable` 后，`tools/check_layers.py` 强制验证 `octoii-core` / `octoii-client` / `octoii-ui*` / 全部开源 crate 零 Siphon 私有 Git 依赖，唯一接缝为 `VolumeStore`（`siphon-sdk`）→ `OctoiiStore`（`octoii-storage`）。
2. **C-ABI 生命周期四时序门禁**：
   - 提交已落盘但调用方 `LocalFuture` 提前被 Drop；
   - 在 `WatchStream` 回调执行期间（及本地执行器阻塞时）发起退订；
   - 引擎发起逻辑关闭时仍有存活 `ReadView` 并发发起读请求；
   - **引擎完成逻辑关闭（`quiesced`）后**，调用方再对早先持有的 `SiphonBytes` / `SiphonError` / `StagedBlob` / `ReadView` 执行最后一次 `free/drop`，验证零 UAF 与资源完全回收。
