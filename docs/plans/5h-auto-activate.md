# 5 小时用量自动激活 — 实现计划（待确认）

> 状态：**仅计划，未改代码**。确认后再实现。
> 目标仓库：`postbiancheng/halo-codex`（已克隆到 `/Users/wuhao/Documents/Projects/halo-codex`，当前 HEAD `a0d9c85`，版本 0.2.13）

## 1. 现状（已核实的事实）

### 插件形态
- 这是 Agent2API 的 **WASM provider**（Rust → `wasm32-unknown-unknown`），不是独立服务。入口 `src/lib.rs` 的 `handle(method, params)` 是方法表，`sdk::export_provider!` 导出 ABI。
- 现有方法表里**没有** `tasks.list / tasks.categories / tasks.run`。所以目前插件不会被宿主定时调度。
- 模块依赖严格单向：`lib → {account, auth, chat, models, usage, images, diagnostics, codes}`；`usage.rs` 依赖 `auth`、`client`。

### 用量数据（`src/usage.rs`）
- 读 `GET https://chatgpt.com/backend-api/wham/usage`，`parse()` 产出 `windows[]`，每条含 `key/label/window/windowSeconds/usedPercent/remainingPercent/resetsAt`。
- **5 小时窗口的判定已存在**：`window_name()` 里 `limit_window_seconds == 18000` → 标签「5 小时」/码 `5h`。每周窗口是 `604800`。
- `resetsAt` 由 `reset()` 从 `reset_at/resets_at/resetAt` 或相对秒数统一成**毫秒时间戳**。
- 额外读数：`resetCreditsAvailable = /rate_limit_reset_credits/available_count`；`credits`（额外点数）；`rate_limit/allowed`。
- 另有 `subscription_info()` 读 `GET /backend-api/subscriptions` 补 `planName/expireAt/willRenew`。

### 宿主（本机 `/Applications/Agent2API.app`）
- 宿主内置调度器：`server/src/server/core/auto_checkin.rs`、`auto_checkin/times.rs`，按账号驱动插件的 `tasks.run`。
- `tasks.v1` 约束（据同生态 workbuddy 注释）：**每账号单次 600 秒上限、30 秒扫描**；不要在 WASM 里开线程。
- 任务声明形状（来自 codar/workbuddy/atomcode/officeace 的真实实现）：
  ```json
  [{ "id": "...", "label": "...", "enabled": false, "times": ["09:00"],
     "interval_ms": null, "utc_offset_minutes": 480, "checkin": false }]
  ```
- `tasks.categories` 返回 `{ "<id>": "checkin|growth|rewards|maintenance|other" }`。
- `tasks.run` 入参含 `task`、`account`、`scheduled_at`、`manual`；返回 `sdk::tasks::result(success, message)`，可附 `report`。
- 账号路由字段：`enabled`、`available`、`rateLimits`、`routingCooldowns`、`upstreamCooldownUntil`、`upstreamBlockedReason`、`needsRelogin`。
- 额度错误走 `error_rules` 的 `quota` 规则：`cooldown: upstream`，即**按上游 `reset_at` 冷却并切号**，到点自动恢复。

### 插件能改 / 不能改的
- 能：`account.update`（`expect/secret/public`）、`state`（`Scope::Account/Login`，CAS）、`settings`、`session`、`http`/`ws`。
- 不能：直接清宿主的 `routingCooldowns` / 改路由 `enabled`（没有 `account.enable/disable` 这类宿主方法）。
- 上游端点只有 `responses / models / wham/usage / subscriptions / images`；**没有**“消耗重置卡立即重置窗口”的已声明接口（`rate_limit_reset_credits` 只能读到张数）。

## 2. 需求语义：三种可能，需要你拍板

「5 小时用量自动激活」在当前生态里有三种解释，技术落点差别很大：

| 方案 | 含义 | 动作 | 可行性 |
|---|---|---|---|
| **A 到点恢复** | 5h 额度用尽后，窗口一重置就自动重新可用/保活 | 定时读用量，窗口可用时发一次最小请求确认可用 | ✅ 可做；但宿主 `quota` 规则本就会在 `reset_at` 自动解冷却，**增益有限** |
| **B 提前激活窗口** | 5 小时是滚动窗口，重置后立刻发一个最小请求把新窗口“激活”/开始计时，同样周额度能多跑窗口 | 定时读用量 + 在窗口刚重置时发一次最小请求 + 台账按 `resetsAt` 去重 | ✅ 可做，**最符合“自动激活”的说法**，推荐 |
| **C 重置卡自动用掉** | 5h 用尽且 `resetCreditsAvailable > 0` 时自动消耗重置卡恢复额度 | 调上游“消耗重置卡”接口 | ❌ 上游无已确认接口；只能猜，风险高 |

