# RFC-0003：用户态 CLI、逻辑布局、极简 Preset 与内置 `octoii agent`

- **状态**：Approved（Ring 3A 用户态运行环境定稿规范）
- **前置规范**：[RFC-0000：基础公开协议栈](0000-open-terminal-protocols.md) · [RFC-0001：自定义开放终端语义与签名消息协议](0001-terminal-semantics-and-message-protocol.md) · [RFC-0002：Octoii Agent OS 微内核规范](0002-microkernel.md)
- **定位**：定义构建在 Ring 0 微内核之上的用户态命令行界面（`octoii` CLI）、服务端逻辑布局协议（`Session → Tab → SplitTree`）、零配置与极薄 `Preset` 的 Agent 托管模型，以及内置一等 PTY Agent（`octoii agent`）。

---

## 0. 分层铁律

1. **纯 Ring 3 消费者**：本规范定义的所有命令、托管逻辑、布局协议与内置 Agent 只能通过 [RFC-0002](0002-microkernel.md) 的 Ring 0 原语与内核交互，不得向 Ring 0 反向渗透品牌、VCS、LLM 或 UI 几何概念。
2. **人与 Agent 共用同一套工具面**：人类脚本、内置 Agent 与外部 CLI 全部经由同一套 `octoii` CLI 编排进程、收发队列、操控布局与订阅事件，不维护第二套私有编排协议。
3. **零参数翻译 DSL、零静默污染、零阻塞 Hook**：不为外部 CLI 维护脆弱的参数映射表；绝不未经授权修改用户全局配置，绝不安装阻塞式 Hook。

---

## 1. 管道友好 `octoii` CLI 控制面

`octoii` CLI 是 Ring 0 微内核的无状态命令行前端。调用时自动识别身份：若环境存在 `OCTOII_TOKEN` 则以受限 `Proc` 身份执行；否则以本机默认 `Actor`（`Owner`）身份执行。

### 1.1 命令矩阵

所有子命令统一支持全局 **`-N / --node <node-or-ssh-uri>`**（透明指向本机、E2EE 远端节点或 `ssh://user@host`），以及**层级与相对 `<target>` 寻址**（保留相对名 **`self`** / **`parent`** 对应 Unix `.` 与 `..`；同 Session 内用 `--name <label>` 短名如 `reviewer`；跨 Session 用 `@session` 或 `session/proc`，不再靠复制长 ID）：

