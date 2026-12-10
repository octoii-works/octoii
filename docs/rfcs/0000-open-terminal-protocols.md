# RFC-0000：基础公开协议栈规范（Open Terminal & Ecosystem Protocols）

- **状态**：Approved（基础公开协议定稿基线）
- **定位**：定义 Octoii Agent OS 全面采纳的**外部公开终端协议与开放生态标准**，以及服务端无头多路复用环境下的统一四分桶处理矩阵与三级安全信任模型。
- **配套扩展**：在绝不污染或魔改本规范外部协议的前提下，我们自定义的两项去品牌开放伴生协议（`OSC 7900` & `OSC 7901`）在 [RFC-0001](0001-terminal-semantics-and-message-protocol.md) 中独立定义。

---

## 0. 协议采纳原则

1. **优先开放标准，绝不重复造轮子**：凡业界已有清晰公开标准的终端能力（状态、签名恢复、Shell 语义、上下文栈、同步帧、字宽、超链接、进度条、Agent 规范与技能），100% 原汁原味实现，绝不擅自往第三方协议号里塞私有字段。
2. **服务端无头多路复用铁律**：在「持久后端 + 多端并发附着」架构下，所有终端控制序列必须经服务端无头 VT 状态机按**四分桶**分类处置，彻底杜绝无头超时卡死、多端重复回包与内存/安全攻击。
3. **穿透嵌套边界的带内总线**：开放终端序列天然穿透 `ssh`、`docker exec`、`kubectl exec` 与多层子 Shell，是所有外部 CLI 与脚本的零 SDK 通用语义通道。

---

## 1. 无头多路复用四分桶处理矩阵

### A. 查询应答类（服务端唯一本地代答，绝不广播给多端）
服务端固定向 PTY 注入标准现代终端能力环境（`TERM=xterm-256color`、`COLORTERM=truecolor`、`TERM_PROGRAM=octoii`），按统一 `TerminalEngine` 能力画像在服务端本地代答以下查询，确保无客户端附着时进程零超时、不降级，多端并发时不产生重复回包：
- **`DA1 / DA2`、`DSR`、`CSI ? u` 与 `DECRQM / DECRPM`（`CSI ? <Ps> $ p`）**：设备属性、光标位置、增强键盘能力与私有模式支持度精准探测（1ms 内本地回复 `Mode 2026 / 2027 / 2031 / 2048` 等模式状态，确保无头启动的现代 CLI 与 Agent TUI 绝不瞎猜降级）；
- **`XTVERSION`（`CSI > 0 q`）**：本地回复 `DCS > | octoii <version> ST`，穿透多层 SSH 仍可准确识别能力；
- **`OSC 10 / 11 / 12 ; ?`、`OSC 4 ; <idx> ; ?`（16/256 色调色板查询）与 `DEC Mode 2031`**：前/背景/光标/调色板颜色查询与深浅色切换通知，服务端缓存最近活跃输入端（`active_client`）上报的主题与调色板（无端时默认暗色），同步追踪 `OSC 104 / 110–112` 重置，彻底消除 `neovim` / `lazygit` / `delta` 无头启动的查色超时；
- **`DEC Mode 1004`（窗格焦点事件 `CSI I` / `CSI O`）与 `DEC Mode 2048`（带内窗口行列+像素尺寸通知 `CSI 48`）**：服务端按多端聚合规则分发焦点事件（仅在在线聚焦端数 `0 → ≥1` 发 `CSI I`、`≥1 → 0` 发 `CSI O`，防多端抖动）；`Mode 2048` 严格受唯一 `size_owner` 门禁控制。

### B. 状态投影类（解析校验 + 持久检查点 + 发射事件）
- **`OSC 7501`（Program Status Protocol）**：完整支持 `state`（`idle|working|blocked|done|error|clear`）、`kind`（`permission|question|auth`）、`progress`（`0..=100`）、`app`、Base64 `msg`/`title` 及最多 8 层/128 字节的层级子任务 `id`；
- **`OSC 7577`（Signed Program Resume Protocol）**：服务端创建 PTY 时注入每进程随机密钥 **`OSC7577_TOKEN`**，严格以常量时间校验末尾 `mac`，解析后**从原始 scrollback/回放字节流中剥离**；冷重启恢复时必须重新施加原沙箱与能力边界；
- **`OSC 3008`（systemd 层次上下文协议）**：解析 `type=shell|command|container|elevate|remote` 嵌套栈、`user` 与 `cmdline`；
- **`OSC 133`（Semantic Shell Integration）**：`A/B/C/D` 边界、`133;C` 的 `cmdline`/`cmdline_url` 与 `133;D` 退出码，同步在 scrollback 中建立语义命令切片索引；**观测到 `OSC 133;D`、`OSC 133;A` 或进程退出时，自动清空残留的前台 `OSC 7501` 与命令级展示状态，根绝僵尸徽章**；
- **`OSC 7` / `OSC 9;9`**（实时 CWD）、**`OSC 0 / 2`**（动态标题）、**`OSC 9;4`**（结构化进度条）、**`OSC 9 / 777 / 99`**（统一通知事件），以及未聚焦限频 **`BEL (\x07)`** 弱提醒兜底。

