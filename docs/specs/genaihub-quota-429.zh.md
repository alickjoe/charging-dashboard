# GenAI Hub 429（配额超限）适配 — Spec

> English: [genaihub-quota-429.en.md](./genaihub-quota-429.en.md)
>
> 状态：草稿，待评审 · 分支：`fix/genaihub-429-quota`（基于 `main`）· 范围：Rust 后端（`backend-rs`）+ 前端；Python 后端不改

## 1. 背景与问题

用 GenAI Hub 模型做 AI 查询，中途报错：

```text
LLM API 错误 (429): Token limit is exceeded. Try again in 33 seconds.
```

后端日志只有 `stage=llm_api status=429`。查询遇到第一个 429 就终止：没有任何重试，用户只看到网关的原始英文提示。

## 2. GenAI Hub AI Gateway v2 配额模型

来源：Confluence 页面「GenAI Hub AI Gateway v2」及其下 9 个子页面，主要是「Reliability, Quotas, Usage, and Traceability」。

### 2.1 Tier

| Tier | RPM（请求/分钟） | TPM（token/分钟） | 每月 token |
| --- | --- | --- | --- |
| DEFAULT | 100 | 25,000 | 5M |
| TIER_1 | 200 | 50,000 | 10M |
| TIER_2 | 300 | 100,000 | 50M |
| TIER_3 | 500 | 200,000 | 100M |
| TIER_4 | 500 | 200,000 | 500M |
| TIER_5 | 500 | 200,000 | 1B |

- RPM、TPM、月度限额三者相互独立，**先触发哪一个**就返回 429。
- 配额按身份计量。本应用用用户自己的 Entra 账号登录（Direct User），所以**按用户计**：用同一账号（同一环境 + 用户名）的所有配置共享一份配额。
- 网关内部已经会在 Sweden Central / East US 2 之间对可重试的限流最多重试 3 次。如果 429 仍然返回给我们，说明是消费者配额已耗尽，或者上游容量不足。
- 官方对调用方的建议：
  - 处理 429 和临时性 5xx；
  - 遵守返回的重置时间或剩余额度信息；
  - 只做**有上限**的重试，不要立即重试、也不要无限重试；
  - 降低并发；
  - 给用户可控的体验；
  - 需求长期偏高时申请配额评审；
  - 401/403 不重试；
  - 记录 request ID。

### 2.2 为什么 agent 容易触发

- agent 每一轮都会重新发送：系统提示（完整 schema 文本）、历史窗口、之前的工具结果（每条最多 `max_result_rows` 行）。
- 单次请求常见 5k–20k token。一次查询如果一分钟内跑 3–6 轮，就可能超过 DEFAULT 的 25k TPM，甚至超过 TIER_1 的 50k。
- 这不是代码缺陷，而是客户端需要适配的配额限制。

## 3. 需求方决定

| 问题 | 决定 |
| --- | --- |
| 当前 tier | 不清楚 → 在配置里提供 tier 选项，默认最保守的一档（见 §4.2） |
| 遇到 429 自动等待重试 | **默认开启** |
| 每次 LLM 调用最多重试 | **3 次** |
| 每次查询累计等待上限 | **60 秒** |
| 客户端按 tier 主动限速 | **要** |
| 减少每轮 token | **要** |
| 重试是否作用于 OpenAI 兼容 provider | **否**，仅 GenAI Hub |
| 改哪个后端 | **只改 Rust**（Python 保持原样） |

**原则：** §4.1–§4.6 的新行为只对 `provider = genaihub` 的配置生效，`openai_compatible` 配置的行为逐字节保持不变。唯一例外是 §4.7「中断后保留上下文」，它对所有 provider 生效；需求方要求把它并入本 spec。

## 4. 设计

### 4.1 429 自动等待重试（`llm_client::send_chat`）

**范围：** 仅 GenAI Hub，仅状态码 429。5xx 不重试，不在本次范围内，因为网关已经做了跨区域重试。

**等待时间：** 按下列顺序取第一个能拿到的值：

