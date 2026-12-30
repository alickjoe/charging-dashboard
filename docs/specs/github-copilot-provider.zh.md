# GitHub Copilot 模型提供方 — Spec

> 范围：Rust 后端 `backend-rs`、前端、npm 桌面版打包与安装脚本（Python/Docker 后端不支持）。英文版见 [github-copilot-provider.en.md](./github-copilot-provider.en.md)。

## 1. 目标

1. 在「AI 配置」中新增 **GitHub Copilot** 提供方：用户用自己的 GitHub 账号登录，使用其 Copilot 订阅（含 Volvo 企业账号）。
2. 登录方式为弹窗显示验证码 + 系统浏览器授权（GitHub OAuth Device Flow）。
3. 登录后列出该账号可用的全部模型供选择。
4. Copilot 配置可用于 AI 查询（含数据库工具调用）、连接测试和提示词增强，行为与现有提供方一致。

## 2. 方案决策

| 问题 | 决策 | 原因 |
| --- | --- | --- |
| 调用方式 | 官方 **Copilot SDK**（`@microsoft/copilot-sdk` 2.0.16 稳定版） | GitHub Models 已于 2026-07-30 停用；直接调用 Copilot 内部 API 不是公开用法 |
| 运行位置 | Node sidecar `backend-rs/sidecar/copilot/bridge.mjs` | 与 GenAI Hub 浏览器登录 sidecar 同模式；Rust SDK 目前仅 2.x 预览版且 Windows 构建依赖 OpenSSL |
| 登录 | 后端实现 Device Flow，使用项目自己的 OAuth App | 不借用 VS Code / Copilot CLI 的 Client ID（冒充官方客户端违反 GitHub 条款） |
| OAuth App | Client ID `Ov23liny1IZZq64PF6RM`（公开值，已启用 Device Flow，无需 Secret），可用环境变量 `AIDBQUERY_GITHUB_CLIENT_ID` 覆盖 | Device Flow 不需要 Client Secret |
| 模型循环 | SDK 运行 Agent 循环，唯一工具 `query_database` 回调后端执行 | SDK 不是 OpenAI 兼容接口；SQL 校验、预算、去重、事件仍由后端统一负责 |

## 3. 架构

```
前端 ──HTTP──▶ Rust 后端 ──spawn + NDJSON(stdio)──▶ node bridge.mjs ──▶ Copilot SDK（进程内运行时）──▶ GitHub Copilot
                   ▲                                        │
                   └──────── tool_call / tool_result ───────┘   （query_database 由后端执行只读 SQL）
```

- 每个请求启动一个 sidecar 进程，结束即退出；后端断开（如用户停止查询）时 stdin 关闭，sidecar 中止会话。
- SDK 运行在 `empty` 模式：无任何内置工具（Shell、文件读写等）、不读取自定义指令和配置；Agent 会话的工具白名单只有 `query_database`；所有权限请求一律拒绝。
- 运行时数据目录为 `<DATA_DIR>/copilot`，与用户自己的 `~/.copilot` 隔离；每次会话结束后删除会话记录。
- SDK 认证使用 `github: { token, useLoggedInUser: false }`，不会读取本机 gh / Copilot CLI 登录或 `GH_TOKEN` 等环境变量。

### 3.1 sidecar 协议

- stdin 第 1 行：`{"cmd": "models" | "complete" | "agent", "token", "home", "model", "system", "prompt", "tool", "max_turns", "timeout_s"}`
- stdin 之后：`{"cmd": "tool_result", "call_id", "result"}` 或 `{"cmd": "abort"}`
- stdout：`{"event": "models" | "delta" | "tool_call" | "done" | "error", ...}`；stderr 只用于日志。
- 错误码：`LOGIN_REQUIRED`、`AUTHENTICATION`、`AUTHORIZATION`、`POLICY`、`QUOTA`、`RATE_LIMIT`、`TIMEOUT`、`NODE_TOO_OLD`、`SIDECAR_MISSING` 等，后端转换为带处理建议的中文提示。

## 4. 登录与存储

1. `POST /api/v1/github-copilot/login`：向 GitHub 申请设备码，返回 `login_id`、`user_code`、`verification_uri`；后端在后台按 `interval` 轮询（处理 `slow_down`、过期、拒绝）。
2. 前端弹窗显示验证码，提供「复制验证码并打开 GitHub 授权页」；每 2 秒查询 `GET /api/v1/github-copilot/login/{login_id}`：`pending` → `loading_models` → `ready` / `failed`。
3. 授权后后端读取 GitHub 用户名并通过 sidecar 加载模型列表；状态接口**从不返回令牌**。
4. 保存配置时提交 `copilot_login_id`，后端取出令牌，以现有方式加密写入 `llm_configs.api_key`，用户名写入新列 `github_login`。保存成功后该登录会话立即失效（只能使用一次）；未保存的登录只保存在内存，30 分钟后丢弃；关闭弹窗会调用 `DELETE …/login/{login_id}` 停止轮询。
5. 已保存配置：`GET /llm-configs/{id}/github-copilot/models` 刷新模型列表；`POST /llm-configs/{id}/github-copilot/logout` 清空令牌和用户名；卡片上「重新登录」完成后用 `copilot_login_id` 更新配置。
6. `GET /api/v1/github-copilot/info` 返回 sidecar 是否存在；前端只在可用时显示该提供方（旧后端返回 404 时同样隐藏）。
7. OAuth scope 为 `read:user`。**令牌续期**：GitHub 返回 `expires_in` / `refresh_token` 时（App 开启令牌过期，或 2027-01-05 后新注册的 App 强制如此：access token 8 小时、refresh token 6 个月未用即失效），refresh token 加密存入 `github_refresh_token`，过期时间存入 `github_token_expires_at`。每次使用前检查剩余有效期，普通调用要求至少 10 分钟，AI 查询要求覆盖整个时长预算；不足时用 refresh token 续期，Device Flow 令牌续期无需 Client Secret。续期会轮换令牌对，因此全局串行并在加锁后重新读取数据库，避免并发请求重复续期导致失效。refresh token 被拒绝（`bad_refresh_token`）时自动退出登录并提示重新登录；网络失败且当前令牌仍有效时继续使用。不返回 `expires_in` 的令牌视为不过期，直接使用。

