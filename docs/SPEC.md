# Octoii 核心规范

本文档定义 Octoii 当前的单一权威行为契约，覆盖 `Thread`、模型协议、工具与 Code Mode、持久化存储、上下文压缩、宿主与 MCP，以及可选扩展。

---

## 1. Thread 状态机

### 1.1 身份与单调性
- `ThreadId`：UUIDv7（时间戳前缀 + 随机位）。
- `EntryId` / `CallId`：单调递增的无符号整数，由 `Thread` 内部 `IdSequence` 统一分配并随 `State.next_id` 持久化。
- `Ticket`：`{ id: CallId, attempt: u32 }`。同一逻辑操作跨重试递增 `attempt`，改参或恢复沿用原 `CallId`；任何迟到或错阶段回执按 `Ticket` 静默忽略。
- `RequestId`：可选用户幂等键（≤ 1024 字节）。同键同内容返回原 `Receipt` 且不重复创建轮次或注入指导；同键异内容返回 `input_rejected`。

### 1.2 输入、输出与消费顺序
- 宿主通过单一串行入口 `Thread.step(Input) -> []const Output` 推进状态，禁止重入。
- `Output` 为有序数组，每项为 `Event` 或 `Effect`（允许空数组、纯事件、纯动作或交错序列）。宿主必须按数组原序消费，在下次 `step` 或 `deinit` 前复制所需借用数据，立即完成的结果排队在后续 `step` 回送。
- 顶层状态拆为互斥的 `phase`（`.idle | .active | .summarizing | .preparing`）与 `exchange`（`.none | .commit | .restore | .lookup | .discover`）。

### 1.3 追加指导（Steering）与取消
- 活跃 Turn 期间可提交新输入作为指导：持久化确认后进入 `execution.steering`，仅在当前工具批次配对完成后的下一次模型请求前原子移入历史。
- 同轮最多同时排队 128 条待注入指导（单批总上限 4 MiB），分批注入后释放槽位，同轮累计可超过 128 条。
- 取消或失败时，未注入指导随 `turn_end.unprocessed` 一同归档写入历史，不再注入后续请求，终端不得将其误报为已应用。

---

## 2. 模型与协议适配

- **三套内置协议**：`responses`（OpenAI Responses）、`completions`（OpenAI Chat Completions）、`messages`（Anthropic Messages）。支持逐模型覆盖 Provider 默认协议。
- **内置连接预设**：`openai`、`openrouter`、`anthropic`、`deepseek`（仅包含默认地址、协议与环境变量名，不内置模型目录，不自动联网拉取）。
- **流式归一化与终态门控**：流式增量可作为临时文本交付给 UI，但**绝不从部分响应派发工具**；仅当终态完整且无快照冲突时才提交助手消息并推进工具调度。
- **ModelOptions 与推理**：支持 `reasoning`（`off | minimal | low | medium | high | xhigh | max`）与 `maxOutputTokens`；请求前按协议能力与剩余上下文空间严格校验。
- **用量与费用**：分离 `input`、`cache_read`、`cache_write`、`output`、`reasoning`（不重复计入）；实报费用优先于单价估算，缺价返回未知而非伪造零值。
- **重试策略**：默认最多 5 次指数退避，区分可重试瞬态错误/限流（遵循 `Retry-After`）与不可重试的认证/配额/请求错误；重试冻结原请求模型与选项，不因中途改配置而漂移。

---

## 3. 工具、`ExecutionEnv`、Hooks 与 Code Mode

### 3.1 内置工具与 `ExecutionEnv`
- 六个内置工具共用同一套核心实现：`read`、`write`、`edit`、`grep`、`glob`、`shell`（另含 `execute` 用于 Code Mode）。
- `ExecutionEnv` 抽象目标文件系统（`FileReader` / `DirReader` / 可选 `write` / `stat` / `realpath`，支持 POSIX 与 Windows 路径风格）及可选 `Shell`；每个 `Thread` 生命周期内固定绑定，换环境须由宿主为新 `Thread` 或 `fork` 目标提供新的 `ExecutionEnv`（CLI 中的 `/new` 与 `/fork` 复用当前进程工作目录）。
- **并发与串行**：纯只读工具批次（`read` / `grep` / `glob`）最多 8 路并发，始终先提交助手消息与批次状态再派发；含写入或串行工具的批次顺序执行。
- **批量 `edit`**：单文件原子批量替换，无需预读，拒绝空数组、重叠或歧义匹配，保留 UTF-8 BOM、局部换行风格与无尾换行状态；同文件写入通过共享文件系统锁串行协调。
- **无状态分页与 `Shell` 输出捕获**：`read` / `grep` / `glob` 同时受条数与字节上限约束并稳定排序；`shell` 默认无超时、支持毫秒级超时与进程组回收，超长输出就地落盘并在预览中保留尾部内容，仅在落盘校验成功时提供有效路径。

### 3.2 全局 Hooks
- 两个全局钩子默认关闭：`before_tool_call`（业务校验前最多改参一次，沿用原 `Ticket`，写入/编辑改参后按最终路径重检指令）与 `after_tool_call`（真实结果提交后再转换 `output` / `structuredOutput`，禁止篡改 `status` 或 `usage`）。
- 直接工具调用与 Code Mode 子调用走完全一致的准入、钩子与重放校验。