1. 响应头 `retry-after-ms`（毫秒）。
2. 响应头 `Retry-After`（秒数或 HTTP 日期）。
3. `x-ratelimit-reset-tokens` / `x-ratelimit-reset-requests`，例如 `33s`、`1m2s`、`500ms`；两者都有时取较大值。
4. 响应体 `error.message` 匹配 `try again in (\d+(\.\d+)?) seconds?`（不区分大小写）。
5. 兜底指数退避：5 秒、10 秒、20 秒。

在上面结果基础上再加 0–1 秒随机抖动，最后限制在 [1 秒, 60 秒] 区间内。

**上限：**
- 每次 LLM 调用最多重试 **3** 次。
- 整次查询累计等待不超过 **60 秒**。
- 如果下一次需要等待的时间超过剩余预算，**不等待**，直接给出友好错误（§4.5）。
- 以下任一情况不重试，直接给出友好错误：网关提示的是月度额度用完 / 配额耗尽；或者需要等待的时间超过 60 秒。

**接口：**
- `send_chat` 增加可选的重试上下文：剩余等待预算，以及用于通知等待的回调或通道。
- 每次等待前上报 `{attempt, max_attempts, wait_sec, reason}`，由 agent 转成 SSE 事件推给前端。
- 重试发生在读取流式响应体**之前**，不会把半截输出混进结果。

**等待与取消：**
- 等待用 `tokio::time::sleep`。客户端断开连接时 SSE 流会被丢弃，等待也随之取消。
- 等待时间计入 `max_query_seconds`，不改变现有预算的含义。

**日志：**
- 每次 429 记一条 warn 日志：`stage=llm_429 attempt=… wait_ms=… source=header|body|backoff`。
- 同时记录 request ID：取 `x-request-id`、`apim-request-id`、`x-ms-request-id`、`x-correlation-id` 中第一个存在的值。
- 记录所有出现的 `x-ratelimit-remaining-*`。
- 不记录 token 和请求体。

**其他调用方：**
- `llm_service` 中 GenAI Hub 的连接测试和提示词增强调用，使用同样的重试。它们没有 SSE 进度推送，累计等待同样不超过 60 秒。
- `routes/skills.rs` 同理。

### 4.2 客户端主动限速（pacing）

**新字段：** `llm_configs` 表新增 `genaihub_tier TEXT`，通过 `ALTER TABLE … ADD COLUMN` 迁移。取值：`DEFAULT`、`TIER_1` 到 `TIER_5`、`OFF`。
- 新建和已有的 GenAI Hub 配置都默认 **`DEFAULT`**。因为用户不确定自己的 tier，所以取最保守的一档。
- `OFF` 表示关闭限速，只保留 429 重试。
- `openai_compatible` 配置忽略这个字段。

**限速器：**
- 进程级内存限速器，按配额身份 `(genaihub_env, aad_username)` 区分，与网关「按用户计量」一致。
- 维护两个 60 秒滑动窗口：请求数和估算 token 数。
- 阈值取该 tier RPM / TPM 的 **90%**，给同一账号下的其他客户端留余量。

**准入：** 发送请求前先估算 token：
- 提示部分：CJK 字符每个按 1 个 token 计，其余字符按 `ceil(字符数 / 4)` 计，另加工具定义的固定额度。
- 补全预留：`min(max_tokens, 1024)`。
- 流结束后修正记录：响应里有 `usage` 就用 `usage`，否则按实际输出的字符数。

如果加上这次请求会超过窗口阈值，就等到最早的记录过期后再发送。

**特殊情况：**
- 单次请求的估算值本身就超过整个窗口阈值时（例如 schema 特别大），等窗口清空后照样发送，避免死锁。
- 限速等待和 §4.1 的 429 等待**共用同一个 60 秒预算**。预算不够时不再等待，直接发送交给网关判断；如果因此收到 429，仍按 §4.1 处理。
- 月度额度不做本地预判，因为无法知道其他客户端用了多少。

每次限速等待同样推送 SSE 进度事件（§4.4）。

### 4.3 减少每轮 token（仅 GenAI Hub）

只改发给模型的 `request_messages`；持久化的 `messages` 和会话历史不变。