| 命令 | 映射 Ring 0 原语 | 语义与管道约定 |
|---|---|---|
| `octoii spawn` | `proc.spawn` | 在 Session 进程树中派生**后台** PTY 进程（**绝不抢占人类焦点或切屏**）；支持零配置直跑（`-- <cmd...>`）或 `Preset` 名（`octoii spawn <preset> [-- <args...>]`），支持 `--name <label>`、`--task "<text>"`（经 `proc.send` 队列首消息投递，或自动读 `stdin`）、`--access`、`--net full\|proxy-only\|none`、`--cwd`、`--mount <path:ro\|rw>`、`--worktree`、`--detach`（Agent 子进程默认 `CascadeStop`）、`--dry-run` |
| `octoii send <target> [text]` / `octoii queue <ls\|rm\|clear>` | `proc.send` / `queue.*` | 向目标 `Proc`（如 `parent`、`reviewer`）或 `Session` 持久化队列署名入队（`[from: <sender>]`）；省略 `[text]` 自动读取 `stdin` 管道，超长内容自动落 `Artifact` 并附路径；支持 `--steer`、`--wait`（遇死锁环立返 `EDEADLK`）、`--coalesce` 及排队消息查看与撤回 |
| `octoii wait <target>` | `events.watch` | 事件驱动阻塞等待目标状态迁移（`--until idle\|cmd-done\|blocked\|done\|exit`，其中 `cmd-done` 精准匹配 `OSC 133;D`，遇死锁环立返 `EDEADLK`），零轮询 |
| `octoii read <target>` | `proc.read` | 读取无头 VT 屏幕/历史（`--lines N`、`--format plain\|vt`，默认 `plain` 省 token）、服务端滚动区检索（`--grep <pattern>`），以及基于 `OSC 133` / `OSC 7900` 的**语义切片读取**（`--last-cmd` 精确返回上条命令输出与退出码、`--last-block`） |
| `octoii attach <target>` | `proc.attach` | 在任意本地/SSH 终端附着 PTY，与原生客户端共享同一套原始字节流、`writable`/`read_only` 输入与 Per-Proc `Size Owner` 排队协议 |
| `octoii send-keys <target> ...` | `proc.attach` | 向目标 PTY 发送原始按键或控制序列 |
| `octoii pause / resume <target>` | `proc.pause / resume` | 一键冻结或恢复目标 `Proc` 整棵进程树（`cgroup.freeze` / `SIGSTOP`），瞬间降载且 100% 保留工作现场 |
| `octoii stop <target>` | `proc.stop` | 按标准信号语义停止单个 `Proc`、级联停止子树（`--cascade`）、整 Session（`--session`）或整节点紧急刹车（`--all`），支持 `--clean-wt` 联动清理用户态 worktree |
| `octoii session <open\|ls\|archive\|delete>` | `session.*` | 管理持久 `Session` 完整生命周期（`archive` 优雅暂停并保留 `OSC 7577` 恢复锚点） |
| `octoii tab` / `octoii split` | `session.update` + `proc.spawn` | 声明式操作当前 `Session` 的**可见 `Tab` 与 `SplitTree`**（如 `octoii split --right\|--below [--no-focus] [--rm]`）；与后台 `spawn` 职责解耦，已退出窗格默认保留 `[exited code]` 方便审阅输出，除非显式传 `--rm` |
| `octoii diff <target>` / `octoii wt clean <target>` | 纯用户态 VCS 封装 | 补齐 `--worktree` 生命周期闭环：一键查看隔离 worktree 相对基准分支的 diff，或在合并后安全清理 worktree 目录（纯 `git`/`jj` 封装，不自造合并引擎） |
| `octoii export <target>` | `proc.read` | 导出开放标准 **`asciicast v2`（`.cast`）** 终端回放录像，供复盘、分享与评测 |
| `octoii ls` / `octoii inbox` | `session.list` / `proc.read` | 列举 Session 与 Proc 状态；`octoii inbox`（等价 `ls --attention`）按统一优先级雷达聚合待介入项（`ask.opened` > `Blocked(Permission\|Auth\|ResourcePaused)` > `Blocked(Question)` > `Error` > `Done`） |
| `octoii top` / `octoii stats` | `node.metrics` / `session` 日志 | `top` 实时展示整机压力、外部宿主机 Top 进程，以及按 `Proc` 子树融合的 **OS 资源（CPU/RAM/PID）× OSC 语义（当前 `OSC 133` 命令、`OSC 7501` 进度、`OSC 7900` 模型与成本）**；`stats` 按 Session/日聚合历史耗时、峰值内存与 token/成本复盘 |
| `octoii events` | `events.watch` | 输出统一 NDJSON 事件流（支持 `--filter` 与游标续传），外部脚本/Webhook 无需插件 Hook 即可订阅 |
| `octoii status <state> [msg]` / `octoii reply [text]` | 标准 TTY 输出 | 极薄辅助命令：`status` 输出一行标准 `OSC 7501`（支持 `--progress`/`--kind`/`--id`）；`reply` 读取 `OSC7901_TOKEN` 签名输出一行标准 **`OSC 7901`**（支持 `--to <msg_id>`、`--ref <uri[;mime]>` 多附件与 `--id` 原地更新），让任意 Shell 与外部 CLI 一行接入状态雷达或防伪造 iMessage 式多气泡回复 |
| `octoii sync` | `node.sync` | 触发或查看跨节点加密同步状态 |
| `octoii node <pair\|ls\|revoke>` / `octoii identity export` | `node.pair / grant` | 管理 E2EE 远端节点（展示 `octoii-tunnel` 实时 `Direct\|ICE\|Relay` 路径、RTT 与 `X25519MLKEM768` 握手机制，及 `ssh://` 主机别名）、吊销丢失设备（`Tunnel::disconnect` 即时断连）与导出加密离线恢复短语 |
| `octoii ask <ls\|reply>` | `ask.reply` | 查看并回复无界面后台任务发出的 `AskRequest`（`Confirm / Text / Secret`） |
| `octoii skill <setup\|status>` | 纯用户态配置 | 为外部 Agent 显式安装/体检标准 `SKILL.md` 与非阻塞位置提示（详见 §4） |
| `octoii doctor` | 只读综合体检 | 一键诊断 daemon、`terminal-holder` ABI、沙箱能力（Seatbelt/Landlock/cgroups v2）、Vault、Shell 集成、`skill status` 与 `octoii-tunnel` 节点连通路径/延迟 |
| `octoii agent` | `proc.spawn` / `vault.proxy` | 启动内置一等 PTY TUI Agent（详见 §6） |

