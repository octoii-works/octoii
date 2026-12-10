# RFC-0001：自定义开放终端语义与签名消息协议（`OSC 7900` & `OSC 7901`）

- **状态**：Approved（Proposed Open Allocation：`7900` / `7901`，零厂商绑定，可直接对外开源发布）
- **前置规范**：[RFC-0000：基础公开协议栈规范](0000-open-terminal-protocols.md)
- **定位**：在不污染 [RFC-0000](0000-open-terminal-protocols.md) 外部公开标准的前提下，定义两个共享同一词法的极简兄弟终端协议——**`OSC 7900`（Program Semantics Protocol，无验签纯展示与交互语义）** 与 **`OSC 7901`（Signed Program Message Protocol，`OSC7901_TOKEN` 强验签离散多气泡消息流）**，补齐 `OSC 133`、`OSC 3008`、`OSC 7501` 与 `OSC 7577` 之外的最后一块通用终端标准拼图。
- **非目标**：不取代 `OSC 7501`（状态/进度/阻塞）与 `OSC 7577`（签名恢复）；不定义私有 GUI 布局或组件树；不在 OSC 内传输大体积二进制载荷。

---

## 0. 协议分层与生态定位

| 协议号 | 名称 | 信任与验签 | 解决的唯一正交问题 |
|---|---|---|---|
| `OSC 7501` | Program Status（已有开放标准） | 无验签（展示提示） | 程序运行态（`idle/working/blocked/done/error`）、进度与阻塞原因 |
| `OSC 7577` | Signed Program Resume（已有开放标准） | `OSC7577_TOKEN` HMAC | 跨重启防投毒安全恢复 |
| **`OSC 7900`** | **Program Semantics Protocol** | **无验签（零密码学、零副作用）** | 通用微徽章（`badge`）、输出语义区块（`region`）、声明式交互提示（`prompt`） |
| **`OSC 7901`** | **Signed Program Message Protocol** | **`OSC7901_TOKEN` HMAC-SHA256** | 防伪造、支持引用与多附件的离散多气泡消息流（`id / op / to / body / refs / mac`） |

---

## 1. 统一词法与帧纪律（`OSC 7900` & `OSC 7901` 共用）

### 1.1 线格式与 ABNF
```abnf
frame      = ESC "]" osc-num ";" payload ST
osc-num    = "7900" / "7901"
ST         = (ESC "\") / BEL                  ; 推荐 ESC \ (0x1B 0x5C)，兼容 BEL (0x07)
payload    = pair *(":" pair)
pair       = key "=" value
key        = ALPHA *15(ALPHA / DIGIT / "_")   ; 仅小写 ASCII，最长 16 字节
value      = 1*(VCHAR_NO_COLON)               ; 禁止 ':' (0x3A)、控制字符与空白
```

### 1.2 三级无歧义分隔与编码规则
因为无填充 **Base64url（RFC 4648 §5）** 字符集严格限定为 `[A-Za-z0-9_-]`，数学上绝不包含 `:`、`,`、`;`、`=`，因此全程**零转义、零 JSON 嵌套、任何语言 ~40 行代码即可解析**：
- **第 1 级 `:`**：分隔顶层 `key=value`（未知 key 必须静默忽略，支持向前演进；可选版本 `v=1` 省略即默认 `v=1`）；
- **第 2 级 `,`**：分隔列表值中的多项（`items=`、`refs=`）；
- **第 3 级 `;`**：分隔单项内的位置子字段（如 `<uri_b64>;<mime>`、`<label_b64>;<send_b64>;<style>;<mode>`）；
- **强制 Base64url 编码字段**：所有自由文本、按键字节与 URI（`v`、`title`、`label`、`send`、`submit`、`ph`、`body`、`body_ref`、`ref`、`refs` 中的 URI）统一采用无填充 Base64url 编码（解析器亦宽容接受带 `=` 填充），避免 URI 中的 `:` 或 UTF-8 字符破坏分词。

