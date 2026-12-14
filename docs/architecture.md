# halo-codex 架构

参考 halo-cursor（docs/09-architecture.md）的分层方式：ABI 层只做方法分发，纯逻辑模块不碰宿主 I/O，
传输层只负责打开上游、读帧、收尾。依赖严格单向。

## 模块

| 模块 | 职责 | 宿主 I/O |
| --- | --- | --- |
| `lib.rs` | WASM ABI：metadata、login_methods、方法表、admin action 分发 | 是（仅分发） |
| `account.rs` | JWT 解析、凭据规范化、公开账号视图 | 否（仅读时钟） |
| `auth.rs` | 设备码 OAuth、令牌刷新与 CAS 写回 | 是 |
| `client.rs` | 上游 URL、登录态校验（401 `codex_login_required`）、统一身份请求头、随机 id | 设置/随机数 |
| `request.rs` | OpenAI chat 请求 → Codex Responses 请求（工具、原生输入项、推理、目录默认值） | 否（读设置/目录） |
| `recovery.rs` | 纯文本请求筛选、有限缓存、续写请求构造及跨帧文本衔接校验 | 否 |
| `stream.rs` | 纯状态机：Responses 事件 → chat.completion.chunk；`Sink` 抽象、`Limits`、`Finish`、统一读循环 `drive` | 否 |
| `chat.rs` | 传输：请求边界检查、WebSocket / HTTP SSE 上游、诊断、写 `[DONE]` | 是 |
| `diagnostics.rs` | 每请求诊断记录、SSE 注释行、会话环形缓冲 | 是（失败吞掉） |
| `codes.rs` | 全部插件错误码与分类的唯一来源 | 否 |
| `errors.rs` | 上游错误分类（token_expired / quota_limited / content_blocked / fatal）与宿主错误规则 | 否 |
| `models.rs` / `usage.rs` / `images.rs` | 模型目录、额度报告、图片生成 | 是 |
| `config.rs` | 设置 schema 与读取 | 是 |

依赖方向：`lib → {account, auth, chat, models, usage, images, diagnostics, codes}`；
`chat → {auth, request, recovery, stream, client, diagnostics, errors, codes, config}`；
`stream → {errors, codes, recovery}`；`client → {config, codes}`。`stream`、`codes`、`errors` 不依赖任何有 I/O 的模块。

## 凭据失效与重试

`auth::credentials` 在返回缓存凭据前校验访问令牌、账号标识和过期时间。自动续期遇到临时故障时，只能沿用仍有效的凭据。明确失效的 refresh token、无法续期的过期凭据和重复的认证拒绝都返回 401 `codex_login_required`。

模型目录和用量主请求收到 HTTP 401，或对话在 WebSocket 握手或 HTTP 响应头阶段收到 401 时，插件在账号锁内检查身份与被拒绝的令牌。并发请求已续期时复用新令牌，身份变化时返回 409。只有拿到不同的有效令牌才重试一次。流内认证错误和图片请求不触发认证重放。诊断字段 `attempts` 统计对话上游连接尝试次数。

## 断流续写

参考 halo-cursor 的恢复策略与前缀去重逻辑，按 Codex Responses 的终态和工具事件适配。上游使用 `store:false`，续写需要另发请求，无法恢复原有生成状态。

- `maxStreamContinues` 默认 5，范围 0–5，读取错误或非法值关闭恢复。首次登录拒绝仍可单独续期一次。续期重试占用额外连接名额，整个请求最多打开 6 次上游连接。
- 只处理字符串内容的普通 `messages`。原生输入项、工具、结构化输出、显式输出上限及停止词等跳过。已完成的正文、拒答、推理摘要、未知事件、取消和远端业务错误都不会启动恢复。
- 支持 WebSocket 意外关闭帧、HTTP SSE 终态前 EOF、连接重置、TLS 异常关闭和宿主明确报告的上游流空闲超时。首字前原样重试；已有输出时，只把上次续写以来新增的正文作为 assistant 消息附加一次，并提示从断点继续。连续两次中断均无新增内容时终止。正常终态若仅回显旧内容，返回 `codex_partial_stream`。
- 重连前依次等待 250、500、1000、2000、2000 毫秒。生成开始 10 分钟后不再发起恢复，不截断正常下载。多段共享 8 MiB 输出上限和一小时读流时限。续写请求不得超过 16 MiB，序列化后相对首次请求最多增长 256 KiB。
- 续写开头与已输出正文末尾最多 400 字节比对。跨帧匹配只去除完整重叠且至少 8 字节、3 个 Unicode 标量值的片段。匹配有歧义时等后续文本，下一帧到达时若已等待 1.5 秒，或遇到终态、再次断流，就释放未确认的内容。
- 诊断字段 `attempts`、`restarts`、`continues` 分别记录连接、首字前重试和续写次数。`stalled_continues`、`resume_dropped_bytes`、`recovery_waits_ms`、`recovery_stop` 分别记录连续零进展次数、去重字节、累计等待和停止原因。首段缺失终态用量，续写返回的 usage 仅覆盖末次请求，诊断标注 `usage_missing=true`。不将正文写入诊断。

### 错误分类

宿主分类字段 `upstream_code` 只返回整数或空值，符号名用于插件内部分类。已经输出正文后遇到无法恢复的传输中断，诊断保留原始错误，宿主收到 `codex_partial_stream`，`error.policy` 和 `retry.decision` 均要求停止整条重试。

## 对话请求生命周期