### 1.2 Unix 管道与标准退出码契约
- 所有查询与编排命令支持 `--json`（带显式 `schema_version`）机器可读输出；当 `!isatty(stdout)` 或存在 `NO_COLOR` 时自动输出无 ANSI 转义纯文本；
- 一等支持管道组合（例：`git diff main | octoii send reviewer --wait`、`octoii read worker --last-cmd | octoii send parent`）；
- 统一退出码：`0` 成功、`1` 运行错误、`2` 越权（`EPERM`）/ 拒绝 / 超时、`130` 信号中断。

---

## 2. 服务端逻辑布局协议（`Session → Tab → SplitTree`）

将**逻辑布局拓扑**存在 `Session` 的持久化不透明元数据中，并经 `events.watch` 实时同步，同时保持 Ring 0 零像素/零 UI 耦合：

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
- **全局深度链接协议（`octoii://`）与跨端文件/截图投递**：
  - **统一 `octoii://` URI**：`octoii://proc/<id>`、`octoii://session/<id>`、`octoii://artifact/<blake3>`、`octoii://ask/<id>`、`octoii://pair?...`、`octoii://join?...`，与 `OSC 8` 超链接及系统推送通知无缝打通（通知点击、终端点击或脚本输出均可直接跳至精确目标）；
  - **跨端文件/截图拖拽投递**：iOS/macOS 向远端 `Proc` 拖拽或粘贴图片/文件时，端侧先上传为内容寻址 `Session` `Artifact` → 远端 daemon 物化到该 `Proc` 沙箱内只读附件目录 `$OCTOII_ATTACHMENTS/<name>` → 再经 `DEC Mode 2004`（Bracketed Paste）把远端安全路径直接注入当前终端，兼容所有内置与外部 CLI。

---

## 3. 极简托管模型：`Command` + 极薄 `Preset` + 开放 `AGENTS.md` / `SKILL.md`

不自造 `Runtime` / `Role` / `tier` / 跨 CLI 参数翻译 DSL，只保留 3 个零学习成本的 Unix 原语：

### 3.1 零配置直跑（第一原则）
- 任何命令直接 `octoii spawn -- <argv...>`（或在普通 Shell 里直接敲命令）即可运行；
- **绝不经过 `/bin/sh` 拼接字符串**，一律使用精确 `Vec<String>` `argv`；
- 外部 CLI 的模型、推理强度与专属参数由用户/调用方直接按该 CLI 原生语法传递，运行中直接在其 TUI 里交互切换（`/model`、`/effort` 等），上游怎么改 flag 我们永远不断裂。

### 3.2 极薄 `Preset`（用户侧快捷启动 = Unix `alias` + OS 沙箱边界）
仅存放在**用户侧** `octoii.jsonc`（随 `octoii sync` 跨机同步，**绝不从陌生 Git 仓库加载**），同时服务于 `octoii spawn <preset>` 与客户端「+ 新建」菜单：

```jsonc
{
  "presets": {
    "agent":    { "cmd": ["octoii", "agent"], "access": "auto" },
    "shell":    { "cmd": ["$SHELL"],          "access": "auto" },
    "reviewer": { "cmd": ["octoii", "agent", "--effort", "high"], "access": "read-only" }
  }
}
```
- 可选字段极度克制：`cmd`、`access`、`net`（`full | proxy-only | none`）、`mounts`、`steer`（`inline | interrupt | queue`）、`stop`（`interrupt | terminate`）以及仅面向老 CLI 的可选 `screen_manifest`；
- **参数透传与初始任务解耦**：支持在 `Preset` 后用 `-- <extra-args...>` 直接追加任意原生命令行参数；初始任务统一经 `--task "<text>"`（或 `stdin` 管道）走 Ring 0 `proc.send` 持久化队列在进程就绪后注入，彻底不与外部 CLI 的 prompt flag 耦合；
- 唯一合并法则：命令行显式参数覆盖 `Preset` 默认值，但**安全边界（`access` / `net` / `FsScope` / `Budget` / `Caps`）永远单调取交集（只紧不松）**。

### 3.3 开放知识与角色标准：`AGENTS.md` + `SKILL.md`
- **不再另造 `agents/*.md` 重复概念**：
  - 项目规范与约束统一使用开放标准 **`AGENTS.md`**；
  - 专家角色、审阅清单与多 Agent 协作剧本统一使用开放 **Agent Skills 标准（`<skill>/SKILL.md` 渐进式披露 Progressive Disclosure）**，存放在用户同步目录或仓库 `.agents/skills/`；