### 1.3 帧长、拆包缓冲与内存上限（防 OOM / 兼容复用器）
- **发射端建议**：单帧总长 **≤ 4 KiB**（确保安全穿透 `tmux`、`mosh` 与一切 VT 解析器）；
- **接收端硬上限与拆包**：单帧 **≤ 16 KiB**；解析状态机必须按 ECMA-48 跨 `read()` 块缓存直至 `ST`/`BEL`，遇 `CAN (0x18)` / `SUB (0x1A)`、异常 `ESC` 或超限立即安全中止并静默丢弃，绝不累积内存。

---

## 2. `OSC 7900`：Program Semantics Protocol（无验签纯展示）

`OSC 7900` 通过 `t=` 分发 3 个完全独立、零副作用的通用原语（终端可按需实现子集，未知 `t=` 静默忽略）：

### 2.1 `t=badge`（通用微指标徽章）
用于任意 CLI 向窗格顶栏/状态胶囊上报紧凑键值对（如 `k8s=prod`、`venv=py312`、`model=opus-4`、`ctx=62%`、`cost=$0.42`、`pass=142`）：
- 字段：`k=<key>`、`v=<b64_utf8>`、`scope=cmd|shell`（默认 `cmd`）、`style=default|info|warn|err`、`clear=1`（清单个 `k` 或全清）；
- **生命周期与上限**：单 PTY 最多保留 **8 个**活跃 badge（超限淘汰最旧）；`scope=cmd` 在收到 **`OSC 133;D`、`OSC 133;A` 或进程退出** 时自动清空（零僵尸状态），`scope=shell` 跨命令常驻直至覆盖或显式清除。

### 2.2 `t=region`（通用语义输出区块）
用于任意 CLI 标记一段逻辑输出边界（如 `turn`、`tool`、`diff`、`test`、`build`、`sql`）并可选附挂标准 URI 指针：
- 字段：`op=start|end`、`id=<ascii_id>`、`kind=<ascii_kind>`、`title=<b64_utf8>`、`status=ok|err|cancel`（仅 `end`）、`ref=<b64_uri>`（`start` 或 `end` 均可附挂，标准 URI 如 `file:///...`、`https://...` 或自定义协议 URI）；
- **零拷贝、嵌套与滚动区淘汰**：终端仅在 scrollback 中记录 `(start_row, end_row)` 索引，零额外文本拷贝；最大嵌套深度 **8**，未闭合区块在 `OSC 133;D` 或进程退出时自动收口；若旧行被有界环形 scrollback 挤出，区块优雅降级标记 `truncated=true`，绝不越界读错行。

### 2.3 `t=prompt`（声明式交互选项与输入提示）
配合 `OSC 7501 state=blocked` 或任意交互式询问（`terraform apply`、`git add -p`、AI Agent），向桌面/移动端声明可点击快捷选项与输入形态：
- 字段：
  - `id=<ascii_id>`、`clear=1`（显式清除）；
  - `input=none|text|number|secret`（默认 `none`，纯按钮模式绝不主动弹手机键盘；`ph=<b64_utf8>` 占位提示；`submit=<b64_bytes>` 回车尾缀默认 `DQ` 即 `\r`，上限 4 字节）；
  - `items=<item1>,<item2>,...`（最多 **6 项**），每项格式：`<label_b64>;<send_b64>[;<style:default|primary|danger>[;<mode:send|prefill>]]`（单条 `send` ≤ 64 字节；`send` 点击直发，`prefill` 仅预填至输入框供人类编辑）；
- **安全与防误触铁律**：
  1. **绝不自动执行、绝不强抢其他窗格焦点**；
  2. **防社工欺骗**：`send` 按钮必须在界面或长按/悬停中透明展示即将发送的原始按键角标（如 `Allow [1↵]`）；
  3. **内核 `ECHO` 最高权威**：若 `termios.ECHO == false`，无论 `input=` 为何值，端侧强制进入安全密码输入模式；
  4. **单次即毁与抗竞态校验（`expected_prompt_id`）**：点击任意按钮、用户敲下任意键、或收到 `OSC 7501(working|idle|clear)` / `OSC 133;D` / 进程退出，整组 `prompt` 立即自动销毁；端侧点击 `send` 按钮经控制面回传时**必须携带 `expected_prompt_id`**，服务端原子核验其仍为当前活跃 `prompt` 后才向 PTY 注入字节，否则安全拒收（防弱网 10ms 竞态把按键误发给已切换的 `zsh` 或下一条询问）。

