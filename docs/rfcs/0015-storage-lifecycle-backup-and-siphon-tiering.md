# RFC-0015：存储生命周期、自动备份清理与 Siphon 分层演进

- **状态**：Draft / Approved Scope（独立演进线：Siphon 上游 `S1–S4` 可在 Siphon 仓独立前置推进；Octoii 侧 `L1–L3` 排在 RFC-0011.1 / RFC-0012 / RFC-0013 / RFC-0014 之后单独开线程落地，严格执行「零兼容、零遗留、零垫片」铁律）
- **日期**：2026-12-08
- **前置基线**：[RFC-0002](0002-siphon-slimming-and-state-store.md)（Siphon 状态存储底座）· [RFC-0011.1](0011.1-kernel-slimming-and-dewindowing.md) · [RFC-0012](0012-three-layer-extensibility-and-plugins.md)（`octoii.jsonc` · Durable `CodeModeJournal` · `Trigger`）· [RFC-0013](0013-multi-agent-orchestration-and-mailbox.md)（`Mailbox`）· [RFC-0014](0014-synced-home-and-userland-memory.md)（`Synced Home` · `session.search`）
- **关联上游仓**：`/Users/devxiyang/code/devxiyang/siphon`（审计基线 `920837f`）

---

## 0. 铁律与产品定位：本地有界、导出开放、云端无感卸载

Octoii 面向 24×7 Linux VPS、Mac 桌面端与存储受限的 iOS 移动端。如果不对存储增长建立端到端硬边界，长期运行必然出现热表膨胀、大 Blob 堆积、8 MiB PTY 恢复带泄漏与移动端冷启动崩溃。

同时，历史对话的自动清理天然形成清晰的「开源本地版 vs 商业化云端服务」分层：
- **开源本地版（免费 · 零锁死）**：全自动瞬态清理 + 过程产物配额 + 默认 **30 天**（可配置）历史对话自动清理 + 开放 **`BackupSink`** 导出接口（加密 Siphon 归档包 / 纯 Markdown+Artifact 目录 / 自托管 S3）；
- **商业化云端版（Octoii Cloud · E2EE Blind Archive）**：复用完全一致的 `BackupSink` 与 Siphon `TieredStore` 底座，实现 **Agent-OS 版「优化存储空间」**——超期历史与冷段自动 E2EE 卸载到云端冷存，本地仅留热尾与轻量索引，查阅历史时透明按需拉回。

**严格执行以下三条铁律：**

1. **零兼容、零遗留、零垫片**：直接接通 `octoii-storage` 已暴露的 Siphon 原语（`archive_stream` / `run_gc` / `tombstone_volume` / `metrics_snapshot`）并补齐 Siphon 上游 4 项最小缺口（§4），严禁在 Octoii 侧另建 SQLite / 旁路缓存库来绕过 Siphon 压缩问题；变更持久化记录（如 `ArtifactRetention`）时严格递增记录版本，不做隐式旧版回退。
2. **Backup-Before-Purge 硬护栏（零静默丢失）**：只要用户启用了任意 `BackupSink`（本地导出、自托管 S3 或 Octoii Cloud），任何历史对话裁剪或卷销毁都必须满足「**先完成导出/上传并校验回执 → 再执行本地清理/驱逐**」；备份失败时暂停该批次清理并输出告警，绝不静默丢数据。
3. **零商业锁死**：开源版与商业版共享同一加密包格式、同一 `BackupSink` 抽象与同一 `cold_gap` 按需拉取协议；用户随时可通过 `octoii backup export` 将全量历史以标准加密包或纯 Markdown 导出带走。

---

## 1. 数据生命周期四分层与默认保留策略

所有保留天数、配额与行为均可在 `octoii.jsonc` 的 `storage` 段覆盖；零配置开箱即具备完整防膨胀保护。