- 纯 Markdown 文档不含可执行 `cmd`，仓库级引入天然零 RCE 风险，且在内置 `octoii agent` 与所有主流外部 CLI 之间 100% 互通复用。

### 3.4 可选 Ring 3 结构化 CLI 包装器与开放终端语义协议（`OSC 7900` & `OSC 7901`）
在「零配置直跑」与「极薄 `Preset`」之上，允许任意可选的 **Ring 3 独立包装进程**将支持结构化流模式的外部 CLI（如 `stream-json`、`app-server`）包装为标准 PTY 进程，与内置 `octoii agent` 共享同一套 Normal-Scrollback 流式 TUI 输出模块，并通过零品牌开放兄弟协议 **[RFC-0001](0001-terminal-semantics-and-message-protocol.md)**（**`OSC 7900` 无验签展示语义** + **`OSC 7901` 验签消息流**）发射 4 个通用原语（老终端 100% 静默降级）：

| 协议与原语 | 携带内容与信任级 | 解锁体验 |
|---|---|---|
| **`OSC 7900` `badge`** | Tier 1 展示提示：`k`/`v`（如 `model`、`ctx`、`cost`、`k8s`）、`scope=cmd\|shell` | 窗格微顶栏与移动端顶部胶囊显示模型、上下文水位或 Shell 环境徽章，不挤占终端正文 |
| **`OSC 7900` `region`** | Tier 1 展示提示：标记 `turn` / `tool` / `diff` / `test` 嵌套语义块起止，可选挂标准 URI `ref=`（如 `octoii://artifact/...`） | 零拷贝行号索引，支持一键复制整块、上下跳块、按需侧滑查看完整 Diff/文件 |
| **`OSC 7900` `prompt`** | Tier 1 展示提示：伴随 `OSC 7501 state=blocked` 声明快捷选项 `items`（`send\|prefill` + 透明原始按键角标）与输入形态 `input` / `ph` | 移动端按需弹键盘或单手点击胶囊发 `send-keys` / 预填草稿，点击或任意击键即销毁 |
| **`OSC 7901`（`msg`）** | **Tier 0（`OSC7901_TOKEN` HMAC 验签）**：`id`、`op=upsert\|delete`、`to`、`body` / `body_ref`、多附件 `refs`、`mac` | 单轮可发多条独立对话气泡并支持原地编辑与多图附件，同时驱动 Channel Bridge 与移动端家人气泡视图；未验签序列绝不外发 |

**三条防膨胀红线**：
1. 绝不用扩展 OSC 造私有 GUI / 组件布局协议（画面呈现只用标准 ANSI + `OSC 8/66` + `APC`）；
2. 绝不在 OSC 里塞大体积数据（Diff/文件/截图落 `Session` `Artifact`，OSC 只传指针）；
3. 全部扩展 OSC 严格视为**不可信展示提示**，绝不自动触发执行、授权或密钥访问；且包装器完全可插拔，上游改版时随时退回零配置直跑原生 TUI，Ring 0 零感知。

---

## 4. 零侵入 Shell 集成与外部 CLI 生态接入

- **零污染自动 Shell 集成（绝不改写 `~/.zshrc` / `~/.bashrc`）**：拉起交互式 `zsh` / `bash` / `fish` 时，通过标准引导机制（临时 `ZDOTDIR` shim 转调用户原配置 / `--rcfile` / `XDG_DATA_DIRS` vendor 路径，可配置一键关闭）透明注入 Shell Integration，让每个默认 Shell 开箱即发 **`OSC 133;A/B/C/D`**、**`OSC 7`**（实时 CWD）与 **`OSC 3008`**（命令上下文栈），直接点亮实时 CWD、退出码角标与 `--last-cmd` 语义读取；
- **标准寻址与能力环境**：每个 PTY（包括普通 `zsh`）自动携带 `$OCTOII_PROC`、`$OCTOII_SESSION`、`$OCTOII_NODE`、`$OCTOII_SOCK`、`$OCTOII_TOKEN`；
- **显式自愿的 `octoii skill setup` 与无副作用诊断 `octoii skill status`**：
  - 向标准开放路径安装 Octoii 的 `SKILL.md`（教外部 Agent 使用 `octoii` CLI 编排与跨 Session 协作）及可选**非阻塞** SessionStart 位置提示（仅在 `$OCTOII_PROC` 非空时生效，外部环境零影响）；
  - `octoii skill status` 精确报告 6 种状态：`current` / `outdated` / `missing` / **`foreign`**（用户自建同名文件，**非显式 `--force` 绝不覆盖**）/ `unreadable` / `unsupported`；