---

## 3. `OSC 7901`：Signed Program Message Protocol（验签多气泡消息流）

专职让任意 PTY 进程安全、防伪造地输出干净的离散对话气泡（iMessage / 微信 / Telegram / Slack 桥接、系统通知与终端内气泡视图），与 PTY 原始日志和调试噪音完全分离：

### 3.1 字段定义
- `id=<ascii_id>`（必填，同一 `id` 重复发射即幂等去重或原地编辑更新气泡）；
- `op=upsert|delete`（默认 `upsert`；`delete` 撤回该 `id` 气泡）；
- `to=<ascii_msg_id>`（可选，关联/引用入站消息 ID，支撑群聊精准回复线程）；
- `body=<b64_utf8>`（可选，短正文，统一采用 **CommonMark 子集纯文本 Markdown**，建议 ≤ 3 KiB）；
- `body_ref=<b64_uri>`（可选，长正文 CommonMark 文档标准 URI，防撑爆 4 KiB 帧）；
- `refs=<item1>,<item2>,...`（可选，多附件列表，最多 **8 项**，每项 `<b64_uri>[;<mime>]`）；
- `mac=<64_hex_lowercase>`（**外发必填**，放在整个 payload 末尾）。

### 3.2 每 PTY HMAC-SHA256 验签规范与双信任模式
- **密钥注入与子进程隔离**：支持验签 `OSC 7901` 的宿主终端/守护进程在创建 PTY 时生成随机 256-bit 密钥（建议 64 位小写 hex），经环境变量 **`OSC7901_TOKEN`** 注入子进程（该密钥严禁回显到日志，且与 `OSC7577_TOKEN` 独立）；**受信任 Agent/包装器在启动读取该 Token 进内存后，派生不可信工具子进程（如 `bash`、`npm`、构建脚本）前必须从子环境剥离 `OSC7901_TOKEN` 与 `OSC7577_TOKEN`**，同时堵死“stdout 网页投毒”与“子进程继承伪造”两条攻击链；
- **防回放重复与幂等去重**：服务端解析完 `OSC 7901` 后**必须将其从原始 scrollback/重连回放字节流中剥离**（写入结构化事件日志而非屏幕字符）；消费端/Bridge 按 **`(proc_instance, id, content_hash)`** 严格去重，重复相同的 `upsert` 为空操作，仅内容变化时触发原地编辑；
- **原始前缀签名（零规范化漏洞）**：
  ```text
  mac = lowercase_hex(HMAC_SHA256(
      key = raw_utf8_bytes(OSC7901_TOKEN),
      msg = b"osc7901-v1\x00" || raw_ascii_bytes(payload_before_colon_mac)
  ))
  ```
  解析端在最后一个 `:mac=` 处切分，以常量时间比对 `mac`；
- **双信任模式**：
  - **Tier 0（`mac` 验签通过）**：证明确实来自持有 `OSC7901_TOKEN` 的进程（而非 `cat`/`curl` 夹带的恶意文本），允许外部 Channel Bridge 转发至 IM 群聊、触发高优推送与多端气泡同步；
  - **Tier 1（无 `mac` 或跨多层 SSH 未透传 Token）**：**严禁任何外部 Bridge 转发或触发外部副作用**；本地终端仅可按需作为低信度纯展示气泡渲染（或在严格模式下直接丢弃）；**凡携带非法 `mac` 的帧一律静默丢弃**。

---

## 4. 端到端全链路：AI 怎么输出 → 怎么解析 → 怎么显示与交互