1. `lib::handle("conversation")`：取凭据（必要时刷新）与正文，交给 `chat::forward`。
2. 边界检查（尚未连接上游）：正文序列化超过 `Limits::max_request_bytes`（16 MiB，与宿主单次插件调用上限一致；宿主通常先以 413 `plugin_request_too_large` 拦截，插件内检查作为兜底）→ 413 `plugin_resource_limit`；
   无状态历史等非法输入 → 400；登录过期 → 401 `codex_login_required`。
3. `request::request` 生成上游请求，`chat_headers` 在 `client::headers` 上补 session/thread/request id 与 `OpenAI-Beta`。
4. 传输层只负责把一帧解码成一个 `Value`，交给 `stream::drive`：
   - WebSocket：非 text 帧 → 502 `codex_ws_closed`；
   - HTTP SSE：非 2xx / JSON / HTML 正文 → `errors::classify` 后 `codex_http_error`；`[DONE]` 或 EOF 先于完成事件 → 502 `codex_http_closed`。
5. `stream::Translator` 首个可见输出前才写 HTTP 头和 role chunk；因此上游在 `response.created` 之后、任何输出之前失败，宿主仍可换号重试。
6. 正常结束：写入 finish chunk（含 usage）→ 诊断注释 → `data: [DONE]`。

## 5 小时窗口自动激活

宿主通过 `tasks.v1` 定时调度；插件申报 `codex-5h-activate`（维护类，**默认关闭**，默认每 10 分钟扫描一次）。任务由 `activate.rs` 执行，状态驱动，不是“按时刻硬激活”：

1. 先读台账（`state` 的 `Scope::Account / codex5h-activation`）。若 `activeUntil > now`，说明本窗口已激活，直接返回“激活中”，**不发任何请求**。
2. 到期或从未激活时读 `/wham/usage`，取 5 小时窗口（`limit_window_seconds == 18000`）。账号没有该窗口（周窗口/企业档）则跳过。
3. 窗口已用尽（`used_percent >= 100`）：记录 `waiting` 与重置时间，等到 `reset_at` 再判断，期间不发请求。
4. 窗口可用：发一次最小 `/codex/responses` 请求（`max_output_tokens` 默认 16，默认模型取当前目录第一个对话模型），把新窗口“激活”并开始计时；成功后记 `activeUntil = now + 5h`。
5. 激活请求失败或回包含错误事件：记 `retry` 与 5 分钟后重试，**不把任务判红**。

去重与安全：

- **同一窗口最多激活一次**：以 `activeUntil` 为闸门，台账写入用 CAS（`revision`）；并发写失败只提示“以最新状态为准”。
- 激活请求直连 `client::RESPONSES_URL`，**不经过 `chat::forward` 的流式通道**，不会向客户端写 SSE。
- `usage.query` 追加只读字段 `activation`（`windowResetsAt` / `usedPercent` / `remainingPercent` / `exhausted` / `state` / `lastActivatedAt`），不影响既有字段。
- 默认关闭即不申报启用：`tasks.list` 里 `enabled: false`，由宿主界面开关；关闭时不会消耗额度。

## 不变量

- **只有正常完成才写 `[DONE]`。** `stream.rs` 从不写它；`chat::forward` 只在 `drive` 返回 `Finish` 时写。所有异常路径都返回错误，客户端看到的是没有 `[DONE]` 的截断流，不会把半截回答当成完整结果。
- **限额在插件内强制执行**（`stream::Limits::DEFAULT`）：请求 16 MiB（上游前 413）、累计输出 8 MiB（502 `plugin_resource_limit`）、单流时长 1 小时（504 `codex_stream_deadline`）。
  SDK 的 `ws.read`/`http.read` 没有逐次读超时，时长只能在两次读之间检查；首包/空闲超时仍由宿主负责。
- **错误码只在 `codes.rs` 定义**，每个码属于一个分类（auth / request / transport / protocol / resource / image）；上游原样透传的码归为 `upstream`。
- **所有上游调用使用同一套身份头**（`client::identity`），chat 使用聊天 originator，其余后端调用使用 Codex CLI 身份。
- **诊断不含秘密**：只记录 id、模型、传输、字节数、事件数、工具数、耗时、结局与结束原因。
- **自动激活默认关闭且按窗口去重**：台账按 `activeUntil` 防重复，失败只报“稍后重试”，绝不把半成品当成功。

## 可观测性

- 每个正常完成的流在 `[DONE]` 前多一行 SSE 注释：`: halo-codex-diagnostics {json}`（OpenAI 客户端忽略注释行）。
- admin action `diagnostics.recent`：最近 20 条请求记录（会话存储，24 小时），`outcome` 为 `finished` / `rejected`（流未开始，可重试）/ `partial`（已输出后失败）。
- admin action `errors.codes`：错误码与分类表。

## 测试

`stream.rs`（翻译、工具顺序、incomplete 映射、输出上限、读循环、时长上限）、`request.rs`、`client.rs`、`codes.rs`、
`diagnostics.rs`、`chat.rs`（session key、HTTP 错误分类）均为原生单元测试，无需 WASM 宿主：

```sh
cargo fmt --all -- --check
cargo test --locked --all-targets
cargo clippy --locked --target wasm32-unknown-unknown -- -D warnings
./scripts/pack.sh
node tests/forward-wasm.mjs  # 模拟宿主，调用实际 WASM ABI
./scripts/install-local.sh
./scripts/smoke-local.sh   # 提交/发布前必须通过
```