| 分层 | 数据范围 | 默认策略（可配置） | 物理回收机制 |
| --- | --- | --- | --- |
| **Tier 0 · 瞬态执行态** | `CodeModeJournal`（RFC-0012 E3）、本地 `bindings/*.bin`（含 8 MiB PTY 恢复带）、`Dispatch`、`Outbox*`、`Delivery`/`ReadyDelivery`、`Alarm`、终态 `Approval`、已消费 `Mailbox`、`ScheduleDelivery` | • `CodeModeJournal` 与已退出 Proc 的 `bindings/*.bin`：**终态立即删除**（0 滞留）<br>• 其余终态控制面记录：保留 **7 天**（排障/幂等窗口）后自动批量扫除 | 直接删键/删本地文件 → 随 `run_gc` 回收 |
| **Tier 1 · 过程性 `Artifact`** | 截图、大工具输出、构建日志、临时 diff、用户上传/收藏交付物 | 引入 `ArtifactRetention::{Ephemeral, Pinned}`：<br>• `Ephemeral`（默认）：**30 天 TTL + 全局 2 GiB / 单 Session 256 MiB LRU**<br>• `Pinned`（用户上传/收藏/显式固定）：**永不自动清理** | 超限前若开备份则先备份/卸载；本地删引用并留摘要/已清理标记 → `run_gc` 回收物理 Blob |
| **Tier 2 · 高频 `Trigger` 巡检** | Cron / 巡检 `Trigger` 产出的运行记录与过程产物 | 按 `Trigger` 独立滚动窗口：<br>• 成功运行默认保留最近 **100 次**<br>• 失败/告警运行默认保留最近 **50 次**（或 **30 天**，取宽松者） | 超出窗口自动滚动清理对应运行记录与临时产物，避免 24×7 巡检撑爆日常卷 |
| **Tier 3 · 历史对话流与 `Session`** | `log/<proc>/<seq>` 对话流与普通 Session 卷 | • **热→冷分层**：单 Proc 流超 `1024` 行自动 `archive_stream`；连续 **7 天**无活跃且无运行中 Proc / 启用 Trigger 自动标记 `Archived`<br>• **本地自动清理 / 云端卸载**：默认 **30 天**（`session_retention_days: 30`，可设为任意正整数或 `"never"`）；显式 `Pinned` 的 Session 豁免自动清理 | • 未开备份：长会话按 `prune_archive_before` 滚动裁剪超期冷段；超期已归档 Session 移出目录并 `tombstone_volume`<br>• 开本地/S3 备份：先导出校验再清理<br>• 开云端卸载：确认冷段已 E2EE 落云后仅执行 `evict_cold_blobs` |

### 不参与 30 天过期的常驻资产
- **`Synced Home`（`~/.octoii/home/`，`files/v1/*`）**：个人 Markdown 记忆、Skills、Agents 与共享配置（已由 RFC-0014 施加 256 KiB/文件、32 MiB 总配额硬边界）；
- **`Secrets` 卷**：密钥与凭据；
- **用户 `Pinned` 的 Session 与 `Pinned` Artifact**：除非用户显式取消固定或手动 `delete`，永不自动清理。

---

## 2. 声明式配置、开放 `BackupSink` 与 CLI 入口

### 2.1 `octoii.jsonc` `storage` 配置 Schema（全部可选，内置安全默认值）

```jsonc
{
  "storage": {
    "session_retention_days": 30,                  // 默认 30 天；支持正整数或 "never"
    "session_archive_after_days": 7,               // 不活跃自动转 Archived 天数
    "transient_retention_days": 7,                 // 终态控制面记录保留天数
    "ephemeral_artifact_days": 30,                 // Ephemeral Artifact TTL
    "ephemeral_artifact_max_bytes": "2GiB",        // 全局 Ephemeral Artifact 配额
    "ephemeral_artifact_per_session_max_bytes": "256MiB",
    "trigger_keep_success_runs": 100,              // 单 Trigger 成功历史滚动窗口
    "trigger_keep_failed_runs": 50,                // 单 Trigger 失败历史滚动窗口
    "sync_mode": "hot_only",                       // 移动端/轻量端默认 "hot_only"；全量归档节点可设 "full"
    "backup": {
      "mode": "none",                              // "none" | "export_before_purge" | "cloud_offload"
      "sink": "local_dir",                         // "local_dir" | "s3" | "octoii_cloud"
      "format": "siphon_encrypted",                // "siphon_encrypted" | "markdown_bundle"
      "destination": "~/.octoii/backups"           // local_dir 路径或 s3://bucket/prefix
    }
  }
}
```

