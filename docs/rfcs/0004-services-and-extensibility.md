# RFC-0004：Ring 3B 系统服务与零 SDK 扩展规范

- **状态**：Approved（Ring 3B 系统服务定稿规范）
- **前置规范**：[RFC-0000：基础公开协议栈](0000-open-terminal-protocols.md) · [RFC-0001：自定义开放终端语义与签名消息协议](0001-terminal-semantics-and-message-protocol.md) · [RFC-0002：微内核规范](0002-microkernel.md) · [RFC-0003：用户态 CLI、逻辑布局与 Agent 托管](0003-userland-cli-and-agents.md)
- **定位**：定义运行在 Ring 0 原语之上的 6 个正交系统服务——**托管 MCP 与 `CodeMode`（工具爆炸治理）**、**受控浏览器外设**、**`Schedule` 定时与事件触发器**、**纯文本同步目录与零 SDK 扩展**、**隧道转发与可选可观测性导出**，以及**会话级零信任协作（`octoii share`）与外部消息桥接器（Channel Bridge：Telegram / Discord / Slack）**。

---

## 0. 设计原则

1. **纯 Ring 3 消费者**：本规范定义的全部服务只消费 [RFC-0002](0002-microkernel.md) 暴露的 Ring 0 原语（`proc.spawn(io: Pipe | Pty, secret_refs)`、`vault.proxy`、`proc.send`、`events.watch`、`ask.request`、`node.sync`），不绕后门修改内核状态。
2. **单二进制内置，逻辑严格隔离**：托管 MCP 代理、`CodeMode`、`Schedule` 与文本同步编译进 `octoii-daemon` 单二进制运行；外部 MCP Server 与浏览器外设作为物理隔离的独立 `Pipe` 子进程运行。
3. **零私有插件 SDK**：绝不引入 Lua、Node、Bun 或私有 TS 插件框架；扩展全部建立在纯文本声明、开放标准 `SKILL.md` 与标准 MCP/CLI 之上。

---

## 1. 托管 MCP（Stdio + Streamable HTTP）与 `CodeMode`

### 1.1 托管 MCP 传输、池化与安全隔离
Ring 3 工具总线统一代理用户与工作区声明的外部 MCP Server：
- **Stdio MCP（按作用域池化复用 + 崩溃熔断）**：通过 Ring 0 `proc.spawn(io: Pipe, FsScope, secret_refs)` 启动，密钥由内核 Vault 直接注入隔离进程并对输出做防回显过滤；同 `(Session, CapabilityScope)` 下多 Agent 复用同一健康池化实例并按 `idle_ttl` 自动回收；强制单次调用超时（默认 30s）与连续崩溃指数退避/熔断降级（绝不拖垮 `octoii-daemon`）；
- **Streamable HTTP MCP（POST + SSE + 标准 OAuth 2.1）**：经 Ring 0 `vault.proxy` 代注凭证并校验目标域名白名单转发，真实 API Key / Token 永不离开 Ring 0 Vault；内置标准 MCP **OAuth 2.1 授权与无感刷新流**（通过本地回调或 `ask.request` 完成授权，`refresh_token` 托管在 Ring 0 Vault 自动续期）；
- **防 Rug-Pull 投毒与声明式策略**：
  - 缓存每个已批准 MCP 的 `tools/list` schema **`blake3` 指纹**——若外部/远端 MCP 静默篡改工具描述或参数定义，自动标记 `schema_changed` 并在执行前触发 `ask.request(Confirm, digest)` 重新确认；
  - 工具策略支持极简三态（`allow | ask | deny`），默认 `allow`（高自治），仅高危外部写工具触发 `ask.request` 或硬拒绝；工作区 `.octoii/octoii.jsonc` 新声明或变更的 MCP 须经用户首次 `ask.request(Confirm, digest)` 批准。

