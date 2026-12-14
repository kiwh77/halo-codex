# Halo Codex

Agent2API WASM 插件仓库：https://github.com/postbiancheng/halo-codex

用 ChatGPT / Codex 订阅账号转发对话、查询用量与生成图片。  
Provider id：`halo-codex`。许可证：AGPL-3.0-only。

## 能力

| 能力 | 说明 |
|---|---|
| 登录 | 设备授权 OAuth，或导入 access token / 完整 `auth.json`（含 refresh） |
| 续期 | 有 `refreshToken` 时自动续期（到期前约 5 分钟） |
| 模型 | 登录后 `GET /codex/models` 拉取；失败回退内置默认 |
| 对话 | 默认 WebSocket；可切 HTTP SSE |
| 用量 | 订阅窗口（`/wham/usage` + `/subscriptions`）；额外点数可在窗口用尽后兜底 |
| 图片 | `gpt-image-2` / `gpt-image-1.5` → `/codex/images/generations\|edits` |
| 设置 | 转发方式、clientVersion、originator、默认推理强度 |
| 自动激活 | 5 小时窗口到期后自动发最小请求激活下一窗口（定时任务，默认关） |
| 错误 | classify / retry.decision：鉴权失效、额度/限流、内容策略 |

## 断流续写

在 Halo Codex 设置中用「断流续写上限」控制恢复次数（`maxStreamContinues`，默认 5，范围 0–5，设为 0 关闭）。本版替换此前开发包的 `continuePlainText` 开关。若之前希望关闭续写，请将新设置改为 0。

普通文本请求意外断流时，首字前可重试原请求，有正文后则把新增文本放回上下文，请模型直接接着写。插件过滤跨帧重复片段，连续两次续写中断且均无新增内容时停止。每次恢复都可能增加用量和延迟，也可能出现语义偏差或重复。

包含工具、图片、结构化格式、显式输出上限或停止词的请求会跳过。详见[恢复条件和诊断](docs/architecture.md#断流续写)。

## 构建 / 安装 / 冒烟

```bash
./scripts/pack.sh
./scripts/checksum.sh
node tests/forward-wasm.mjs   # Node.js 20+，模拟宿主，无需账号
export AGENT2API_API_KEY=...   # 也可使用本机已配置的 Agent2API API key
./scripts/install-local.sh
./scripts/smoke-local.sh       # 真实账号：模型刷新 + 用量 + 短对话 + 多轮 + 单连接长测
```

产物为 `dist/agent2api-wasm-halo-codex-<version>-wasm32-unknown-unknown.zip` 和同名 `.sha256` 文件。

在 Agent2API 的「插件 → 更多操作 → 从 GitHub 仓库安装…」中输入 `postbiancheng/halo-codex` 即可安装。也可在 [GitHub Releases](https://github.com/postbiancheng/halo-codex/releases) 下载后，通过 Agent2API 插件页面安装 ZIP。

**提交 / 推送 / 打 tag / Release 前必须先通过 `smoke-local.sh`。** 仅单元测试或插件 `ready` 不算过关。默认模型为 `gpt-6-luna`，可用 `HALO_CODEX_SMOKE_MODEL` 指定其他已配置的对话模型。每次请求都核对宿主记录中的提供商和账号。单连接长测从首次输出开始计时，默认 40 秒，可用 `HALO_CODEX_LUNA_LONG_SECONDS` 覆盖。提前正常结束会报告 `SMOKE INCOMPLETE` 并退出 3，不能算验收通过。详见[验收记录](docs/verification.md)。

## 工程化

- 本地使用 rustup。项目、CI 和打包共用 `rust-toolchain.toml` 中固定的 Rust 版本、工具和 WASM target。进入仓库后运行 `rustup toolchain install --no-self-update` 可安装这一套工具。macOS 若另有 Homebrew Rust，将 `~/.cargo/bin` 放在 Homebrew 的 bin 之前。
- 本地检查使用 `cargo fmt --all -- --check`、`cargo test --locked --all-targets`、本机和 WASM Clippy，以及 `./scripts/smoke-local.sh`。
- 推送 `main` 和提交 PR 会运行构建检查。发版前对齐 `Cargo.toml`、`Cargo.lock` 和 `pack.json` 的版本，确认候选包冒烟通过，再推送对应标签。

```bash
VERSION="$(jq -r .version pack.json)"
git tag "v$VERSION"
git push origin "v$VERSION"
```

发行工作流会先检查标签对应的提交，再上传 ZIP 与 `.sha256`。

## 版本摘要

- **[0.2.15](docs/releases/0.2.15.md)**：新增「5 小时窗口自动激活」定时任务（默认关闭）。窗口可用时发一次最小请求激活新窗口并记录到期时间，到期后再判断；`usage.query` 追加只读 `activation` 字段。

- **0.2.14**：默认 `clientVersion` 跟到当前主流 Codex CLI `0.177.4`（与 `~/.codex/models_cache.json` / npm `@openai/codex` 对齐）；设置里仍可手动覆盖。冒烟 UA 同步该版本。
- **[0.2.13](docs/releases/0.2.13.md)**：参考 halo-cursor 的断流续写，支持最多 5 次恢复、跨帧去重、退避和无进展检测。

- **0.2.12（随 0.2.13 交付）**：统一失效凭据处理，对明确的认证拒绝限制重试次数。增加 WASM 集成回归、实际路由核对和单连接时长验收。

- **0.2.11**：按 halo-cursor 分层重构（ABI / 账号 / 请求翻译 / 纯流状态机 / 传输 / 诊断 / 错误码），统一上游请求头；仅正常完成写 `[DONE]`；请求 16 MiB（与宿主单次调用上限一致）、输出 8 MiB、单流 1 小时上限；新增 `diagnostics.recent`、`errors.codes` 管理动作与 SSE 诊断注释。架构见 [docs/architecture.md](docs/architecture.md)。
- **0.2.10**：统一 Rust 1.100.0 和锁定构建；覆盖乱序工具事件、结束帧、凭据格式、模型上下文上限、空额度响应和图片地址校验。
- **0.2.9**：收紧冒烟检查；修复流式错误、提前续期、原生 Responses 参数和图片错误状态；替换停止维护的时间依赖
- **0.2.8**：修复嵌套 JWT `auth`/`profile` 解析；账号展示邮箱；冒烟用 Codex UA 便于客户端识别
- **0.2.7**：导入完整 `auth.json`/refresh；LICENSE + CI/Release/checksum/本地安装脚本
- **0.2.6**：图片/对话冷却隔离；JWT 邮箱账号名；统一 `User-Agent`；有 tools 时默认 `tool_choice=auto`
- **0.2.5**：恢复额外点数兜底；`prompt_cache_key` 最长 512
- **0.2.0–0.2.4**：更名 Halo Codex、宿主控制面、工具/推理/图片与订阅错误对齐
- **0.1.x**：远程模型目录、WebSocket/HTTP、用量与图片初版
