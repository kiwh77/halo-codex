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
| `stream.rs` | 纯状态机：Responses 事件 → chat.completion.chunk；`Sink` 抽象、`Limits`、`Finish`、统一读循环 `drive` | 否 |
| `chat.rs` | 传输：请求边界检查、WebSocket / HTTP SSE 上游、诊断、写 `[DONE]` | 是 |
| `diagnostics.rs` | 每请求诊断记录、SSE 注释行、会话环形缓冲 | 是（失败吞掉） |
| `codes.rs` | 全部插件错误码与分类的唯一来源 | 否 |
| `errors.rs` | 上游错误分类（token_expired / quota_limited / content_blocked / fatal）与宿主错误规则 | 否 |
| `models.rs` / `usage.rs` / `images.rs` | 模型目录、额度报告、图片生成 | 是 |
| `config.rs` | 设置 schema 与读取 | 是 |

依赖方向：`lib → {account, auth, chat, models, usage, images, diagnostics, codes}`；
`chat → {auth, request, stream, client, diagnostics, errors, codes, config}`；
`stream → {errors, codes}`；`client → {config, codes}`。`stream`、`codes`、`errors` 不依赖任何有 I/O 的模块。

## 凭据失效与重试

`auth::credentials` 在返回缓存凭据前校验访问令牌、账号标识和过期时间。自动续期遇到临时故障时，只能沿用仍有效的凭据。明确失效的 refresh token、无法续期的过期凭据和重复的认证拒绝都返回 401 `codex_login_required`。

模型目录和用量主请求收到 HTTP 401，或对话在 WebSocket 握手或 HTTP 响应头阶段收到 401 时，插件在账号锁内检查身份与被拒绝的令牌。并发请求已续期时复用新令牌，身份变化时返回 409。只有拿到不同的有效令牌才重试一次。已经发送至 WebSocket 的请求、已开始的 SSE 流和图片请求均不重放。诊断字段 `attempts` 统计对话上游连接尝试次数。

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

## 不变量

- **只有正常完成才写 `[DONE]`。** `stream.rs` 从不写它；`chat::forward` 只在 `drive` 返回 `Finish` 时写。所有异常路径都返回错误，客户端看到的是没有 `[DONE]` 的截断流，不会把半截回答当成完整结果。
- **限额在插件内强制执行**（`stream::Limits::DEFAULT`）：请求 16 MiB（上游前 413）、累计输出 8 MiB（502 `plugin_resource_limit`）、单流时长 1 小时（504 `codex_stream_deadline`）。
  SDK 的 `ws.read`/`http.read` 没有逐次读超时，时长只能在两次读之间检查；首包/空闲超时仍由宿主负责。
- **错误码只在 `codes.rs` 定义**，每个码属于一个分类（auth / request / transport / protocol / resource / image）；上游原样透传的码归为 `upstream`。
- **所有上游调用使用同一套身份头**（`client::identity`），chat 使用聊天 originator，其余后端调用使用 Codex CLI 身份。
- **诊断不含秘密**：只记录 id、模型、传输、字节数、事件数、工具数、耗时、结局与结束原因。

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