### 2.2 开放 `BackupSink` 抽象（开源与商业共享同一口子）

在 `crates/octoii-daemon/src/storage/backup.rs` 定义极简统一接口：

```rust
pub struct BackupReceipt {
    pub backup_id: String,
    pub session_id: SessionId,
    pub format: BackupFormat,         // SiphonEncrypted | MarkdownBundle | CloudOffload
    pub blake3: [u8; 32],             // 导出包校验摘要或云端已持久 head/segment 摘要
    pub byte_len: u64,
    pub verified_at_ms: u64,
}

#[async_trait]
pub trait BackupSink: Send + Sync {
    async fn backup_session(&self, target: BackupTarget) -> Result<BackupReceipt, StoreError>;
    async fn verify(&self, receipt: &BackupReceipt) -> Result<(), StoreError>;
}
```

三种内置实现：
1. **`LocalDirSink`（开源免费）**：
   - `siphon_encrypted`：直接调用 Siphon 已有的 `siphon_volume_export_backup` 输出单文件端到端加密包（可随时通过 `restore_backup` 完整还原）；
   - `markdown_bundle`：导出人类可直接阅读/检索的 `session.md + metadata.json + artifacts/` 目录包。
2. **`S3CompatibleSink`（开源自托管）**：将 `LocalDirSink` 产出的加密包原子上传至用户自带的 S3 / Cloudflare R2 / MinIO，校验 ETag / BLAKE3 后返回 `BackupReceipt`。
3. **`OctoiiCloudOffloadSink`（商业化云端自动备份与卸载服务）**：
   - 复用 Siphon Blind Hub + `TieredStore<L1, ObjectChunkStore>`（S3/R2 冷存）；
   - 核验目标 Session 的冷归档段与大 Blob 已在云端 E2EE 持久落盘后，返回 `CloudOffload` 回执，随后本地仅调用 `evict_cold_blobs` 释放磁盘空间，**不销毁云端真源**；
   - 客户端（Mac / VPS / iOS）打开超期历史时，利用 `ScanPage.cold_gap` → `siphon_volume_fetch_blob` 透明按需拉回本地缓存，实现「本地永不膨胀 + 历史永不丢失 + 移动端秒级同步」。

### 2.3 CLI & RPC 可观测与运维入口

- `octoii storage status [--json]`：聚合 `metrics_snapshot()` 与本机目录统计（Catalog / Secrets / 活跃 Session / 归档 Session / Blob 总量 / `bindings/*.bin` / Worktrees），清晰列出可回收空间与备份状态；
- `octoii storage gc [--force]`：手工触发一轮完整维护（流归档 + 瞬态扫除 + 超期处理 + `run_gc` + 活跃段压缩）；
- `octoii backup export [--session <id> | --all] [--format siphon|markdown] --out <path>` 与 `octoii backup restore <path>`；
- `octoii session pin / unpin / archive / delete <id>`：补齐用户对单个 Session 的显式生命周期控制。

---

## 3. Octoii Daemon 维护管线与索引内存封顶

### 3.1 接通既有 Siphon 原语的预算化维护循环

当前 `crates/octoii-storage/src/octoii_store.rs` 与 `siphon-sdk` 已提供 `archive_stream`、`run_gc`、`tombstone_volume`、`metrics_snapshot`，但 `octoii-daemon` 生产路径调用次数均为 0。本 RFC 将其统一收口进 `crates/octoii-daemon/src/maintenance.rs` 的低频预算化状态机（单次 tick 设时间/条数硬预算，绝不阻塞交互式 RPC）：