**压缩较早的工具结果：**
- 最近 2 条 `role=tool` 消息保留完整内容。
- 更早的 `role=tool` 消息如果超过 2,000 字符，截成前 2,000 字符，并在末尾追加标记：`…[truncated N chars; the SQL is listed in the run ledger, re-run it if the detail is needed]`。
- run context（ledger）里仍然列出所有已执行的 SQL，模型不会丢失上下文。

schema 文本和历史窗口大小（`max_history_messages`）不变，现有设置的含义保持不变。

记录日志 `stage=token_trim tool_msgs=… saved_chars=…`。

### 4.4 SSE 进度事件（前端）

新增事件类型 `status`：

```json
{"kind": "rate_limit_wait", "wait_sec": 33, "attempt": 1, "max_attempts": 3, "reason": "429|pacing"}
```

**前端处理：**
- `queryStreamManager.ts` 处理 `status` 事件。
- 回答区显示一条临时提示：
  - 429：「GenAI Hub 配额限流，N 秒后重试（第 1/3 次）…」；
  - pacing：「按配额 tier 控制请求速率，等待 N 秒…」。
- 提示每秒倒计时，下一轮开始或查询结束时消失。
- **不**持久化到会话或消息块中。

**兼容性：** 旧前端会忽略未知事件（现有 `switch` 没有会抛错的 `default` 分支）；旧后端不会发出这个事件。

### 4.5 友好错误信息

重试次数或等待预算用尽、或遇到不可重试的 429 时，`error_detail` 对 GenAI Hub 429 返回：

> GenAI Hub 配额限流（429，当前配置 tier：DEFAULT，25,000 token/分钟）。已重试 N 次、共等待 M 秒仍失败。建议：稍后再试；减少所选数据库或表以缩小 schema；在 Backstage 查看 tier，申请更高 tier 或配额评审。网关原文：<原始信息>（request-id: …）

如果网关提示的是月度额度用完，要明确说明等待无效。

### 4.6 配置界面（`LLMConfigPage.tsx`）

provider 为 GenAI Hub 时新增「配额 Tier」下拉框。每个选项标注对应的 RPM 和 TPM，另加「关闭（仅重试）」；默认 `DEFAULT`。

帮助文字说明：tier 可以在 Backstage 查到；选得偏低只会让查询变慢，选得偏高可能会触发 429。

i18n 增加中英文键。

创建、更新、读取接口（`routes/llm.rs`）支持 `genaihub_tier` 字段，并校验取值；非法值返回 422，与现有 `genaihub_env` 的校验方式一致。

### 4.7 中断后保留会话上下文（所有 provider）

**现象：** 查询因 429 中断后，用户发送「从中断处继续」，模型回答说没有之前的问题和结果。

**根因：** 这与 Rust 重写无关。Python 后端的逻辑完全相同，从 2026-06 引入会话历史时就已存在。

- 每次请求只把会话中**最后一条**记录的 `raw_messages` 作为 LLM 历史（`get_latest_raw_messages`）。
- 遇到 LLM API 错误（非 200）或 GenAI Hub 认证失败时，agent 的 `done` 事件不带 `conversation_messages`，路由层因此存入 `raw_messages = "[]"`。
- 客户端断开或内部错误时的部分保存，存的也是 `"[]"`。
- 结果是下一次提问会丢掉**全部**上下文，而不只是被中断的这一轮。数据库已核实：会话 39 第 234 行的 `raw_messages = []`。
- 其他几类中断本来就会保留上下文：流超时、预算用完、轮次上限、输出被截断。

**修复：**

1. **LLM API 错误 / 认证失败**（`agent/mod.rs`）：与其他提前结束的路径一样，`done` 事件带上 `conversation_messages`（`conversation_json(&messages, max_history_messages)`）和 `llm_time_ms`。
   - 出错发生在两轮之间，此时这一轮的 assistant 输出还没有追加进去；每条带 `tool_calls` 的 assistant 消息都已有对应的工具结果，所以可以安全保存。
   - 错误块末尾追加提示「可继续提问接着分析」。
2. **部分保存**（`routes/nl_query.rs`，客户端断开或内部错误）：不再存 `"[]"`，改为存本次请求开始时加载的历史（`history_messages`）加上本轮问题 `{"role":"user","content":question}`。
   - 被中断这一轮里不完整的工具调用序列仍然不会保存。
   - 之前的轮次和本轮问题都会保留。
