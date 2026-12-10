# RFC-0002：用户态 CLI、逻辑布局、Agent 托管与内置 `octoii agent`

- **状态**：Approved（Ring 3A 用户态运行环境定稿规范）
- **前置规范**：[RFC-0001：Octoii Agent OS 微内核规范](0001-microkernel.md)
- **定位**：定义构建在 Ring 0 微内核之上的用户态命令行界面（`octoii` CLI）、服务端逻辑布局协议（`Session → Tab → SplitTree`）、外部 Agent 零配置与 `Runtime × Role` 正交托管，以及内置一等 PTY Agent（`octoii agent`）。

---

## 0. 分层铁律

1. **纯 Ring 3 消费者**：本规范定义的所有命令、托管逻辑、布局协议与内置 Agent 只能通过 [RFC-0001](0001-microkernel.md) 的 Ring 0 原语与内核交互，不得向 Ring 0 反向渗透品牌、VCS、LLM 或 UI 几何概念。
2. **人与 Agent 共用同一套工具面**：人类脚本、内置 Agent 与外部 CLI 全部经由同一套 `octoii` CLI 编排进程、收发队列、操控布局与订阅事件，不维护第二套私有编排协议。
3. **零静默污染、零阻塞 Hook**：绝不未经授权修改用户全局配置，绝不安装阻塞式 Hook。

---

## 1. 管道友好 `octoii` CLI 控制面

`octoii` CLI 是 Ring 0 微内核的无状态命令行前端。调用时自动识别身份：若环境存在 `OCTOII_TOKEN` 则以受限 `Proc` 身份执行；否则以本机 `Human` 操作者身份执行。

### 1.1 命令矩阵

| 命令 | 映射 Ring 0 原语 | 语义与管道约定 |
|---|---|---|
| `octoii spawn` | `proc.spawn` | 零配置直跑（`-- <cmd>`）或按 `Runtime × Role` 派生 PTY 进程；支持 `--runtime`、`--role`、`--tier fast\|balanced\|reasoning`、`--model`、`--effort`、`--access`、`--cwd`、`--mount <path:ro\|rw>`、`--worktree`（用户态语法糖）、`--node`、`--oneshot`、`--resume`、`--dry-run` |
| `octoii send <target> [text]` | `proc.send` | 向目标 `Proc` 或其他 `Session` 持久化队列署名入队（`[from: <sender>]`）；省略 `[text]` 自动读取 `stdin` 管道，超长内容自动落 `Artifact` 并附路径；支持 `--steer`（插队纠偏）与 `--wait`（阻塞至目标回到 `Idle/Done`） |
| `octoii wait <target>` | `events.watch` | 事件驱动阻塞等待目标状态迁移（`--until idle\|blocked\|done\|exit`），零轮询 |
| `octoii read <target>` | `proc.read` | 读取无头 VT 屏幕/历史（`--lines N`、`--format plain\|vt`，默认 `plain` 省 token） |
| `octoii attach <target>` | `proc.attach` | 在任意本地/SSH 终端附着 PTY，与原生客户端共享同一套原始字节流与 `Observer`/`Controller` 协议 |
| `octoii send-keys <target> ...` | `proc.attach` | 向目标 PTY 发送原始按键或控制序列 |
| `octoii stop <target>` | `proc.stop` | 按标准信号语义停止单个 `Proc` 或级联停止子树（`--cascade`） |
| `octoii tab` / `octoii split` | `session.update` + `proc.spawn` | 声明式操作当前 `Session` 内的 `Tab` 与 `SplitTree`（如 `octoii split --right\|--below [--no-focus]`） |
| `octoii ls` | `session.list` / `proc.read` | 列举 Session 与 Proc 状态（支持 `--session`、`--state blocked` 过滤） |
| `octoii events` | `events.watch` | 输出统一 NDJSON 事件流（支持 `--filter` 与游标续传），外部脚本/Webhook 无需插件 Hook 即可订阅 |
| `octoii sync` | `node.sync` | 触发或查看跨节点加密同步状态 |
| `octoii node <pair\|ls\|revoke>` | `node.pair` | 管理 E2EE 远端节点（及 `ssh://` 主机别名） |
| `octoii ask <ls\|reply>` | `ask.reply` | 查看并回复无界面后台任务发出的 `AskRequest`（`Confirm / Text / Secret`） |
| `octoii skill <setup\|status>` | 纯用户态配置 | 为外部 Agent 显式安装/体检标准 `SKILL.md` 与非阻塞位置提示（详见 §4.1） |
| `octoii runtime ls` / `octoii role ls` | 纯用户态诊断 | 列出所有可用 `Runtime`（来源 + 二进制探测）与 `Role`（来源 + 生效权限摘要） |
| `octoii agent` | `proc.spawn` / `vault.proxy` | 启动内置一等 PTY TUI Agent（详见 §6） |

### 1.2 Unix 管道与标准退出码契约
- 所有查询与编排命令支持 `--json` 机器可读输出；
- 一等支持管道组合（例：`git diff main | octoii send reviewer --wait`、`octoii read worker | octoii send lead`）；
- 统一退出码：`0` 成功、`1` 运行错误、`2` 越权（`EPERM`）/ 拒绝 / 超时、`130` 信号中断。

