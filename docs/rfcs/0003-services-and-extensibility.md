# RFC-0003：Ring 3B 系统服务与零 SDK 扩展规范

- **状态**：Approved（Ring 3B 系统服务定稿规范）
- **前置规范**：[RFC-0001：微内核规范](0001-microkernel.md) · [RFC-0002：用户态 CLI、逻辑布局与 Agent 托管](0002-userland-cli-and-agents.md)
- **定位**：定义运行在 Ring 0 原语之上的 6 个正交系统服务——**托管 MCP 与 `CodeMode`（工具爆炸治理）**、**受控浏览器外设**、**`Schedule` 定时与事件触发器**、**纯文本同步目录与零 SDK 扩展**、**隧道转发与可选可观测性导出**，以及**会话级零信任协作（`octoii share`）与外部消息桥接器（Channel Bridge / 团队与家庭 Bot）**。

---

## 0. 设计原则

1. **纯 Ring 3 消费者**：本规范定义的全部服务只消费 [RFC-0001](0001-microkernel.md) 暴露的 Ring 0 原语（`proc.spawn(io: Pipe | Pty, secret_refs)`、`vault.proxy`、`proc.send`、`events.watch`、`ask.request`、`node.sync`），不绕后门修改内核状态。
2. **单二进制内置，逻辑严格隔离**：托管 MCP 代理、`CodeMode`、`Schedule` 与文本同步编译进 `octoii-daemon` 单二进制运行；外部 MCP Server 与浏览器外设作为物理隔离的独立 `Pipe` 子进程运行。
3. **零私有插件 SDK**：绝不引入 Lua、Node、Bun 或私有 TS 插件框架；扩展全部建立在纯文本声明、开放标准 `SKILL.md` 与标准 MCP/CLI 之上。

---

## 1. 托管 MCP（Stdio + Streamable HTTP）与 `CodeMode`

### 1.1 托管 MCP 传输、池化与安全隔离
Ring 3 工具总线统一代理用户与工作区声明的外部 MCP Server：
- **Stdio MCP（按作用域池化复用 + 闲置回收）**：通过 Ring 0 `proc.spawn(io: Pipe, FsScope, secret_refs)` 启动，密钥由内核 Vault 直接注入隔离进程并对输出做防回显过滤；同 `(Session, CapabilityScope)` 下多 Agent 复用同一健康池化实例，配合 `idle_ttl` 自动回收，避免 4 个 Agent 拉起 4 份重型 MCP 进程；
- **Streamable HTTP MCP（POST + SSE + 标准 OAuth 2.1）**：经 Ring 0 `vault.proxy` 代注凭证并校验目标域名白名单转发，真实 API Key / Token 永不离开 Ring 0 Vault；内置标准 MCP **OAuth 2.1 授权与无感刷新流**（通过本地回调或 `ask.request` 完成授权，`refresh_token` 托管在 Ring 0 Vault 自动续期）；
- **声明式工具策略（`policy`）**：支持极简三态（`allow | ask | deny`）；遵循高自治默认原则，默认 `allow`，仅对用户或仓库显式标记的高危外部写工具触发 `ask.request(Confirm, digest)` 或硬拒绝；
- **仓库级安全线**：工作区 `.octoii/octoii.jsonc` 新声明或变更的 MCP 必须经用户一次性 `ask.request(Confirm, digest)` 显式批准后方可执行。

### 1.2 `CodeMode`（专治外部/MCP 工具数量爆炸）
- **职责边界**：保留 `octoii-script`（QuickJS-ng 确定性步数/内存沙箱），专门解决接入数十至数百个外部 MCP 工具时全量 schema 撑爆上下文的问题；
- **对外两层入口**（同时服务内置 `octoii agent` 与所有外部 CLI）：
  - 轻量直调：`octoii tool search <query>` / `octoii tool call <tool-id> <json>`；
  - 工具爆炸治理：`search_tools(query)`（按需检索授权工具 schema）+ `execute(js)`（在有界确定性沙箱内并发调用、过滤、聚合结果），经 `octoii exec "<js>"` 与 **`octoii exec --proc-mcp`**（将上百个外部工具压缩成极简 2-tool Stdio MCP 暴露给任意外部 CLI，立省 95% 上下文）对外提供；
- **Durable 断点续跑与超大输出防爆**：脚本内任意受控工具命中 `policy = ask` 时，由 `CodeModeJournal` 原子持久化挂起并发出 `ask.request(Confirm, digest)`；人类在任一在线端裁决后按**确定性调用序号重放缓存**恢复——已结算的前序工具调用直接返回落盘结果，绝不重复触发副作用；单次工具返回超大响应（如数 MB JSON/DOM）自动截断落盘为 **`Session` `Artifact`** 并向沙箱返回摘要与指针，防止撑爆 QuickJS 内存与 LLM 上下文。

---

## 2. 受控浏览器外设（`octoii-browser`）

不作为 Ring 0 内核特例，而是作为**自带租约与人类接管席位的标准托管 Stdio MCP Server**，对上层暴露统一工具面（`mcp.browser.*` 与薄命令 `octoii browser ...`），底层支持两种互补运行模式：