**我的建议：按 B 实现，并把 A 作为“窗口不可用时只探测不上报错误”的降级路径；C 不做**（除非你能提供该接口的真实抓包）。

## 3. 推荐方案（B）设计

### 3.1 新增一个 `tasks.v1` 定时任务
- `tasks.list` 申报：
  ```json
  [{ "id": "codex-5h-activate", "label": "5 小时窗口自动激活",
     "enabled": false, "times": [], "interval_ms": 600000,
     "utc_offset_minutes": 480, "checkin": false }]
  ```
- `tasks.categories` → `{ "codex-5h-activate": "maintenance" }`。
- `tasks.run` 分派到新模块 `activate::run(&params)`。

### 3.2 `tasks.run` 执行逻辑（新模块 `src/activate.rs`）
1. `auth::credentials(false)` 取凭据（必要时续期）。
2. 读 `/wham/usage`（复用 `usage` 的 headers/解析），取 **5h 窗口**（`windowSeconds == 18000`）。
3. 分支：
   - **没有 5h 窗口**（只有周窗口/企业档）→ `success:true`，`message:"该账号没有 5 小时窗口，已跳过"`，不发请求。
   - **5h 已用尽**（`usedPercent >= 100` 或 `remainingPercent == 0`）→ 不发请求；`success:true`，`message:"5 小时额度已用尽，等待 {resetsAt}"`；台账记 `waiting`。
   - **5h 可用**：查台账，若 `windowResetsAt` 与当前 `resetsAt` 相同且已 `activated` → 直接返回「本窗口已激活」，不重复发。
   - 否则发**一次最小激活请求**（见 3.3），成功则台账记 `{windowResetsAt, activatedAt, success}`。
4. 台账用 `state::compare_exchange(Scope::Account, "codex5h.activation", 1, rev, value, ttl)`，CAS 防并发重复。
5. 与 workbuddy 一致：`sdk::sleep(800)` 做节流，返回 `sdk::tasks::result(success, message)`，附 `report`（含窗口读数、上次激活时间）。

### 3.3 “最小激活请求”怎么做
- 直接 `http::open("POST", RESPONSES_URL, client::headers(login, Surface::Chat), Some(body))`，**不经过 `chat::forward` 的流式通道**（`tasks.run` 里不该写 SSE 到客户端）。
- body 形如：`{"model":"<默认模型>","input":[{"role":"user","content":[{"type":"input_text","text":"ping"}]}],"stream":false,"store":false,"max_output_tokens":16}`。
- 失败（4xx/5xx/网络）**不抛硬错**，按“未确认激活”返回 `success:true, message:"...未确认"`，避免宿主把定时任务判红。
- 用一个**独立的极小预算**（16 tokens）和固定 prompt，避免影响真实对话上下文。

### 3.4 设置项（`src/config.rs` 的 `schema()`）
| key | 类型 | 默认 | 说明 |
|---|---|---|---|
| `autoActivate` | boolean | `false` | 总开关（默认关，避免默认消耗额度） |
| `autoActivateIntervalMinutes` | number(5–120) | `10` | 轮询间隔；`tasks.list` 的 `interval_ms` 由它换算 |
| `autoActivateMode` | select: `probe`/`warmup` | `warmup` | `probe` 只读用量不上报激活；`warmup` 才发最小请求 |
| `autoActivateMaxOutput` | number(1–256) | `16` | 激活请求输出上限 |

### 3.5 元数据 / 宿主可见性
- `metadata().capabilities` 增加 `auto_activate: true`。
- 增加 `autoActivate: { description, modes, defaultEnabled:false }` 描述块，供宿主 UI 渲染（参照 `checkin` 描述块写法）。
- `usage.query` 的返回**追加**（不破坏现有字段）：`activation: { windowResetsAt, lastActivatedAt, state }`，让界面能显示“下次可激活时间”。

## 4. 改动清单（文件级）