1. **发射侧（3 种零摩擦路径，全生态通用）**：
   - **内置 Agent / 结构化包装器**：在思考与工具执行阶段照常向 PTY 输出人类可读流式过程（并用 `OSC 7900 t=region` 包裹 `turn/tool/diff`、用 `t=badge` 更新模型/上下文水位、阻塞审批时发 `OSC 7501 state=blocked` + `OSC 7900 t=prompt`）；每当产出一条适合发给用户的阶段结论或图文时，用 `OSC7901_TOKEN` 签名发射一条 **`OSC 7901`** 气泡（单轮可发多条）；
   - **任意外部 CLI / Shell 脚本**：不需要懂任何转义码或 HMAC——只需在 `SKILL.md` 指导下调用极薄工具命令（如 `reply --to in_42 --ref ... "明天傍晚有雨"`），该命令读取 `OSC7901_TOKEN` 自动完成 Base64url、HMAC 签名并向当前 TTY 吐出一行标准 `OSC 7901`；
   - **老牌零改造 CLI**：不发 `7900/7901` 时，终端与代理平滑降级回 `OSC 7501` / `OSC 133` / 纯滚动区输出。
2. **解析与存储侧（服务端无头 VT 状态机）**：
   - 字节流先过无头 VT 状态机分离出标准画面字节与 `7900`/`7901` 帧；
   - 校验帧长（≤ 16 KiB）与语法；`7900` 写入检查点与滚动区行号索引（并在 `OSC 133;D/A` 时自动清理 `scope=cmd` badge 与过期 `prompt`）；`7901` 执行常量时间 `HMAC-SHA256` 验签；
   - 合法事件通过统一事件流实时广播给所有授权在线端与 Ring 3 Bridge，**原始 PTY 字节流仍保持纯净直通渲染引擎**。
3. **显示与交互侧（同一条协议驱动 3 种界面）**：
   - **桌面终端（macOS / Linux / iPad）**：微顶栏展示 `badge`；滚动区支持按 `region` 一键复制/跳转/预览 `ref`；底部动作条展示 `prompt` 透明按键胶囊（点击即经控制流发 `send` 字节或 `prefill` 进输入框）；
   - **手机端（iOS）**：窄屏下 `prompt` 自动决定是否弹键盘（`input=none` 单手点 `Allow [1↵]` 不弹键盘，`input=text/number` 精准弹对应键盘 + `ph` 提示）；共享/家庭会话可一键切入 **iMessage 气泡视图**（纯投影入站消息 + 验签 `OSC 7901` 多气泡 + `refs` 图文）；
   - **外部 IM 群聊（Channel Bridge）**：仅消费验签通过的 `OSC 7901`，按 `to` 精准引用回复、按 `id` 支持原地更新进度气泡、按 `refs` 直接发图/文件，并叠加单轮速率/条数防刷屏上限。

---

## 5. 标准测试向量（Reference Test Vectors）

```text
# 1. OSC 7900 badge (k="model", v="opus-4", scope="cmd")
ESC ] 7900 ; t=badge:k=model:v=b3B1cy00:scope=cmd ESC \

# 2. OSC 7900 region end (id="d1", kind="diff", ref="file:///src/main.rs")
ESC ] 7900 ; t=region:op=end:id=d1:kind=diff:status=ok:ref=ZmlsZTovLy9zcmMvbWFpbi5ycw ESC \

# 3. OSC 7900 prompt (input="text", ph="Enter branch name", Allow->"1\r", Deny->"2\r")
ESC ] 7900 ; t=prompt:id=p1:input=text:ph=RW50ZXIgYnJhbmNoIG5hbWU:submit=DQ:items=QWxsb3c;MQ0;primary;send,RGVueQ;Mg0;danger;send ESC \

# 4. OSC 7901 signed message
#    OSC7901_TOKEN = "0123456789abcdef0123456789abcdef"
#    body = "Hello from agent", refs = ["file:///tmp/chart.png" (image/png)]
ESC ] 7901 ; id=m1:to=in_42:body=SGVsbG8gZnJvbSBhZ2VudA:refs=ZmlsZTovLy90bXAvY2hhcnQucG5n;image/png:mac=7efda37a4deecebba3750f3009c75ccea59ea8a336722d3b983bebe15a67d307 ESC \
```