### 1.2 `CodeMode`（专治外部/MCP 工具数量爆炸）
- **职责边界**：保留 `octoii-script`（QuickJS-ng 确定性步数/内存沙箱），专门解决接入数十至数百个外部 MCP 工具时全量 schema 撑爆上下文的问题；
- **对外两层入口**（同时服务内置 `octoii agent` 与所有外部 CLI）：
  - 轻量直调：`octoii tool search <query>` / `octoii tool call <tool-id> <json>`；
  - 工具爆炸治理：`search_tools(query)`（按需检索授权工具 schema）+ `execute(js)`（在有界确定性沙箱内并发调用、过滤、聚合结果），经 `octoii exec "<js>"` 与 **`octoii exec --proc-mcp`**（将上百个外部工具压缩成极简 2-tool Stdio MCP 暴露给任意外部 CLI，立省 95% 上下文）对外提供；
- **真确定性 Durable 断点续跑与超大输出防爆**：脚本内任意受控工具命中 `policy = ask` 时，由 `CodeModeJournal` 原子持久化挂起并发出 `ask.request(Confirm, digest)`；QuickJS-ng 沙箱内用 Journal 种子冻结确定性 `Date.now()` / `Math.random()`，人类裁决后重放时严格校验 **`(call_index, tool_id, args_digest)`**——已结算前序调用直接返回缓存结果绝不重跑，若发生分支漂移立返 `EREV_CONFLICT` 安全中止；单次工具返回超大响应自动截断落盘为 **`Session` `Artifact`** 并向沙箱返回摘要与指针，防止撑爆沙箱内存与 LLM 上下文。

---

## 2. 受控浏览器外设（直接集成 `octoii-browser`）

直接以第一方独立基础设施 **`octoii-browser`** 作为标准托管 Stdio MCP Server（零内核特例），经统一的 **6 个 MCP 工具**（`browser.open` / `browser.observe` / `browser.act` / `browser.handoff` / `browser.close` / `browser.list`）与薄命令 `octoii browser ...` 服务所有 Agent，支持 `--backend auto | user | host` 双后端无缝切换：

- **后端 A：`UserBrowser`（`--backend user`，本机桌面高频首选，复用用户已登录浏览器）**：
  - 通过 Chromium 扩展 + 同 UID `0600` Unix Socket Native Messaging 守护进程，按单标签页租借用户日常浏览器（Chrome / Arc / Brave / Edge）的已有登录态，彻底免去 SSO、2FA、Passkey 与重复扫码；
  - **强隔离安全契约**：① 用户显式点击 **Lend this tab** 或配置精确 **Allowed sites / `OriginGrants`**（绝不静默读取浏览器磁盘 Profile 或系统钥匙串）；② Agent 自建标签页归入折叠的 **Octoii Agents** 分组并闲置自动关闭，关闭租借标签页仅归还用户绝不强杀浏览器；③ 扩展与本地引擎双端强制 CDP 白名单、剥离原始 HTTP 头与响应体，**未授权跨源导航自动撤销租约**，严禁任意页内 `Eval`；④ 触发 `handoff` 时自动分离 Chrome 调试器交还人类操作，完成后点击 **Continue** 重新挂接。
- **后端 B：`Host`（`--backend host`，远端 Linux / 无人值守 `Schedule` / 家庭隔离默认）**：
  - 经 Ring 0 `proc.spawn(io: Pipe)` 在最严外层沙箱中启动独立无头浏览器（支持 `octoii-browser install-browser --if-missing` 校验安装），默认每会话隔离上下文，亦支持独占文件锁保护的 **Named Persistent Profiles（`--profile work`）**；
  - 内置**鉴权回环出口代理**（逐请求校验解析后的落地 IP，默认拒绝内网/回环除非显式 `--allow-loopback-port` / `--allow-private-network`，并兼容宿主机 `upstream_proxy`）；支持显式 `--allow-upload-dir`（防符号链接越界）、`--owner-session` + `--max-tabs-per-session`（默认 8）、`--approve-eval-digest`（任意 Eval 须经操作者预批准摘要）、以及落盘 `idempotency_key` 回执。