3. 两项修复都对**所有 provider** 生效，只影响出错后保存的内容；成功的查询不受影响。

## 5. 改动清单

| 文件 | 改动 |
| --- | --- |
| `backend-rs/src/services/llm_client.rs` | 429 重试、等待时间解析、request ID 与 ratelimit 日志、友好的 `error_detail` |
| `backend-rs/src/services/genaihub/rate_limiter.rs`（新增） | tier 表、滑动窗口限速器、token 估算 |
| `backend-rs/src/services/agent/mod.rs` / `helpers.rs` | 重试上下文与 SSE `status`；`request_messages` 中压缩工具结果；用 usage 修正记录 |
| `backend-rs/src/services/llm_service.rs`、`routes/skills.rs` | 使用重试（不推送进度事件） |
| `backend-rs/src/store/{ddl.rs,mod.rs}`、`routes/llm.rs` | `genaihub_tier` 列、迁移、读写与校验 |
| `frontend/src/services/queryStreamManager.ts` + 回答区组件 | 处理并显示 `status` 事件 |
| `frontend/src/pages/LLMConfigPage.tsx`、`frontend/src/i18n/locales/{zh,en}.json` | tier 下拉框与文案 |
| `backend-rs/src/services/agent/mod.rs`、`backend-rs/src/routes/nl_query.rs` | §4.7：LLM API 错误、认证失败和部分保存时保留上下文 |

Python 后端和现有设置项均不变；`openai_compatible` 的行为除 §4.7 出错后保留上下文外也不变。

## 6. 测试

**Rust 单元测试：**
- 等待时间解析：覆盖 `Retry-After`（秒数 / 日期）、`retry-after-ms`、`x-ratelimit-reset-*`（`1m2s` / `500ms`）、响应体文本和兜底值。
- 上下限截断和抖动范围。
- 重试逻辑（本地 mock server）：
  - 429 → 429 → 200 最终成功；
  - 连续 4 次 429，重试 3 次后失败；
  - 需要等待的时间超过预算时立即失败；
  - `openai_compatible` 不重试。
- 限速器：
  - 超过窗口时会等待；
  - 单次超大请求不会死锁；
  - 同一身份共享限额；
  - `OFF` 不限速。
- 工具结果压缩：
  - 只截断较早的结果；
  - 持久化消息不受影响。
- 迁移：旧数据库补上新列，默认值为 `DEFAULT`。
- 上下文保留：
  - mock LLM 返回 500，或返回不再重试的 429 后，`done` 事件中带有 `conversation_messages`，下一次请求的历史包含之前的轮次和本轮问题；
  - 部分保存时存的是之前的历史加本轮问题，不再是 `[]`。

**回归与手工验证：**
- `cargo test` 和 `npm run build` 通过。
- 在 QA 用「GenAI QA」配置手工验证：
  1. tier 设为 DEFAULT，跑一个多轮查询：出现倒计时提示，查询能完成。
  2. tier 设为 OFF，遇到真实 429 时自动重试并完成，或者给出友好错误。
  3. 确认后端日志里有 request ID 和限流相关的响应头。

## 7. 验收标准

1. GenAI Hub 查询遇到 429 时自动重试：每次调用最多 3 次，每次查询累计等待不超过 60 秒；界面显示倒计时，查询继续进行。
2. 无法重试或重试用尽时，显示包含 tier、建议和 request ID 的友好提示。
3. 开启 tier 限速后，典型的多轮查询很少再触发网关 429。
4. 较早的工具结果较长时，请求 token 量下降，回答质量没有明显退化。
5. 除 §4.7 外，`openai_compatible` 配置和 Python 后端的行为与之前完全一致。
6. 查询因 LLM 错误、认证失败或连接断开而中断后，发送「继续」时上下文仍在：模型知道原来的问题和已经完成的步骤。

## 8. 待确认

- 还没有抓到真实的 429 响应头，所以解析逻辑兼容多种来源；实施时再根据日志确认实际的响应头。
- `stream_options.include_usage` 是否被所有 `gaih-*` / on-prem 模型接受尚未验证。目前只在响应碰巧返回 usage 时使用；如果要主动开启，需要单独验证。