1. **写路径即时清理（零延迟）**：
   - `CodeModeJournal`（RFC-0012 E3）：终态结果写入 `ProcEntry` 并落盘后，立即删除对应 Journal 键；
   - 本地 `bindings/*.bin`（含 8 MiB PTY 恢复带）：Proc 终态并完成最终输出结算后，立即删除本地恢复带文件（daemon 启动恢复期同步清扫孤儿 `.bin`）。
2. **周期维护 Tick（默认每 10 分钟，单次预算 ≤ 200ms CPU / 最多处理 1 条归档流）**：
   - **Step A · 瞬态扫除**：批量删除终态超过 `transient_retention_days`（默认 7 天）的 `Dispatch` / `Outbox*` / `Delivery` / `ReadyDelivery` / `Alarm` / 终态 `Approval` / 已消费 `Mailbox` / `ScheduleDelivery`；
   - **Step B · Trigger 滚动窗口**：按每个 `Trigger` 裁剪超出 `trigger_keep_success_runs`（100）/ `trigger_keep_failed_runs`（50）的历史记录与临时产物；
   - **Step C · 热流冷归档**：对超过 `hot_tail_keys = 1024` 的 `log/<proc>/<seq>` 调用 `archive_stream`，将活跃热表体积锁死在 O(1)；
   - **Step D · Artifact 配额与 TTL 淘汰**：按 `Ephemeral` 30 天 TTL 与全局 2 GiB / 单 Session 256 MiB LRU 选出待淘汰项；若启用 `BackupSink` 则先备份/卸载并验回执，再删索引引用（对话流保留摘要 + `ArtifactStatus::Purged | Offloaded`）；
   - **Step E · Session 7d 归档与 30d 清理/卸载**：
     - 连续 7 天无活跃且无运行中 Proc / 启用 Trigger 的非 `Pinned` Session 标记 `Archived`（全量归档 log + 清瞬态键）；
     - 超过 `session_retention_days`（默认 30 天，非 `"never"` 且非 `Pinned`）的归档 Session（以及超期长会话的早期冷段）：按 `backup.mode` 严格执行「先备份/云端卸载验证 → 再 `prune_archive_before` / `tombstone_volume` / `evict_cold_blobs`」；
   - **Step F · 物理回收**：触发 `VolumeAdmin::run_gc`（必要时结合 S1 `seal_active` / `force_compact`）与 Blind Hub `prepare_hub_gc`。

### 3.2 全文检索索引内存封顶（衔接 RFC-0014 `session.search`）

- `crates/octoii-daemon/src/hub/search.rs` 的 `EntryIndex` 仅常驻 **活跃 / 未归档 Session**（默认近 7–30 天内热数据），彻底阻断 daemon RSS 随历史线性增长；
- Session 转入 `Archived` 或被卸载后立即移出常驻内存索引；用户显式指定搜索冷归档时按需流式扫描本地冷段，或在开启云端/外置 MCP 检索时走按需检索。

---

## 4. Siphon 上游能力规格清单（`/Users/devxiyang/code/devxiyang/siphon`，基线 `920837f`）

基于对 Siphon 源码的实际审计：Siphon 已内置 `export_backup`/`restore_backup`（C ABI v1 含 `ColdSegmentPolicy`）、Blind Hub GC、`TieredStore<L1, L2>` + `ObjectChunkStore`（S3/R2 冷分层）以及读侧 `ScanPage.cold_gap: Option<BlobRef>`。

但要让「自动清理真正释放磁盘、长会话按 30 天滚动裁剪、iOS/轻量端永不膨胀」闭环，Siphon 上游需补齐以下 **4 项精准缺口（S1–S4）**：