- **双通道特权控制面（`--control-fd <fd>` 与 Ring 0 无缝咬合）**：
  - `octoii-daemon` 拉起 `octoii-browser` 时创建 `AF_UNIX` `SOCK_STREAM` socketpair，一端经 `--control-fd` 传入隔离进程（校验同 UID、`O_CLOEXEC`、EOF 自动回收），另一端仅由受信任的 daemon/控制面持有，**对 Agent 的 MCP stdio 通道 100% 不可见**；
  - 经该特权控制面统一支撑：① **远端人类接管推流**（有界 4 帧队列 + 人类输入回传，仅对具备 `APPROVE` 能力的 `Actor` 开放）；② **零明文凭证注入（`InspectForms` + 擦除缓冲 `secret-fill` + 操作端 1Password/Bitwarden 适配器）**，注入敏感输入后自动屏蔽 Agent 截图与原生自动填充值；③ **虚拟 Passkey 认证器**（`--passkey-vault external` 直连 Ring 0 Vault 托管私钥，单次断言消费即撤除）；④ **实时 `SubscribeAudit` 与轮转 JSONL 审计日志**。
- **紧凑观测、并发隔离与统一产物**：`browser.observe` 默认输出带稳定可点击 `ref` 的紧凑 **`viewport` 无障碍树**（亦支持 `markdown` / `full_page` / 标注截图），大幅省 Token；多 Agent 并发按 **Per-`Proc` 独立 Tab 租约** 隔离互不踩踏；支持 `allowed_origins` / `blocked_origins` 策略；截图（`--artifact-dir`）与下载（`--download-dir`，带 BLAKE3 摘要）统一收口为 **`Session` `Artifact`**，绝不污染宿主机 `~/Downloads`。

---

## 3. `Schedule`（定时与事件触发器）

收敛为纯粹的 Unix `cron` + `events.watch` 消费者（配套 CLI `octoii schedule ls | run <name> | pause | history <name>`）：
- **两类触发源**：
  - **时间触发**：标准 `cron` 表达式或固定 `interval`，显式支持 **IANA 时区 `tz`**（如 `Asia/Shanghai`，避免 UTC 服务器 8 小时漂移）；
  - **事件触发**：订阅 Ring 0 `events.watch`（如 `proc.exited`、`node.synced`），内置最大链深与冷却期防止递归死循环；
- **极简动作收敛**：触发后只执行两个 Ring 0 原语——`proc.spawn`（如起 `octoii agent --oneshot` 或沙箱脚本）或 `proc.send`（向指定 `Session` 持久化队列投递任务）；
- **无人值守防失控护栏**：
  - **防重入堆积**：支持 `overlap: skip | queue`（默认 `skip`，上次未结束不堆叠新任务）；
  - **硬预算与连续失败熔断**：强制配置单次 `timeout` 与 `Budget`；同一触发器连续失败 N 次（如 5 次）自动暂停并仅发 **1 条** 熔断告警，绝不整夜重复重试烧空额度；
  - **Unix 风格静默降噪与夜间免打扰**：支持 `notify: on-change | on-error | always`（`on-change` 基于输出摘要 **`blake3` 哈希比对**或任务退出码/`OSC 7501` 静默标记）及可选 **`quiet_hours`**（非严重通知延至次日汇总）；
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

- **防跨仓库记忆投毒与明文密钥自检**：
  - `~/.octoii/home/` **绝不自动以 `rw` 挂载进普通项目 `FsScope`**；`octoii.jsonc` 与 `skills/` 严禁被 Agent 自动改写；Agent 更新 `memory/<topic>.md` 仅走受信任会话的受控记忆通道（带单文件上限与审计），杜绝恶意仓库 Prompt Injection 污染全局跨机记忆；
  - `node.sync` 与热重载前执行轻量明文密钥扫描，拦截误写入纯文本配置/记忆的 API Key 并提示改存 Ring 0 Vault `secret_ref`。