### C. 安全过滤类（防攻击 / 防 OOM）
- **`OSC 52`（文本剪贴板）与 `OSC 5522`（富剪贴板 / MIME 协议）**：**严禁程序静默窃读系统剪贴板（`OSC 52 ; ?` 与未授权读请求一律丢弃）**；`OSC 52` 仅允许向当前活跃输入端（`active_client`）受限写入；当人类主动粘贴图片/富文本时，若目标支持 `OSC 5522` 则受控投递 `image/png` 等 MIME 粘贴事件（穿透 SSH 亦可贴图），老 CLI 自动回落至 `artifact.put` → `$OCTOII_ATTACHMENTS/` → `Mode 2004` 路径注入；
- **未验签受限序列丢弃**：所有未通过 `mac` 校验的 `OSC 7577`（及 [RFC-0001](0001-terminal-semantics-and-message-protocol.md) 中的非法 `OSC 7901`）一律静默丢弃；
- **ECMA-48 跨块缓冲与单帧硬上限**：所有 OSC 解析器支持跨 `read()` 块缓冲，遇 `CAN (0x18)` / `SUB (0x1A)` 或超单帧字节上限（16 KiB）立即安全中止丢弃，防止畸形未闭合序列撑爆内存。

### D. 表现透传类（直透原生 `TerminalEngine` 渲染）
- **`DEC Mode 2026`**（Synchronized Output 原子帧同步，服务端按 `BSU..ESU` 整帧合批下发并加 32ms 防卡死超时，彻底消除重绘撕裂与碎包带宽）；
- **`DEC Mode 2027`**（Grapheme Cluster Mode，确保服务端无头 VT 与端侧渲染引擎对中文/Emoji/ZWJ 列宽计算 100% 一致，根绝光标错位）；
- **`DEC Mode 1006`**（SGR 扩展鼠标模式，彻底解决 4K / 超宽屏超过 223 列时的传统 X10 鼠标坐标溢出与点击错位问题）；
- **`DEC Mode 2004`**（Bracketed Paste，服务端追踪实时开关位——仅当目标开启时才包裹粘贴序列且强制剥离正文中的 `\x1b[201~` 防粘贴逃逸）；
- **`DECSET 1049 / 47 / 1047`**（Alternate Screen，追踪 `in_alt_screen` 以在 `vim`/`less`/`htop` 等全屏程序运行期间自动暂停后台队列注入）；
- **`OSC 8`**（原生超链接）、**`OSC 22`**（W3C CSS 标准鼠标指针形态 `pointer`/`text`/`ew-resize`/`wait`）、**`OSC 66`**（文本缩放与精确宽度）、**`CSI u`**（增强键盘协议，第一优先级保障 **`Shift+Enter` 多行换行不误发送**及 `Ctrl+I`/`Ctrl+[` 精确区分）与 **`APC`**（终端内联图形协议，可选兼容 `OSC 1337;File=` 经典内联图）。
- **明确不采纳边界**：不采纳 `OSC 72` / `OSC 5113`（大文件传输统一走 `octoii/v1` `Bulk(-1)` 独立流的 `artifact.put/get`，不经 PTY Base64 阻塞终端）；对 `OSC 633` 仅在 `OSC 133` 解析器中轻量兼容 `A/B/C/D` 别名，不引入编辑器私有字段。

---

## 2. 三级安全信任阶梯与内核 `termios` 投影

| 信任级 | 覆盖协议 | 校验与生效规则 |
|---|---|---|
| **Tier 0（HMAC 强验签）** | `OSC 7577`、[RFC-0001](0001-terminal-semantics-and-message-protocol.md) `OSC 7901` | 依赖每 PTY 独立随机密钥（`OSC7577_TOKEN` / `OSC7901_TOKEN`）常量时间验签；受信任 Agent 派生不可信工具子进程前应从子环境剥离这两个 Token；解析后从原始 scrollback 剥离防回放重放 |
| **Tier 1（无验签纯展示）** | `OSC 7501/3008/133/7/0/2/9;4/9/777/99`、`BEL`、[RFC-0001](0001-terminal-semantics-and-message-protocol.md) `OSC 7900` | 纯状态/展示/交互提示，绝不自动触发执行、外发或提权 |
| **Tier 2（严控/丢弃）** | `OSC 52 ; ?`、超限畸形帧、非法签名帧 | 内核层直接丢弃或限流限长 |

- **内核 `termios.ECHO`（1-bit）**：作为密码与安全输入态的**最高权威信号**随 PTY 附着流同步；当 `ECHO == false` 时，端侧强制切换安全输入并禁用本地回显预测，覆盖一切上层展示提示。

---

## 3. 采纳的开放生态标准（非 OSC）

- **项目与技能标准**：**`AGENTS.md`**（项目规范）与开放 Agent Skills 标准 **`<skill>/SKILL.md`**（渐进式披露）；
- **工具与外设标准**：**MCP（Model Context Protocol：Stdio + Streamable HTTP + OAuth 2.1）**；
- **录制与可观测性标准**：**`asciicast v2`（`.cast`）** 终端回放格式与 **OpenTelemetry（OTLP）** 指标/事件导出；
- **加密传输标准**：TLS 1.3（原生优先后量子混合密钥交换 **`X25519MLKEM768`**）、Ed25519 身份与 **CommonMark** 纯文本 Markdown 子集。