### S1 · 可配置压缩策略与活跃段强制回收（解决「删了但磁盘 0 回收」）
- **现状根因**：
  - `crates/siphon-store/src/pack_config.rs` 中 `PackStoreConfig::DEFAULT` 硬编码 `segment_target_bytes = 64 MiB`（Hub 256 MiB）、`gc_live_ratio = 0.5`，且未通过 engine open options 透出；
  - `run_gc` 仅压缩已封口（sealed）段且无 `force_seal` / `force_compact`，导致 <64 MiB 本地卷（或 <256 MiB Hub 卷）即使 100% 删除或 `tombstone_volume`，物理磁盘回收为 **0 字节**；
  - `crates/siphon-ffi/src/volume/admin.rs` 的 `siphon_volume_gc` 对已 tombstone 卷仍强校验历史 Admin writer；
  - `crates/siphon-hub/src/server.rs` 每次写入调用 `invalidate_gc()`，持续写入下会把 `crates/siphon-hub/src/gc.rs` 的 60s `grace_ms` 清扫周期反复打断导致 Hub GC 饿死。
- **上游改动要求**：
  1. C ABI / engine open 透出 `PackStoreConfig`（支持配置 `segment_target_bytes` 与 `gc_live_ratio`）；
  2. 为 `siphon_volume_gc` 增加 `flags`（支持 `SEAL_ACTIVE` / `FORCE_COMPACT`），让小体积卷在清理/tombstone 后能立即回收物理字节；
  3. 修复 `siphon_volume_gc` 对已 tombstone 卷的 Admin writer 校验陷阱；
  4. 修复 Hub GC 饿死：将全量 `invalidate_gc()` 改为按 mark epoch / watermark 渐进收敛，允许并发新写入而不重置正在排队的清扫宽限期。

### S2 · 冷归档段前向裁剪（`prune_archive_before`，解决长会话历史不可裁剪）
- **现状根因**：`crates/siphon-db/src/lib.rs` 与 `crates/siphon-ffi/src/volume/writer.rs` 对归档前缀强制 `ArchivedKeyImmutable` 且要求从 `seq = 1` 连续，当前长寿命 Session 无法只删 30 天前的冷段（只能整卷 `tombstone_volume`）。
- **上游改动要求**：
  1. 在归档元数据中引入可单调推进的 `archive_floor`（逻辑键下界）；
  2. 提供管理接口 `siphon_volume_prune_archive_before(volume, prefix, floor_key)`：原子丢弃完全早于 `floor_key` 的冷归档段引用，保留 `floor_key` 之后冷段与热尾的连续性，使被丢弃冷段在下一次 `run_gc` 中物理回收。

### S3 · 部分同步（`HotOnly`）+ 按需水合（`fetch_blob`）+ 本地驱逐（`evict_cold`）+ Hub `TieredStore`
- **现状根因**：
  - 当前 `replica_pull` 与 P2P 同步 100% Eager，会把全量冷段和大 Blob 全部拉入 iOS / 轻量端；
  - 本地 `SiphonReadView` 只读本地 pack，遇到 `ScanPage.cold_gap` 无按需拉取接口；
  - `crates/siphon-db/src/history.rs` 本地 GC 标记阶段默认 `MissingBlob::Reject`，若本地驱逐了已上传云端的冷段会导致 GC 报错；
  - `crates/siphon-store/src/tiered.rs`（`TieredStore<L1, L2>`）与 `object.rs`（`ObjectChunkStore`）已写好，但尚未装配进 `siphon-hub-service`。
- **上游改动要求**：
  1. 同步策略支持 `SyncPolicy::{Full, HotOnly { max_inline_blob_bytes }}`（iOS 默认 `HotOnly`，跳过历史冷段与超阈值大 Blob）；
  2. C ABI 新增 `siphon_volume_fetch_blob(volume, blob_ref)`：按 `cold_gap` 或未水合 BlobRef 从 Hub/Peer 透明拉取并验证加密完整性后写入本地 L1 缓存；
  3. C ABI 新增 `siphon_volume_evict_cold(volume, policy)`：仅驱逐已确认远端 Hub 持有的冷段与冷 Blob；
  4. 本地 GC 标记阶段支持允许已卸载冷引用缺失（对齐 `MissingBlob::Archive` 语义），同时严守活跃热树完整性；
  5. 将 `TieredStore<L1, ObjectChunkStore<B>>` 正式接入 `siphon-hub-service`，支持配置 S3/R2 冷分层。