## 5. 模型列表

每个模型返回 `id`、`name`、`vendor`、`multiplier`、`policy_state`、`supports_tools`、`max_context_tokens` 等。前端按厂商分组、可搜索，显示计费倍率（账号返回时）；`policy_state` 非 `enabled` 或不支持工具调用的模型不可选。登录后自动选择第一个可用模型，名称为空时自动填 `GitHub Copilot (<login>)`。Copilot 不使用 Temperature / Max Tokens，表单中隐藏。

## 6. AI 查询行为

- 系统提示词、数据库结构、Skill、语言要求与现有链路相同，另附 SQL 条数和时长预算说明。
- SDK `maxToolTurns` = 「最大轮数」；每次 `query_database` 调用复用 `run_query_tool`：库名校验、SQL 条数预算、重复查询拦截、只读 SQL 校验、执行与截断、`sql` / `result` / `error` SSE 事件。
- 达到 SQL 条数或时长预算后，工具不再执行，返回收尾指令；使用率达 85% 时在工具结果中附收敛提醒；超过时长预算 90 秒仍未结束则中止 sidecar 并报错。
- 模型输出增量作为 `think` 事件流式显示；最终结论来自最后一条不含工具请求的助手消息。
- 历史：Copilot 每次查询新建会话，之前的用户/助手**纯文本**对话渲染进提示词；保存的历史也只含纯文本，切换到其他提供方继续对话不受影响。
- `LLM Time` 只统计模型耗时，不含结构读取和 SQL 执行时间。
- 连接测试、提示词增强、单次 NL→SQL 通过 `send_chat` 走单轮补全（无工具），返回 OpenAI 格式响应，调用方无需改动。

## 7. 打包与运行环境

- 分发方式：`@microsoft/copilot-sdk@2.0.16` 是主包 `aidbquery` 的 **optionalDependency**，由 npm 直接从官方源安装（含 win32-x64 运行时，约 245 MB 解压后），`desktop/scripts/pack.js` 把 `bridge.mjs` 复制到主包 `vendor/copilot/`，启动器通过 `AIDBQUERY_COPILOT_SIDECAR` 告诉后端；Node 从 `vendor/copilot` 向上解析到主包的 `node_modules`。不打入 `aidbquery-runtime-win32-x64`：npm 对单个包有体积上限，0.4.0 首次发布时运行时包 228 MB 被拒（413），因此运行时包保持原样。SDK 安装失败不影响应用，只是 Copilot 不可用（bridge 返回 `SIDECAR_MISSING`），安装脚本会给出提示。
- SDK 需要 Node.js `^20.19.0 || >=22.12.0`。安装脚本：本机 Node < 18 时按原逻辑安装便携版并加入 PATH；本机 Node ≥ 18 但不满足 Copilot 要求时，只下载私有便携版并设置用户变量 `AIDBQUERY_NODE`，**不修改 PATH**。
- `adq doctor` 增加 GitHub Copilot 可用性检查（缺文件或 Node 过低时提示，不算失败）。
- Electron 中 `window.open` / 新窗口链接改为用系统浏览器打开，以便复用浏览器里的 GitHub 与企业 SSO 会话。

## 8. 限制

- 每位用户需要有效的 Copilot 订阅；请求计入该账号的 Copilot 额度。企业组织可能要求管理员批准 OAuth App，或通过策略禁用 Copilot SDK / 部分模型。
- 每次请求启动 sidecar 约 5–10 秒（首次加载运行时较慢）。
- Docker / Python 后端不支持此提供方。

## 9. 验收

1. Rust：`cargo test`；前端：`npm run build`；sidecar：无效令牌返回 `LOGIN_REQUIRED`，缺少令牌返回明确错误。
2. 设备码登录：取消弹窗后登录会话被删除；拒绝授权、验证码过期显示对应提示；状态接口不包含令牌。
3. 企业账号登录后列出模型，按厂商分组；保存后卡片显示账号，「测试」成功。
4. AI 查询：工具调用产生 SQL 与结果事件，返回结论；追问能使用上一轮上下文；停止查询会终止 sidecar。
5. 退出登录后再查询，提示重新登录；在 OpenAI / GenAI Hub 与 Copilot 之间切换配置后，原有字段、refresh token 和登录缓存正确清理。
6. 令牌续期：即将过期时自动续期且新令牌对持久化（refresh token 加密存储）；并发请求只续期一次；refresh token 被拒绝时退出登录；不过期令牌不触发续期。
7. 主包 tarball 含 `vendor/copilot/bridge.mjs` 并声明 SDK 可选依赖；全局安装后 SDK 可从 bridge 解析；`adq doctor` 正确报告 Copilot 可用性；Node 18–20.18 的环境安装后 PATH 不变、`AIDBQUERY_NODE` 指向私有 Node。