- **模式 A：`attach`（附着用户已登录浏览器——本机桌面高频首选，零重复登录）**：
  - 经浏览器官方受控调试通道（如原生远程调试授权 / 轻量扩展桥）直接附着用户日常浏览器，免去 SSO、2FA、Passkey 与扫码的重复登录；
  - **四道安全护栏（顺手但不裸奔）**：① 显式开启与首次授权（**绝不静默拷贝或偷读浏览器磁盘 Profile 目录与系统钥匙串**）；② **Tab 租约隔离（Tab-Scoped Lease）**——默认仅操作由 Octoii 打开或用户显式授权的标签页，绝不乱翻用户已有私密标签页；③ 支持域名级 `blocked_origins`（如网银/支付/密码管理器）与敏感写动作 `policy: ask`；④ Session 结束仅关闭租约标签页，绝不强杀用户日常浏览器。
- **模式 B：`managed`（托管沙箱浏览器——远端 Linux / 无人值守 `Schedule` / 家庭隔离默认）**：
  - 经 `proc.spawn(io: Pipe)` 启动在最严外层沙箱（无 Workspace、无 `$HOME`、无 Keychain，允许经宿主机显式 `upstream_proxy` 受控出网），支持 **Named Persistent Profiles**（如 `default` / `work` / `family`）持久保留独立登录态并按 `Session` 显式授权绑定；
  - 远端无头节点遇到验证码/扫码时，提供低帧率交互画面推流与点击/输入回传供人类接管（仅对具备该 `Session` `APPROVE` 能力的 `Principal::Actor` 开放，零暴露浏览器调试端口，内存缓冲用后即清）。
- **统一下载与回收契约**：两种模式下由浏览器触发的下载文件一律收口为 **`Session` `Artifact`**（绝不静默污染宿主机 `~/Downloads`）；级联 `proc.stop` 或 Session 清理自动释放租约标签页并回收托管子进程。

---

## 3. `Schedule`（定时与事件触发器）

收敛为纯粹的 Unix `cron` + `events.watch` 消费者：
- **两类触发源**：
  - **时间触发**：标准 `cron` 表达式或固定 `interval`；
  - **事件触发**：订阅 Ring 0 `events.watch`（如 `proc.exited`、`node.synced`），内置最大链深与冷却期防止递归死循环；
- **极简动作收敛**：触发后只执行两个 Ring 0 原语——`proc.spawn`（如起 `octoii agent --oneshot` 或沙箱脚本）或 `proc.send`（向指定 `Session` 持久化队列投递任务）；
- **无人值守防失控护栏**：
  - **防重入堆积**：支持 `overlap: skip | queue`（默认 `skip`，上次未结束不堆叠新任务）；
  - **硬预算上限**：强制配置单次 `timeout` 与 `Budget`（防半夜失控循环烧干额度）；
  - **Unix 风格静默降噪通知**：支持 `notify: on-change | on-error | always`（默认 `on-change` / `on-error`）——`on-change` 基于本次输出摘要的 **`blake3` 哈希比对**，或尊重任务显式退出码 / `OSC 7501` 静默标记，无异常不打扰手机；
- **Durable 与背压保护**：调度游标、下次触发时间与幂等去重键原子落盘 `octoii-storage`；休眠错过触发按配置决定补跑或跳过，重启绝不重复双发；同时监听 Ring 0 **`node.pressure`**，宿主机处于 `Elevated / Critical` 压力时自动退避延后低优定时任务；工作区声明的 Trigger 同样须经首次 `ask.request` 批准。

---

## 4. 纯文本同步目录（`Synced Home`）与零 SDK 扩展

### 4.1 人类意图纯文本目录（经 `node.sync` / `octoii sync` 跨节点 E2EE 同步）

```text
~/.octoii/
├── local.jsonc                   # 【不同步】本机专属覆写：本机代理/路径/硬件预算/单机 MCP 开关
└── home/                         # 【E2EE 跨机同步】
    ├── octoii.jsonc              # 只读声明式装配：presets · mcp · triggers · policy · actions(⌘K)
    ├── MEMORY.md                 # 极薄总索引（新 Agent 启动冻结前 150 行 / 8 KiB）
    ├── memory/
    │   └── <topic>.md            # 按主题拆分的长期记忆（渐进式按需读取，大幅降低多端同步冲突）
    └── skills/
        └── <name>/
            └── SKILL.md          # 开放标准 Agent Skills（渐进式披露，可附参考文档/脚本）
```

- **本机覆写与跨机同步解耦**：`~/.octoii/local.jsonc` 永不参与 `node.sync`，按确定性规则叠加在同步的 `home/octoii.jsonc` 之上，解决 macOS 与 Linux 服务器代理端口、本地路径与硬件配额不同的痛点；
- **只读解析与热重载**：内核/服务仅解析、校验与热重载纯文本文件，绝不手写保注释编辑器破坏用户 dotfiles；
- **冲突安全**：跨设备并发编辑基于修订号检测，产出显式冲突副本，删除留 Tombstone，绝不静默覆盖；
- **声明式快捷键与 `⌘K` Action**：允许在 `octoii.jsonc` 的 `actions` 中声明自定义 `⌘K` 条目与快捷键，动作仅绑定端侧布局指令或调用 `octoii spawn / send / exec`，零脚本引擎负担。