| 文件 | 改动 |
|---|---|
| `src/activate.rs` | **新增**：窗口判定、台账、最小激活请求、`run()` |
| `src/lib.rs` | `mod activate;`；`handle` 增加 `tasks.list` / `tasks.categories` / `tasks.run`；`metadata()` 加能力位与描述块 |
| `src/config.rs` | `schema()` 加 4 个字段；新增 `auto_activate()` / `auto_activate_mode()` / `auto_activate_interval_ms()` 读取器（含非法值降级） |
| `src/usage.rs` | 抽出可复用的 `pub(crate) fn window_state(&Value) -> Option<WindowState>`；`query()` 追加 `activation` 字段 |
| `src/client.rs` | 如需新增 `RESPONSES_URL` 的非流式用法则复用现有常量，不改 URL |
| `docs/architecture.md` | 增加「5 小时窗口自动激活」一节与不变量 |
| `docs/verification.md` | 追加本次候选版验收记录 |
| `docs/releases/0.2.14.md` | **新增**发布说明 |
| `Cargo.toml` / `Cargo.lock` / `pack.json` | 版本对齐到 `0.2.14` |
| `tests/forward-wasm.mjs` | 增加 `tasks.list` / `tasks.run` 场景（用量可用/用尽/无 5h 窗口/重复激活去重） |

## 5. 不变量（实现时必须守住）
1. **默认关闭**；关闭时 `tasks.list` 仍返回任务但 `enabled:false`，`tasks.run` 直接返回“已关闭”。
2. **每个 5h 窗口最多激活一次**（按 `resetsAt` 去重），杜绝重复消耗。
3. **台账写入失败不阻断**：报告 `warning`，下次仍可重试。
4. **不在 `tasks.run` 里写客户端流**；不复用 `chat::forward`。
5. **失败不判红**：上游失败只报“未确认”，让宿主保留任务。
6. **诊断不含秘密**：台账与 report 只记时间戳、窗口读数、结果。

## 6. 验收（按仓库既有标准）
```bash
rustup target add wasm32-unknown-unknown --toolchain 1.100.0   # 当前 1.100.0 未装 wasm target
cargo fmt --all -- --check
cargo test --locked --all-targets
cargo clippy --locked --target wasm32-unknown-unknown -- -D warnings
./scripts/pack.sh && ./scripts/checksum.sh
node tests/forward-wasm.mjs        # 脚本化宿主，覆盖 tasks.* 全分支
./scripts/smoke-local.sh           # 真实账号；README 要求提交/发版前必须过
```
- 真实账号验证点：`tasks.list` 被宿主识别、`tasks.run` 手动触发一次、`usage.query` 返回 `activation` 字段、真实 5h 窗口读数正确。
- 注意：`smoke-local.sh` 需要 `AGENT2API_API_KEY` 和已登录账号；若你不希望消耗真实额度，可只跑离线部分，真实激活留给你手动验。

## 7. 风险与取舍
- **额度成本**：`warmup` 模式每次窗口消耗约 16 tokens 输出 + 一次请求。默认关、按窗口去重，把成本压到最低。
- **窗口识别**：只认 `limit_window_seconds==18000`；若某套餐把 5h 窗口改名/改秒数，会降级为“无 5h 窗口”并跳过（不上报错误）。
- **上游是否真的“按首次请求起算”**：B 方案的前提是 5h 是滚动/首用起算窗口。若实际是固定窗口，B 退化为 A（无副作用，只是白花一点额度）。**这一点建议先用真实账号观察一轮 `resetsAt` 是否随请求漂移再定。**
- **不做 C**：没有可确认的上游“消耗重置卡”接口，贸然实现可能触发风控或误扣。

## 8. 待你确认的 5 个问题
1. **语义**：按 B（窗口重置后发最小请求激活）？还是你要的其实是 A（到点自动恢复可用）或 C（自动用重置卡）？
2. **是否允许真发请求**：`warmup` 会产生极少量真实用量。允许吗？还是先只做 `probe`（只读+状态上报，不发请求）？
3. **触发方式**：固定间隔（默认 10 分钟轮询）还是每天固定时刻（如 `times:["00:05"]`）？
4. **默认开关**：默认关（推荐）还是默认开？
5. **是否顺带改 `usage.query`**：把 `activation` 状态带给宿主界面（推荐），还是这次只做后台任务、不动用量返回？