---

## 2. 服务端逻辑布局协议（`Session → Tab → SplitTree`）

借鉴现代持久化终端工作台模型，将**逻辑布局拓扑**存在 `Session` 的持久化不透明元数据中，并经 `events.watch` 实时同步，同时保持 Ring 0 零像素/零 UI 耦合：

```text
Session (多目录 FsScope + 持久化队列 + 加密日志)
 └── Tab[] (独立工作标签页，可命名/排序/激活)
      └── SplitTree (水平/垂直二分树，叶子节点绑定 ProcInstance)
```

- **Agent 与 CLI 可编程编排**：Agent 可通过 `octoii split --below -- cargo test` 或 `octoii tab new` 声明式调整拓扑，所有在线端实时同步；
- **跨端重启不丢**：关掉桌面客户端或换机重连，所有 `Tab` 与分屏树原样恢复；
- **大屏 / 小屏自适应投影**：
  - **桌面端 / 平板**：完整渲染 `Session → Tab → SplitTree` 多窗格自由分屏与 Zoom；
  - **手机端**：保留 `Session` 与 `Tab` 导航，自动将同一 `Tab` 下的分屏叶子拍平为单屏切换视图，绝不把多列分屏强挤进窄屏。

---

## 3. 正交托管模型：`Runtime` × `Role`（零继承、结构级安全）

彻底取消单一 Profile + `extends` 继承树，拆分为两个正交概念：

### 3.1 `Runtime`（程序启动适配：`runtimes/<name>.toml`）
只负责将通用选项翻译为某个具体 CLI 的进程启动参数与操控方式。**仅从本机、同步目录与内置预设加载，严禁从 Git 仓库加载**：

```toml
# 示例：runtimes/<name>.toml（所有字段均可选；未配置的命令直接 `-- <cmd>` 零配置直跑）
cmd = ["<cli-bin>"]
model = ["--model", "{model}"]
strip_provider_prefix = true           # 可选：为不接受 provider/ 前缀的 CLI 自动剥离前缀
effort = ["--effort", "{effort}"]
resume = ["--resume", "{session_id}"]
prompt = ["--append-system-prompt-file", "{prompt_file}"]
steer = "inline"                       # inline | interrupt | queue
stop = "interrupt"                     # interrupt | terminate

[tiers]                                # 抽象能力档位映射，实现 Role 100% 跨 Runtime 复用
fast      = "<fast-model>"
balanced  = "<balanced-model>"
reasoning = "<reasoning-model>"

[access]
read_only = ["..."]
auto = ["..."]
full = ["..."]
```
- **零 Shell 注入**：参数组装一律产出精确 `Vec<String>` `argv`（绝不经过 `/bin/sh`）；未赋值的可选槽位整段省略；支持标量槽位、`{prompt_file}`（`0700` 临时文件，进程退出自动清理）与 `[env]` 环境变量槽位。
- 可选附带 `screen_manifest`：仅作尚未支持 `OSC 7501` 的老 CLI 的状态兜底规则。

### 3.2 `Role`（纯业务角色：`agents/<name>.md`）
只声明角色 Prompt 与可选策略偏好，**Schema 中根本没有 `cmd` 字段**，100% 跨 `Runtime` 复用：

```markdown
---
tier: reasoning        # 推荐写抽象档位（fast | balanced | reasoning），跨 Runtime 零报错复用
effort: high
access: read-only
skills: [code-review, security]
---
你是严格的安全与架构审阅者，只基于 diff 指出可验证的问题。
```
- **四层覆盖优先级**：`workspace (.octoii/agents/)` > `local` > `synced` > `内置预设`；
- **结构级安全**：仓库级 `.octoii/agents/` 因 Schema 无 `cmd` 字段而从根源杜绝 RCE，且权限/预算策略只能收窄、绝不可放大；
- **正交组合与确定性合并法则**：
  - **偏好类**（`runtime` / `tier` / `model` / `effort`）：越具体越覆盖（`CLI 参数 > Role > Runtime 默认`，其中具体 `--model` 优先于 `tier`）；
  - **知识类**（`skills` / `prompt`）：顺序追加（冻结 `MEMORY.md` → `Role` 正文 → `Skill` 渐进式摘要）；
  - **安全边界类**（`access` / `FsScope` / `budget` / `Caps`）：严格**单调取交集**（子进程永远受 `min(parent, role, cli)` 约束）；
  - 支持 `octoii spawn --dry-run` 直接预览合并后的最终 `argv`、`FsScope`、`AccessMode` 与 `Budget`。

---

## 4. 外部 CLI 两档接入：零配置直跑优先