### S4 · 大 Blob 流式分片读 C ABI
- **现状根因**：`crates/siphon-ffi/src/volume.rs` 的 `siphon_read_view_blob` 一次性分配整块内存读取（最高 128 MiB），而底层 `crates/siphon-db/src/blob.rs` 已有 `read_blob_ref(snapshot, blob_ref, offset, len)`。
- **上游改动要求**：透出 `siphon_read_view_blob_range(view, blob_ref, offset, len)`，让 CLI / Daemon / iOS 按块流式导出与读取大产物，彻底消除大文件 OOM 风险。

---

## 5. 分阶段实施路线与验收门禁（S1–S4 → L1–L3）

本 RFC 不打断当前主线（RFC-0011.1 → RFC-0012 → RFC-0013 → RFC-0014），分两条清晰轨道按序落地：

### 轨道 A · Siphon 上游仓（可独立并行前置）
- **Phase S1**：可配置 `PackStoreConfig`、`SEAL_ACTIVE`/`FORCE_COMPACT`、tombstone 卷 GC 修复与 Hub GC 防饿死；验收：10 MiB 小卷删空/tombstone 后物理目录字节数下降 > 90%，持续并发写入下 Hub GC 仍稳定推进。
- **Phase S2**：`archive_floor` + `prune_archive_before`；验收：单流写入 5,000 条并归档多段后，裁剪前 3,000 条并 GC，剩余 2,000 条精确可读且物理空间释放。
- **Phase S3**：`SyncPolicy::HotOnly`、`fetch_blob`、`evict_cold`、卸载态本地 GC 与 `siphon-hub-service` `TieredStore` 装配；验收：模拟 iOS 客户端 `HotOnly` 同步仅占热尾空间，触发 `cold_gap` 后透明按需水合，本地驱逐后 `run_gc` 绿通。
- **Phase S4**：`siphon_read_view_blob_range`；验收：流式读取 64 MiB Blob 峰值 RSS < 4 MiB。

### 轨道 B · Octoii 主仓（独立线程，排在 RFC-0014 之后）
- **Phase L1（止血闭环，前置 S1）**：
  - 接入 `octoii.jsonc` `storage` 配置（默认 30 天可配）；
  - 接通 `archive_stream`、`run_gc`、`tombstone_volume`、`metrics_snapshot` 到 `maintenance.rs`；
  - 落地 Tier 0 终态即清（`CodeModeJournal` / `bindings/*.bin`）+ 7d 瞬态扫除、Tier 1 `ArtifactRetention::{Ephemeral, Pinned}`（升记录版本、零旧版 fallback）、Tier 2 Trigger 滚动窗口；
  - 新增 `octoii storage status` / `octoii storage gc` 与 `octoii session pin/unpin/archive/delete`。
- **Phase L2（开放备份与 30 天自动清理，前置 S2）**：
  - 落地 `BackupSink` Trait、`LocalDirSink`（`siphon_encrypted` + `markdown_bundle`）、`S3CompatibleSink` 与 `octoii backup export/restore`；
  - 落地 7d 自动归档 + 30d Backup-Before-Purge / `prune_archive_before` 状态机（备份失败即停删并告警）；
  - 落地 `EntryIndex` 仅常驻热 Session 的 RSS 封顶。
- **Phase L3（商业化云端自动卸载与移动端轻量化，前置 S3 + S4）**：
  - 落地 `OctoiiCloudOffloadSink`、`HotOnly` 默认同步策略、`cold_gap` → `fetch_blob` 透明水合与流式 Blob 读取；
  - 验收：24×7 VPS 90 天加速模拟压测下本地磁盘与 RSS 收敛有界；模拟 iOS 端冷启动拉取体积保持在热尾量级，回看 60 天前会话可透明拉回完整上下文与产物。
