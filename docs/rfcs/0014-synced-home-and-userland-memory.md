# RFC-0014：Synced Home 通用同步目录、会话回查与用户态记忆体系

- **状态**：Approved（排在 RFC-0011.1 / RFC-0012 / RFC-0013 之后按 Phase M1–M3 落地，严格执行「零兼容、零遗留、零垫片」铁律）
- **日期**：2026-12-08
- **前置基线**：[RFC-0011.1](0011.1-kernel-slimming-and-dewindowing.md)（`S-05` 已物理拔除旧内核 `memory` CRUD）· [RFC-0012](0012-three-layer-extensibility-and-plugins.md)（`Skill` · `ToolRegistry` · `Trigger`）· [RFC-0013](0013-multi-agent-orchestration-and-mailbox.md)（`Proc` 树）
- **取代范围**：彻底取代 [RFC-0008](0008-memory-mesh-mobile-and-extensibility.md) 中的内核专用 `memory` 实体、权限与归档协议
- **关联文档**：[ARCHITECTURE.md](../ARCHITECTURE.md) · [RFC-0002](0002-siphon-slimming-and-state-store.md) · [RFC-0011.1](0011.1-kernel-slimming-and-dewindowing.md) · [RFC-0012](0012-three-layer-extensibility-and-plugins.md) · [RFC-0013](0013-multi-agent-orchestration-and-mailbox.md)

---

## 0. 铁律：零兼容、零遗留、零垫片

Octoii 的核心差异化卖点是 **Mac / iOS ↔ 24×7 Linux VPS 的端到端加密（Siphon + Peer Mesh）无缝协同**，同时严守「**OS 只提供通用文件与检索原语，记忆策略 100% 活在用户态**」的第一性原理。

**严格执行以下三条铁律（重复强调三遍，不得打任何折扣）：**

1. **零兼容、零遗留、零垫片**：严禁在 `octoii-core` / `octoii-protocol` / `octoii-daemon` 中重新引入任何 `memory` 专用实体、`Capability::ReadMemory/WriteMemory`、`SyscallRequest::Memory`、`SettingsQuery::Memory` 或内核级 `ArchiveExpiredMemory`。
2. **零兼容、零遗留、零垫片**：OS 内核只提供通用加密小文件同步原语（`Synced Home`）与已有对话全文索引的只读工具投影（`session.search`），**零 `memory` 语义耦合**；一切记忆分层、写入纪律、整理与遗忘规则全部以用户态 Markdown `Skill` + `Trigger` 实现。
3. **零兼容、零遗留、零垫片**：Markdown 文本文件永远是个人长期记忆的唯一真源（Source of Truth）；未来可选的本地 FTS5 / 向量 / 图谱检索一律作为外置 MCP Server 接入（同 `octoii-browser` 路线），其索引必须可随时删除并从 Markdown 完整重建，绝不引入不透明内核记忆库。

---

## 1. 三分架构：各司其职，零重复搬运