### 4.1 第一档：零配置直跑（日常交互主力）
- 每个 PTY（包括普通 `zsh`）自动携带寻址与能力环境变量：`$OCTOII_PROC`、`$OCTOII_SESSION`、`$OCTOII_NODE`、`$OCTOII_SOCK`、`$OCTOII_TOKEN`；
- 提供显式、用户自愿执行的 **`octoii skill setup`** 与无副作用诊断命令 **`octoii skill status`**：
  - 安装标准开放路径的 `SKILL.md`（教外部 Agent 用 `octoii` CLI 协作）及可选**非阻塞** SessionStart 位置提示（仅在 `$OCTOII_PROC` 非空时生效，外部环境零影响）；
  - `octoii skill status` 精确报告 6 种状态：`current` / `outdated` / `missing` / **`foreign`**（用户自建同名文件，**非显式 `--force` 绝不覆盖**）/ `unreadable` / `unsupported`；
- 配合开放终端协议 **`OSC 7501`（状态）** 与 **`OSC 7577`（恢复）**，用户在普通 Shell 里直接敲任何支持该协议的 CLI 即获得完整接入，无需维护任何适配配置。

### 4.2 第二档：`Runtime × Role` 编排派生与参数边界
- **上下文注入**：当 `Runtime` 声明了 `prompt` 模板，启动时自动拼装冻结的 `MEMORY.md` 头部 + `Role` 正文 + `Skill` 索引注入（临时文件退出即删）；否则退化为启动后经 `proc.send` 投递首条引导；
- **原生续跑**：优先使用 `OSC 7577` 恢复契约；未发 `OSC 7577` 时按 `Runtime` 的 `resume` 模板与持久化会话 ID 兜底；
- **启动期 vs 运行中**：`--model` / `--effort`（`low | medium | high | max`） / `--access` 在启动期统一透传；运行中的模型与推理强度由用户在终端内直接使用原生 TUI 命令切换，OS 层 `access` 与 `Capability` 始终由 Ring 0 权威掌控。

---

## 5. 默认权限、多目录挂载与用户态 Worktree 语法糖

1. **高自治默认（Ring 0 物理沙箱 + Vault + Budget 兜底）**：
   - 人类新建主会话默认 **`AccessMode::Auto`**（在挂载目录沙箱边界内默认自由读写执行，消除无效确认弹窗；密钥与挂载外目录仍由 Ring 0 物理锁死）；
   - 父 Agent 派生子 Agent 默认**直接继承 `parent.access`**（服从 Ring 0 单调衰减 `child <= parent`）；审阅/调研角色通过 `Role` 或 `--access read-only` 显式收窄。
2. **多目录 `FsScope` 与用户态 `--worktree` 语法糖**：
   - 日常单目录 `--cwd <dir>` 自动生成 `mounts = [(dir, rw)]`；多仓库联动直接传多个 `--mount <path:ro|rw>`；
   - `octoii spawn --worktree` 为纯 Ring 3 便利封装：调用系统 `git worktree add`（或后续 `jj workspace add`），自动拼装隔离目录及其 `.git/worktrees/<id>` / `.git/objects` 挂载进 `FsScope` 后调 Ring 0 `proc.spawn`，既保留一键并发写隔离的顺手体验，又不向 Ring 0 引入一行 VCS 代码。

---

## 6. 内置 `octoii agent`（一等 Ring 3 PTY TUI 公民）

基于 `octoii-ai` 实现，作为 `octoii-cli` 的一等子命令 **`octoii agent`**，运行在普通 `proc.spawn(io: Pty)` 中，与外部 CLI 100% 同构：

- **Normal Scrollback 流式 TUI**：底部紧凑输入行 + 上方自然滚动输出（不吞掉滚动缓冲），原生兼容服务端持久 scrollback、移动端触控滑动与 `octoii read`。
- **密钥绝对隔离**：所有模型 API 请求经 Ring 0 **`vault.proxy`** 转发并由内核代注凭证，`octoii agent` 进程内存与环境中永不存在真实 API Key。
- **极简核心工具集**：仅内置 5 个本地基础工具（`read` / `edit` / `write` / `search` / `bash`）；海量外部/MCP 工具按需经 Ring 3 `CodeMode`（RFC-0003）发现调用；多 Agent 编排直接复用 `octoii` CLI。
- **全套开放协议与生态标准满配**：
  - 原生按目录树发现并加载开放标准 **`AGENTS.md`**，原生支持 **Agent Skills 开放标准（`<skill>/SKILL.md` 渐进式披露 Progressive Disclosure）**——启动时仅载入 `name + description` 摘要，命中任务按需展开全文；
  - 原生发射 **`OSC 7501`**（含 `state`、`kind`、`progress`、`message`）、**`OSC 7577`**（带安全约束的崩溃恢复）、**`OSC 8`**（可点击代码位置链接）、**`OSC 2`**（动态任务标题）并响应 **`DEC Mode 2026 / 2031 / 2004`**；
  - 支持原生斜杠命令 `/model`、`/effort`、`/mode`、`/compact`、`/clear`；
  - 权限交互一致性：显式设为 `Ask` 时，交互态在 TUI 内询问并同步发 `OSC 7501 state=blocked:kind=permission`；仅在 `--oneshot` 无头后台模式下发 Ring 0 `ask.request`；
  - 对话历史存入所属 `Session` 加密存储（支持 `--resume`、`octoii sync` 与全文检索），**存储归加密日志，呈现归 PTY 字节流，彻底零双轨 UI**。