### 3.3 Code Mode（QuickJS-ng）
- 外部工具仅在 Code Mode 命名空间（`tools.<ns>.<name>`）中可见，同步提供 `search()` 检索冻结目录，并按需渲染有界 TypeScript 签名。
- 子调用支持最多 8 路并发、确定性执行日志（`executions/<callId>.jsonl`）与崩溃后前缀重放；不可变键值快照（`store`）仅在脚本成功终态随父结果原子发布。
- 脚本输出支持图文混排、`console.log` 模型可见日志与失败部分输出保留。

---

## 4. 持久化存储与恢复

- **抽象 `Store` 契约**：`load(Load) -> Loaded`、`commit(Commit) -> Receipt`，与具体存储引擎解耦。
- **默认 `DiskStore`**：
  - `state.json` 为唯一原子发布点（`tmp -> fsync -> rename -> dir sync` + 写者 inode 锁）；
  - `history/000001.jsonl` 按 8 MiB 目标整批换段；
  - 图像附件（`images/`）按 BLAKE3 内容校验去重；Shell 截断日志（`outputs/`）按独立 `shell_id` 命名落盘（不按内容去重），仅 `outputs/` 参与保留期与空闲 `/gc` 回收。
- **确认丢失核实**：收到 `OutcomeUnknown` 时必须先校验候选字节是否已发布，严禁跳过确认直接推进。
- **恢复规则**：仅在原声明与当前契约均允许 `replay == safe` 且运行中工具满足 `attempt < 5`（首次执行 `attempt = 1`）时可重派；`unsafe` 意图确认后中断一律记录 `interrupted`，绝不盲目二次执行。
- **分叉（`/fork`）**：仅继承最新已提交摘要与有效后缀，独立复制窗口附件与脚本 `store`，隔离回执与统计；分叉发布历史时不向终端重播旧指导或旧工具展示。

---

## 5. 上下文投影、发现与压缩

- **系统区块**：按需发布变化的具名区块（`guidelines`、`environment`、`instructions`、`skills`、`codemode`），建立基线后仅增量更新变更项。
- **核心发现**：默认仅发现用户级 `~/.octoii/AGENTS.md`、项目根及访问子树上的 `AGENTS.md`，写入前对最终目标路径核对未见指令。
- **预算与同步压缩**：配置项为 `reserveTokens`（默认 16384）与 `keepRecentTokens`（默认 20000）。按完整步骤切分、生成自由 Markdown 摘要并原子更新 `State.compaction` 与 `from` 指针；支持低收益保护（连续 3 次低收益暂停自动压缩）、输入溢出单次强制压缩、独立摘要模型与独立压缩期间受理新任务。

---

## 6. 宿主、凭据、MCP 与可选扩展

### 6.1 配置与凭据
- 用户配置 `~/.octoii/config.json` 与项目叠加 `.octoii/config.json` 严格按 JSON Schema 校验；项目配置不可覆盖 Provider 端点/认证，也不可越权开启用户级能力（`shellLogRetentionDays`、`oauthBackgroundRefresh`、`skills`、`heuristics`）。
- 凭据优先级：运行时显式注入 > 本地 `0600` 权限明文 JSON 凭据存储（Provider 使用 `auth.json`，MCP 使用 `mcp-auth.json`，未加密） > 可信预设环境变量；端点变化时拒绝复用旧凭据。支持预注册公共客户端 OAuth 2.0 + PKCE S256 与可选空闲后台轮换。

### 6.2 MCP 客户端
- 模块拆分（`packages/mcp/src/`）：`client.zig`（连接池与共享宽限期）、`config.zig`、`transport.zig`、`discovery.zig`、`modern.zig`、`elicitation.zig`、`resources.zig`、`shared.zig`。
- 协议版本：无状态 `2026-07-28`（`server/discover`、路由头、`subscriptions/listen`、多轮 `input_required` 续传）与有状态 `2025-11-25`（stdio 与 HTTP+SSE）。
- 并发启动共享 2 秒宽限期（可配置，如 300 ms），仅发布就绪目录，断线撤回失效工具，按需重连不重发未知结果调用；停止客户端时立即唤醒探测与回复队列，避免退出卡死。

### 6.3 可选扩展（`packages/extensions/`，默认全部关闭）
- **Skills（`packages/extensions/src/skills.zig`）**：显式开启（`--skills` 或用户配置 `"skills": true`）后，在初始发现阶段扫描项目与用户 `.octoii/skills/`、`.agents/skills/` 中的有界 `SKILL.md` 单行 frontmatter 元数据并注入 `skills` 区块，正文由内置 `read` 按需读取。
- **Heuristics（`packages/extensions/src/heuristics.zig`）**：显式开启（`--heuristics` 或用户配置 `"heuristics": true`）后，为当前工作区提供模型自维护的极简增量经验库（每条 `{ id, text, updated }`，上限 32 条、单条 ≤ 240 字节、单次 1–5 个原子 `add`/`edit`/`drop`、凭据过滤）。新建 Thread 或 `/fork` 时预读进基础指令以保护 Prompt Cache，恢复旧 Thread 保持原冻结基线；通过 Code Mode 暴露 `tools.heuristics.list` / `tools.heuristics.update`，并提供交互命令 `/heuristics [drop ID|clear]`。存储层经 `heuristics.Store` 抽象，默认单文件 `0600` 原子 JSON（可替换为 SQLite 或远端存储）。