```text
┌────────────────────────────────────────────────────────────────────────────┐
│                        用户态记忆闭环（零内核业务代码）                       │
│  • 启动上下文注入：~/.octoii/home/memory/MEMORY.md（纯索引，≤ 150 行）        │
│  • 内置 memory Skill（Markdown）：约定记什么、绝不记什么、写 daily/topics     │
│  • 默认 Auto-Dream Trigger（RFC-0012）：定时/空闲起轻量 Proc 合并整理防腐     │
└───────────────────────────────┬──────────────────────┬─────────────────────┘
                                │ 读写纯文本文件         │ 回查原始对话
                                ▼                      ▼
┌──────────────────────────────────────────┐  ┌──────────────────────────────┐
│ OS 原语 1：Synced Home（通用加密同步目录） │  │ OS 原语 2：session.search    │
│ ~/.octoii/home/ ↔ Siphon `files/v1/*`    │  │ 复用 hub/search.rs EntryIndex│
│ • memory/   (跨机个人记忆 Markdown)       │  │ • 补全 user + assistant 索引  │
│ • skills/   (跨机个人 Skill)              │  │ • 注册为 RFC-0012 内置只读工具 │
│ • agents/   (跨机个人 Agent Profile)      │  │ • 原始情景留日志，不抄进 MD    │
│ • octoii.jsonc (跨机共享声明式配置)       │  └──────────────────────────────┘
└──────────────────────────────────────────┘
              (仓库级项目记忆直接放 Git 仓内 AGENTS.md / .octoii/memory/)
```

| 记忆类别 | 唯一真源位置 | 跨设备同步方式 | 召回方式 |
| --- | --- | --- | --- |
| **情景记忆**（过去某次会话聊过什么、做过什么决定） | Siphon Session 原生日志 | Siphon 已自带 | 内置只读工具 `session.search`（复用 `hub/search.rs`）按需检索 |
| **个人长期记忆**（偏好、原则、踩坑、跨项目背景） | `~/.octoii/home/memory/` 纯 Markdown | **Synced Home**（Siphon E2EE） | 启动注入 `MEMORY.md` 索引 + 按需读文件 / `rg`（重度可选挂 MCP） |
| **仓库级项目记忆**（架构、构建命令、代码约定） | Git 仓内 `AGENTS.md` / `.octoii/memory/` | Git 原生 | 普通文件读写 |

---

## 2. OS 原语一：Synced Home（`~/.octoii/home/` ↔ Siphon `files/v1/*`）

直接复用已跨 Mac / iOS / Linux VPS 加密同步的 **Siphon Catalog 卷**，不新增独立同步协议或卷类型，只增加一个**完全不懂业务语义的通用小文本文件同步命名空间**（预计新增代码 ~350–450 LOC）：

### 2.1 存储契约（`octoii-storage`）
- 新增唯一通用前缀：`pub const USER_FILE_PREFIX: &[u8] = b"files/v1/";`
- Key 为规范化相对路径（UTF-8、禁止 `..`、禁止绝对路径、禁止 symlink、禁止空段与 NUL），例如 `memory/MEMORY.md`、`skills/memory.md`、`octoii.jsonc`。
- Value 为带版本信封（`RecordEnvelope`）的紧凑记录：
  ```rust
  pub struct SyncedFileRecord {
      pub content: Vec<u8>,       // 仅限 UTF-8 文本；删除时为空
      pub blake3: [u8; 32],       // 内容摘要（空文件为全零或空串摘要）
      pub rev: u64,               // 单调修订号
      pub updated_at_ms: u64,
      pub updated_by: HostId,
      pub deleted: bool,          // 软删除墓碑，防止离线节点把已删文件复活
  }
  ```

### 2.2 硬边界与冲突策略（防同步膨胀、零复杂 CRDT）
- **体积与类型硬护栏**：
  - 仅同步 UTF-8 文本文件（拒绝二进制文件与 symlink）；
  - 单文件硬上限 **256 KiB**，全目录总配额硬上限 **32 MiB**（超限本地拒绝同步并记录清晰诊断，绝不拖慢 Siphon Catalog 卷）；
  - 自动忽略临时编辑器文件（`*.swp`、`*.tmp`、`.DS_Store`、`*~`）与敏感文件模式（`.env`、`**/*.key`、`**/*.pem`）。
- **极简无 CRDT 冲突处理（LLM 语义合并）**：
  - 本地双向投影器维护每个同步文件的上次已同步摘要 `last_synced_blake3`；
  - 若远端同步来新版本而本地同时已离线改写（`local_blake3 != last_synced_blake3 && remote_blake3 != local_blake3`）：
    1. 不丢任何一方数据：以时间戳较新者落主路径，另一方落同目录冲突副本 **`<stem>.conflict-<host_short>.<ext>`**；
    2. 冲突副本无需复杂 3-way 文本合并引擎，交由用户或下一次夜间整理 `Proc` 直接语义合并后删除。
- **与 RFC-0012 装配叠加顺序**：
  - `skills/` 与 `agents/`：`~/.octoii/home/{skills,agents}/`（全设备同步）→ `~/.octoii/{skills,agents}/`（本机覆写）→ `<workspace>/.octoii/{skills,agents}/`（仓库级）；
  - 配置：`~/.octoii/home/octoii.jsonc`（跨设备共享规则）→ `~/.octoii/octoii.jsonc`（本机宿主机专属路径/端口覆写，不同步）。

---

## 3. OS 原语二：`session.search`（复用现有 `hub/search.rs`，~80 LOC 扩展）

无需自建第二套历史对话数据库，直接补齐已有 `crates/octoii-daemon/src/hub/search.rs`（258 LOC 本地可抛弃 trigram 索引）：
1. 将 `EntryIndex` 的索引范围从仅 `Assistant` 扩展为 `User` + `Assistant` 已提交文本消息（继续保持本地可抛弃投影，绝不污染 Siphon 同步卷）；
2. 在 RFC-0012 `ToolRegistry` 注册为标准内置只读工具 **`session.search`**（`callers: AGENT | HUMAN`，只要求对应会话只读权限，受 `Gate` 约束）：
   - **输入**：`{ query: String, session_id?: SessionId, workspace_id?: WorkspaceId, limit?: u32 (默认 10，上限 30) }`
   - **输出**：`{ matches: [{ session_id, proc_id, seq, role, timestamp_ms, snippet }] }`
3. 跨会话情景回忆彻底由 `session.search` + `proc.read` 承担，彻底根除把冗长聊天记录往 Markdown 记忆里重复搬运的反模式。

---

## 4. 用户态记忆规范（内置 `memory` Skill + Auto-Dream `Trigger`）

以下全部作为纯用户态资产落在 `~/.octoii/home/`，零 Rust 内核硬编码，用户可随时自由修改、替换或关闭：

### 4.1 标准三层 Markdown 目录约定
```text
~/.octoii/home/memory/
├── MEMORY.md                        # Hot Index（硬建议 ≤ 150 行）：仅存目录指针 + 1 句话摘要
├── topics/                          # Warm Knowledge（按需 read）：高信噪比长期事实
│   ├── user-profile.md              # 语言、风格、技术栈与工作习惯
│   ├── engineering-rules.md         # 工程铁律、工具链、常见坑
│   └── projects/<slug>.md           # 跨项目私有背景（不适合进公开 Git 的部分）
├── daily/                           # Cold Episodic（按主机分片 append-only，零并发冲突）
│   └── 2026-12-08-macbook.md
└── archive/                         # 已整理消化后的历史 daily 归档
    └── 2026-12/
```
- **启动上下文注入**：daemon 构造 Agent 会话启动上下文时，若 `~/.octoii/home/memory/MEMORY.md` 存在，按硬上限（前 150 行 / 8 KiB 截断）自动附带其纯文本作为只读索引（不做任何结构解析）；其余 `topics/` 与 `daily/` 完全由 Agent 按需读取。

### 4.2 内置 `memory` Skill（`~/.octoii/home/skills/memory.md`）
首次初始化时写入默认 Markdown Skill，明确四条纪律：
1. **记什么**：跨会话复用价值高的用户偏好、明确纠正过的行为习惯、架构拍板与不可从代码直接推导的外部约束；
2. **绝不记什么**：能直接从当前仓库代码/Git 读出的事实、一次性调试输出、以及**任何密码/Token/私钥/Cookie**；
3. **怎么写**：过程性发现追加到 `daily/YYYY-MM-DD-<host>.md`（天然免跨机冲突）；明确的高置信长期规则直接更新对应 `topics/*.md`，并同步维护 `MEMORY.md` 的单行指针；
4. **怎么查**：先扫上下文中的 `MEMORY.md` 索引精准 `read_file`；需要搜多篇时用 `rg`；需要查历史对话原话时调 `session.search`。

### 4.3 默认 Auto-Dream 整理 `Trigger`（复用 RFC-0012 `Trigger`）
提供开箱即用（可在 `octoii.jsonc` 随时关闭或调频）的声明式整理触发器（例：每日低峰 `cron: "0 3 * * *"` 或累计空闲触发，`overlap: skip_if_running`），派生一个轻量模型标准 `Proc`：
1. 扫描近 7 天的 `daily/*.md` 与全部 `*.conflict-*.md` 冲突副本；
2. 语义合并冲突副本并删除冗余冲突文件；
3. 对高频稳定事实去重、用新认知覆盖过时事实，沉淀写入 `topics/*.md`；
4. 重写并压缩 `MEMORY.md` 保持在 150 行以内；
5. 将已消化完毕的旧 `daily/` 移入 `archive/YYYY-MM/`，输出简短整理摘要供用户随时核查。

### 4.4 未来重度检索扩展口（不进内核）
当个人知识库增长到数千篇 Markdown 时，用户可按 RFC-0012 挂载可选外部 MCP Server（如本地 SQLite FTS5 + 向量混合检索 / QMD），**索引目录严格放在本机非同步缓存目录（`~/.octoii/cache/`），`~/.octoii/home/memory/` 的 Markdown 永远是唯一真源**。

---

## 5. 三阶段实施计划（Phase M1 – M3）与验收门禁

排在 **RFC-0013（Phase O1–O4）完成之后**连续落地，预计全量新增 Rust 代码 **< 600 LOC**：

- **Phase M1（Synced Home 通用同步原语）**：
  - `octoii-storage` 新增 `USER_FILE_PREFIX` (`files/v1/`) 与 `SyncedFileRecord`；
  - `octoii-daemon` 新增独立轻量模块 `synced_home/`（本地目录 `~/.octoii/home/` ↔ Siphon Catalog 双向同步、256 KiB / 32 MiB 配额护栏、拒绝二进制/symlink、冲突落 `*.conflict-<host>.*`）；
  - RFC-0012 `Skill` / `Agent` / `octoii.jsonc` 加载链接入 `~/.octoii/home/` 优先级叠加；
  - 集成测试覆盖：双模拟节点并发修改生成冲突副本、软删除防复活、超限与敏感文件拦截。
- **Phase M2（`session.search` 会话回查工具）**：
  - 扩展 `hub/search.rs` `EntryIndex` 索引 `User` + `Assistant` 文本；
  - 在 `ToolRegistry` 注册内置只读工具 `session.search` 并接入 `Gate` 权限校验；
  - 补充跨会话搜索与权限隔离测试。
- **Phase M3（用户态记忆初始化、索引注入与 Auto-Dream 闭环）**：
  - 会话启动上下文支持按 150 行 / 8 KiB 上限自动附带 `~/.octoii/home/memory/MEMORY.md`（纯文本零解析）；
  - 随首次初始化生成默认 `~/.octoii/home/skills/memory.md` 与推荐的 Auto-Dream `Trigger` 模板；
  - 更新 `docs/ARCHITECTURE.md` 与 `tools/check_layers.py`（确保 `octoii-core` / `octoii-daemon` 零专用 `memory` 业务符号回流）。

### 每阶段强制验收门禁
```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
python3 tools/check_layers.py --slice3-exit
```