- **本机覆写与跨机同步解耦**：`~/.octoii/local.jsonc` 永不参与 `node.sync`，按确定性规则叠加在同步的 `home/octoii.jsonc` 之上，解决 macOS 与 Linux 服务器代理端口、本地路径与硬件配额不同的痛点；
- **只读解析与 OS 零轮询热重载**：通过 OS 原生文件监听（macOS `FSEvents` / Linux `inotify`）零轮询监控 `~/.octoii/home/` 与 `local.jsonc`，50ms 内完成校验热重载并触发 `node.sync` 增量同步；绝不手写保注释编辑器破坏用户 dotfiles；
- **冲突安全**：跨设备并发编辑基于修订号检测，产出显式冲突副本，删除留 Tombstone，绝不静默覆盖；
- **声明式快捷键与 `⌘K` Action**：允许在 `octoii.jsonc` 的 `actions` 中声明自定义 `⌘K` 条目与快捷键，动作仅绑定端侧布局指令或调用 `octoii spawn / send / exec`，零脚本引擎负担。

### 4.2 零 SDK 扩展包（`octoii ext install <repo>`）
- 扩展包不含任何私有运行时，本质是一个标准目录，打包 `skills/` + 可选 `presets` / `mcp` / `triggers` / `actions` 声明片段；
- **供应链安全锁（Pinning）**：安装强制锁定精确 **Git commit / 内容哈希摘要** 并在安装前展示完整清单经人类确认；升级必须显式执行并展示变更 diff，绝不后台静默拉取上游最新分支执行，全部复用上述沙箱、Vault 与策略护栏。

---

## 5. 隧道转发、远端安全签名代理与可选可观测性

- **`octoii forward`（TCP & Unix Socket 安全转发）**：直接复用 `octoii-tunnel` 的 **`octoii-tunnel-tcp`**（`ALPN: octoii-tunnel/tcp/v1`，基于显式命名服务/目标白名单的 `TcpForwardHandler` + `LocalTcpBridge`，绝非开放任意目标 SSRF 代理）及 `ssh://` 通道，提供断网自动重连的 `-L` / `-R` 转发与可选 `octoii-tunnel-h3` 本地 Web 预览：
  - 严格门禁：仅对具备 `REMOTE`（及端口/UDS 白名单或 `ADMIN`）的 `Actor` 开放，绝不向 `octoii share --read-only` 访客或不可信子进程放行；
  - `-L` 默认仅绑定 **`127.0.0.1`** 回环地址（除非显式 `--bind`），全程零公网裸露监听端口。
- **按次审批门禁的远端签名代理（替代危险的 `ssh -A`）**：当远端服务器上的 `Proc` 需要执行 Git 签名或 SSH 认证时，严禁裸转发 `SSH_AUTH_SOCK` 将整把私钥签名权暴露给远端主机；通过 Ring 3 签名代理经 `octoii/v1` 将待签摘要路由回操作端，触发 Ring 0 `ask.request(Confirm, digest)` 逐次核验后由本机硬件密钥库完成单次签名，私钥永不离开本机 Secure Enclave。
- **可选 OpenTelemetry（OTLP）导出**：默认关闭；开启后作为纯只读消费者订阅 `events.watch` 与 `node.metrics`，将宿主机压力、整棵 `Proc` 子树 OS 资源、4 状态变迁、`OSC 133` 命令耗时、`OSC 7900 badge` 与 `ProcSummary` 导出至标准 OTLP 后端，直接复用开源监控与成本分析生态。

---

## 6. 会话级零信任协作（`octoii share`）与外部消息桥接（Channel Bridge）

完全构建在 Ring 0 的 **`Actor(ActorId)` + 单 `Session` `Capability Grant` + `APPROVE`** 之上，零云端账号、零内核特例：

### 6.1 `octoii share`（团队结对与家庭共享）
- **团队结对**：`octoii share <session> --read-only|--writable [--ttl 2h]` 签发仅绑定单个 `Session` 的 E2EE 邀请链接（`octoii://join?...`）；协作者接入后只可见该 `Session`，共享 `proc.attach` 输入与 `Size Owner` 排队机制，随时 `octoii share revoke` 断权；
- **家庭共享中枢**：在常驻家庭主机（Mac mini / NAS）上创建绑定独立目录与家庭 MCP/Skill 的「家庭 `Session`」，向家人设备 `ActorId` 授予长期差异化 `Grant`（如配偶 `READ|SEND|APPROVE`，孩子/长辈 `READ|SEND`），与主人的私人代码 `Session` 及本机 Vault 物理隔离。