- 配合开放终端协议 **`OSC 7501`（状态）** 与 **`OSC 7577`（带签名恢复）**，无论用户是在普通 Shell 里手敲外部 CLI，还是通过 `Preset` 派生，体验 100% 一致。

---

## 5. 默认权限、多目录挂载与用户态 Worktree 语法糖

1. **高自治默认（Ring 0 物理沙箱 + Vault + Budget 兜底）**：
   - 人类新建主会话默认 **`AccessMode::Auto`**（在挂载目录沙箱边界内默认自由读写执行，消除无效确认弹窗；密钥与挂载外目录仍由 Ring 0 物理锁死）；
   - 父 Agent 派生子 Agent 默认**直接继承 `parent.access`**（服从 Ring 0 单调衰减 `child <= parent`）；审阅/调研任务通过 Preset 或 `--access read-only` 显式收窄。
2. **多目录 `FsScope` 与用户态 `--worktree` 语法糖**：
   - 日常单目录 `--cwd <dir>` 自动生成 `mounts = [(dir, rw)]`；多仓库联动直接传多个 `--mount <path:ro|rw>`；
   - `octoii spawn --worktree` 为纯 Ring 3 便利封装：调用系统 `git worktree add`（或后续 `jj workspace add`），自动拼装隔离目录及其 `.git/worktrees/<id>` / `.git/objects` 挂载进 `FsScope` 后调 Ring 0 `proc.spawn`，既保留一键并发写隔离的顺手体验，又不向 Ring 0 引入一行 VCS 代码。

---

## 6. 内置 `octoii agent`（一等 Ring 3 PTY TUI 公民）

基于 `octoii-ai` 实现，作为 `octoii-cli` 的一等子命令 **`octoii agent`**，运行在普通 `proc.spawn(io: Pty)` 中，与外部 CLI 100% 同构：

- **Normal Scrollback 流式 TUI**：底部紧凑输入行 + 上方自然滚动输出（不吞掉滚动缓冲），与 §3.4 可选 Ring 3 结构化 CLI 包装器共享同一套输出与 `OSC 7900 / 7901` 发射模块，原生兼容服务端持久 scrollback、移动端触控滑动与 `octoii read`。
- **一等模型与推理控制**：原生支持 `--model`、`--effort low|medium|high|max`、`--oneshot "<prompt>"`、`--resume` 以及运行中斜杠命令 `/model`、`/effort`、`/mode`、`/compact`、`/clear`。
- **密钥绝对隔离**：所有模型 API 请求经 Ring 0 **`vault.proxy`** 转发并由内核代注凭证，`octoii agent` 进程内存与环境中永不存在真实 API Key。
- **极简核心工具集**：仅内置 5 个本地基础工具（`read` / `edit` / `write` / `search` / `bash`；在 `AccessMode::ReadOnly` 下自动隐藏 `edit`/`write` 工具以消除无效 `EPERM` 试错轮次；派生不可信工具子进程前自动剥离 `OSC7901_TOKEN` 与 `OSC7577_TOKEN` 防伪造）；海量外部/MCP 工具按需经 Ring 3 `CodeMode`（[RFC-0004](0004-services-and-extensibility.md)）发现调用；多 Agent 编排直接复用 `octoii` CLI。
- **全套开放协议与生态标准满配**：
  - 原生按目录树加载 **`AGENTS.md`** 与渐进式披露的 **`SKILL.md`**（启动仅载入 `name + description`，命中按需展开全文）；
  - 原生发射 **`OSC 7501`**（含 `state`、`kind`、`progress`、`message`、层级 `id`）、**`OSC 7577`**（带签名安全恢复）、**`OSC 7900`**（`badge` / `region` / `prompt`）、**`OSC 7901`**（`OSC7901_TOKEN` 验签多气泡消息）、**`OSC 8`**（可点击源码链接）、**`OSC 2`**（动态任务标题）并响应 **`DEC Mode 2026 / 2027 / 2031 / 2004`**；
  - 权限交互一致性：显式设为 `Ask` 时，交互态在 TUI 内询问并同步发 `OSC 7501 state=blocked:kind=permission`；仅在 `--oneshot` 无头后台模式下发 Ring 0 `ask.request`；
  - 对话历史存入所属 `Session` 加密存储（支持 `--resume`、`octoii sync` 与全文检索），**存储归加密日志，呈现归 PTY 字节流，彻底零双轨 UI**。