### 4.2 零 SDK 扩展包（`octoii ext install <repo>`）
- 扩展包不含任何私有运行时，本质是一个标准目录，打包 `skills/` + 可选 `presets` / `mcp` / `triggers` / `actions` 声明片段；
- **供应链安全锁（Pinning）**：安装强制锁定精确 **Git commit / 内容哈希摘要** 并在安装前展示完整清单经人类确认；升级必须显式执行并展示变更 diff，绝不后台静默拉取上游最新分支执行，全部复用上述沙箱、Vault 与策略护栏。

---

## 5. 隧道端口/Socket 转发与可选可观测性

- **`octoii forward`（TCP & Unix Socket 双向隧道转发）**：复用 Ring 0 `Node` 已有加密通道（E2EE QUIC / WSS / `ssh://`）提供断网自动重连的 `-L` / `-R` 转发，支持 TCP 端口（预览远端 Web 服务）与 Unix Socket（跨机安全桥接本机受管外设），全程零裸露监听端口。
- **可选 OpenTelemetry（OTLP）导出**：默认关闭；开启后作为纯只读消费者订阅 `events.watch` 与 `node.metrics`，将宿主机压力、整棵 `Proc` 子树 OS 资源、4 状态变迁、`OSC 133` 命令耗时、`OSC 7580 meta` 与 `ProcSummary` 导出至标准 OTLP 后端，直接复用开源监控与成本分析生态。

---

## 6. 会话级零信任协作（`octoii share`）与外部消息桥接（Channel Bridge）

完全构建在 Ring 0 的 **`Actor(ActorId)` + 单 `Session` `Capability Grant` + `APPROVE`** 之上，零云端账号、零内核特例：

### 6.1 `octoii share`（团队结对与家庭共享）
- **团队结对**：`octoii share <session> --read-only|--writable [--ttl 2h]` 签发仅绑定单个 `Session` 的 E2EE 邀请链接（`octoii://join?...`）；协作者接入后只可见该 `Session`，共享 `proc.attach` 输入与 `Size Owner` 排队机制，随时 `octoii share revoke` 断权；
- **家庭共享中枢**：在常驻家庭主机（Mac mini / NAS）上创建绑定独立目录与家庭 MCP/Skill 的「家庭 `Session`」，向家人设备 `ActorId` 授予长期差异化 `Grant`（如配偶 `READ|SEND|APPROVE`，孩子/长辈 `READ|SEND`），与主人的私人代码 `Session` 及本机 Vault 物理隔离。

### 6.2 Channel Bridge（家庭 / 团队 Bot 外设）
- 与托管 MCP、浏览器外设 100% 同构：运行在 Ring 0 **`proc.spawn(io: Pipe, secret_refs)`** 中的独立无头桥接进程（连接微信、飞书、Telegram、WhatsApp、iMessage 或语音网关，Bot Token 托管在 Ring 0 Vault）；
- **严格发信人白名单与路由**：每个群聊/私聊在配置中显式绑定目标 `Session` 与外部账号 → `ActorId` 白名单映射；**未在白名单内的陌生发信人由 Bridge 在入口静默丢弃（绝不进入 `proc.send`）**，并内置速率限制与群聊连发碎消息自动 `coalesce` 合并；
- **iMessage 式多气泡回复与安全闭环**：
  - 获白名单映射的消息携带受限 `Grant`（仅限该 `Session` 的 `READ|SEND`，绝无 `SPAWN`/`VAULT`/`ADMIN`）调用 **`proc.send`**（自动署名 `[from: <actor> msg:<msg_id>]`）；
  - Bridge 订阅 **`events.watch`**，优先消费 **`OSC 7580 ; type=reply`**（由内置 `octoii agent` 原生发射，或由任意外部 CLI / Shell 经 `octoii reply` 一行发射）：单轮任务可按进度发出 **0、1 或多条独立对话气泡**，支持 `reply_to` 在群聊中精准引用对应成员消息、`id` 幂等去重或原地编辑更新，以及 `artifact=<blake3>` 附带长文/图片/文件，**内部思考、Spinner 与调试日志 100% 留在 PTY 绝不刷进群聊**；
  - 对未发射 `type=reply` 的传统 CLI，自动降级为本轮进入 `Idle/Done` 时提取最后一段 `block(type=turn)` 作为单条回复；Bridge 内置单轮气泡条数与速率上限（超限自动合并防刷屏封号）；
  - 若触发高危动作发出 `ask.request`，Ring 0 仅推送给持有 `APPROVE` 权限的管理员手机裁决，主人随时可在原生 Octoii App 中打开该 `Session` 的完整 PTY 实时监看或接管。