### 6.2 Channel Bridge（一等官方聚焦 Telegram / Discord / Slack，保持开放可扩展）
- **一等官方三渠道（100% 官方 API、纯出站长连、零公网 IP 与零封号风险）**：
  - **Telegram**（Bot API Long Polling，家庭/个人首选）、**Discord**（Gateway WebSocket，多频道天然对应多 Session）、**Slack**（Socket Mode WebSocket，研发团队首选）——三者均可直接运行在家庭 NAT 后的 Mac mini / NAS / 笔记本上，无需公网域名与反向代理；
  - 与托管 MCP、浏览器外设 100% 同构：运行在 Ring 0 **`proc.spawn(io: Pipe, secret_refs)`** 中的独立无头桥接进程（Bot Token 托管在 Ring 0 Vault）；社区亦可基于同一 `Pipe + proc.send + events.watch` 契约零改动扩展其他渠道；
- **严格发信人白名单、群聊触发策略与入站富媒体**：
  - 每个群聊/频道/私聊在配置中显式绑定目标 `Session` 与外部 `user_id` → `ActorId` 白名单映射；**未在白名单内的陌生发信人由 Bridge 在入口静默丢弃（绝不进入 `proc.send`）**；
  - 私聊默认 `always` 触发；**群聊/频道默认 `mention_or_reply`**（仅 `@Bot` 或引用回复 Bot 消息时触发，平时安静零消耗），同时在 Bridge 内存保留最近 N 条群聊被动语境环供触发时附带背景，并内置速率限制与连发碎消息自动 `coalesce` 合并；
  - 入站图片、文件与语音条由 Bridge 经 Ring 0 **`artifact.put`** 落盘并物化至 `$OCTOII_ATTACHMENTS/` 随 `proc.send` 送入（语音条可配置经 `vault.proxy` 调 STT 转写，或直接以音频 `Artifact` 交给多模态模型）；
- **iMessage 式多气泡回复、平台适配与安全闭环**：
  - 获白名单映射的消息携带受限 `Grant`（仅限该 `Session` 的 `READ|SEND`，绝无 `SPAWN`/`VAULT`/`ADMIN`）调用 **`proc.send`**（自动署名 `[from: <actor> msg:<msg_id>]`）；
  - Bridge 订阅 **`events.watch`**，将 `OSC 7501 state=working` 自动映射为原生“正在输入中”状态，并优先消费**经 Ring 0 `OSC7901_TOKEN` HMAC 验签通过的 `OSC 7901`（详见 [RFC-0001](0001-terminal-semantics-and-message-protocol.md)）**（按 `(proc_instance, id, content_hash)` 幂等去重，未验签序列绝不外发）：
    - 单轮任务可按进度发出 **0、1 或多条独立对话气泡**，按 `to` 精准映射原生线程引用（Telegram `reply_to_message_id` / Discord `message_reference` / Slack `thread_ts`）；
    - 按 `id` + `op=upsert|delete` 原地编辑（内置 **≥ 1s 编辑节流防抖** 避免触发平台限流）或撤回气泡；按 `refs` 直接发图/文件；
    - 遵循各平台字数上限（Discord 2000 字 / Telegram 4096 字 / Slack ~3000 字），超长 CommonMark 正文按段落与代码块边界智能切分（绝不腰斩 ```` ``` ```` 代码块）或转文件附件；
  - 对未发射 `OSC 7901` 的传统 CLI，自动降级为本轮进入 `Idle/Done` 时提取最后一段 `OSC 7900 region(kind=turn)` 作为单条回复；Bridge 内置单轮气泡条数与速率上限；
  - 若触发高危动作发出 `ask.request`，Ring 0 推送给持有 `APPROVE` 权限的管理员手机，并可在 Telegram（InlineKeyboard）/ Discord（Buttons）/ Slack（Block Kit）呈现互动审批卡片（回调强制核验点击者 `user_id` 映射的 `ActorId` 持有 `APPROVE`，越权立返 `EPERM`）；主人随时可在原生 Octoii App 中打开该 `Session` 的完整 PTY 实时监看或接管。
