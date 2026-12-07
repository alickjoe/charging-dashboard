# Rust 后端 — 兼容性说明

[English](./COMPAT.en.md)

Rust 后端（`backend-rs/`）可直接替换 Python/FastAPI 后端（`backend/`）。
路由、请求/响应体、状态码、SQLite 表结构和密钥文件格式均保持不变。
本文档列出已知的、有意为之的或无法避免的差异。

## HTTP 层

| 方面 | Python（FastAPI/Starlette） | Rust（axum） |
|------|---------------------------|-------------|
| `json_invalid` 422 的 `ctx.error` | Python `json` 模块的消息 | serde_json 的消息（`type`、`loc`、`msg` 相同） |
| 405 的 `Allow` 头 | 第一个部分匹配路由的方法，按集合顺序（如 `GET`） | 该路径上注册的所有方法，按 axum 顺序（如 `GET,HEAD,POST`） |
| 未处理的 500 | `text/plain`，不带 CORS 头 | `text/plain`，带 CORS 头 |
| 请求体为空且路径参数无效 | 两个错误合并在同一个 422 中返回 | 只返回 `body` 的 `missing` 错误 |
| 响应中的 NaN / ±Infinity | 输出为 `NaN` / `Infinity`（不是合法 JSON） | 输出为 `null` |
| CORS | Starlette `CORSMiddleware` | tower-http `CorsLayer`：来源/方法/凭据相同，回显请求头，`max-age: 600` |
| 末尾斜杠重定向 | 307 跳转到另一种路径 | 相同（307，绝对 `Location`，空响应体） |

## 存储

- 表结构、迁移（`ALTER TABLE` 顺序）和 Fernet 密钥文件（`aidbquery/secret.key`）都相同，可直接复用现有的 `DATA_DIR`。
- 未移植 Python 中未被使用的辅助函数 `SettingsStore.get_many`。

## PostgreSQL

**值**
- NaN / ±Infinity 浮点数输出为 `null`。
- `reg*` 类型输出为数字 OID；`money` 以 `$` 格式的文本输出；range 和 bit 类型以文本输出。
- 未知的二进制类型按 UTF-8 文本输出，不是合法 UTF-8 时输出十六进制。复合（record）值的序列化方式不同。
- interval 按一年 365 天、一个月 30 天换算（与 asyncpg 相同）。

**错误**
- 少见的参数/类型组合的错误文本是对 asyncpg 文本的近似。
- 操作系统/DNS 错误使用 CPython 的措辞（如 `[Errno 111] Connect call failed (...)`）；TLS 握手错误使用 rustls 的措辞，而不是 OpenSSL 的措辞。

**连接与连接池**
- 忽略 DSN 中的查询参数；连接重置语句始终使用 PostgreSQL 的标准集合。
- 命令超时后会丢弃该池化连接。
- `pool_*` 为 null 时按默认值处理；端口大于 65535 时的报错文本不同。
- `execution_time_ms` / `latency_ms` 使用高精度时钟（Windows 上 Python 的 `time.monotonic()` 精度约 15.6 毫秒，因此其数值通常是整数）。

**WSS 隧道**
- 要求子协议的客户端可能会拒绝未返回子协议的服务端。
- 停止隧道只会停止接受新连接，已建立的连接继续运行。
- `POST /connections/test` 使用的临时隧道总会被停止（Python 在创建连接池失败时会泄漏该隧道）。

## LLM / GenAI Hub / Agent

- HTTP 客户端和 JSON 解析器的错误文本使用 reqwest/serde 的措辞，而不是 httpx/Python `json` 的措辞（包括 `/skills/enhance` 中的 JSON 解码错误）。不复刻 httpx 的默认请求头。
- 找不到 node 或 sidecar 脚本时，错误码为 `PLAYWRIGHT_MISSING`（与 Python 缺少 Playwright 时的错误码相同）。sidecar 未输出任何事件就退出时，错误码为 `BROWSER_ERROR`。
- 跳过目录中不是 JSON 对象的部署项。
- Agent 流：容忍格式异常的分片（content 不是字符串、`tool_calls` 为 null）；非字符串的 `sql`/`database` 工具参数按 Python 方式转为字符串；解析结果不是对象的工具参数走错误分支。
- `/nl-query`：调用 LLM 失败且既不是超时也不是认证错误时返回 400；缺少 JSON 键时返回 500；`raw_messages` 历史不是数组时视为空。

## 浏览器自动登录 sidecar（`sidecar/aad-browser`）

Python 进程内的 Playwright 改为 Node.js sidecar（`login.mjs`，基于 playwright-core）。差异如下：

- 意外错误使用错误码 `BROWSER_ERROR`，消息为 `浏览器自动登录出错：…`。
- stdin 输入无效时使用错误码 `CONFIG`，消息为 `sidecar 输入无效：…`。
- `browser.close()` 最多等待 10 秒。若无头 Edge 未及时退出，其进程可能残留。
- 返回的 `host` 字段不包含 URL 中的 userinfo。
- stdin 中的 `debug_dir` 优先于环境变量。

## 运行时打包

- 运行时包只包含 Rust 可执行文件（`backend/aidbquery-backend.exe`）和 sidecar，不再捆绑 CPython。
- sidecar 使用 `AIDBQUERY_NODE` 指定的 Node 运行；未设置时回退为 Electron 可执行文件并设置 `ELECTRON_RUN_AS_NODE=1`。
- 日志级别通过 `RUST_LOG` 配置（默认 `info`）。
