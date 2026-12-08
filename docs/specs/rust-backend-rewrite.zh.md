# 后端 Rust 重写 Spec

> 中文版 · [English version](./rust-backend-rewrite.en.md)
>
> 状态：**草案（待评审）** · 分支：`feat/rust-backend` · 基线：`origin/main` @ `2bd62e0`（含 GenAI Hub #7）
>
> 中英两版内容等价。如有出入，以本次评审通过的版本为准，并且两版须同步修订。

---

## 1. 背景与目标

### 1.1 现状

AI DB Query 的后端是 Python 3.12 + FastAPI（[backend/app](../../backend/app)），约 5,000 行。主要组成：

| 模块 | 作用 |
|------|------|
| [main.py](../../backend/app/main.py) | 应用入口、lifespan（初始化 SQLite、建连接池；关闭时释放连接池、停止隧道）、CORS、`/health`、`/api/v1/setup/status` |
| [sqlite_store.py](../../backend/app/sqlite_store.py) | 配置库 `config.db`：DDL、迁移、Fernet 加密、各 Store |
| [database.py](../../backend/app/database.py) | asyncpg 连接池、SSL 尝试顺序、隧道桥接 |
| [ws_tunnel.py](../../backend/app/ws_tunnel.py) | 本地 TCP ⇄ WSS 隧道（企业网络模式） |
| [routers/](../../backend/app/routers) | 8 个路由模块，共 46 个端点 |
| [services/](../../backend/app/services) | 数据浏览、图表、SQL 校验、单轮 NL→SQL、Agent 流式查询、AI 查询设置、LLM 客户端、GenAI Hub（Entra ID） |
| [schemas/](../../backend/app/schemas) | Pydantic 请求/响应模型 |

部署形态有四种，全部启动同一个 Python 后端：

1. **Docker**：[backend/Dockerfile](../../backend/Dockerfile)、[docker-compose.yml](../../docker-compose.yml)，`uvicorn app.main:app --host 0.0.0.0 --port 8000`。
2. **npm 桌面版（`adq`）**：[desktop/launcher/backend.js](../../desktop/launcher/backend.js) 用随包的便携 CPython 执行 `python -m uvicorn`，监听 `127.0.0.1:<8000 或 8001..8099>`。运行时包由 [scripts/build-runtime.ps1](../../scripts/build-runtime.ps1) 构建，内含 playwright，并驱动系统 Edge。
3. **Electron 安装包**：[electron/main.js](../../electron/main.js) 启动 PyInstaller 打出的 `aiquery-backend.exe`（[scripts/backend.spec](../../scripts/backend.spec) + [backend/run.py](../../backend/run.py)，监听 `0.0.0.0:8000`）。
4. **本地开发**：`uvicorn app.main:app --reload`。

### 1.2 目标

- 用 Rust 实现一个**功能和外部行为与现有 Python 后端严格一致**的后端服务 `backend-rs`，**最终替换** Python 后端。
- **严格兼容**（D2）：URL、HTTP 方法、状态码、JSON 字段与顺序、中文错误文案、SSE 事件序列、SQLite 库文件、Fernet 密钥文件都与 Python 版一致。同一个 `DATA_DIR` 和密钥文件，两种后端可以**互相替换**（不能同时运行，见 §6.6）。
- 前端、Electron、npm 启动器在切换后端时**不需要做任何修改**。
- 降低桌面版的体积和冷启动时间：不再需要便携 CPython 和 site-packages。

### 1.3 非目标

- **不修改现有任何功能和实现**：本分支和实施阶段（M0–M6）都不改动 `backend/`、`frontend/`、`desktop/`、`electron/`、`scripts/`、现有 workflow 和 Dockerfile。所有工作只**新增**文件（D1、D5）。
- 不新增业务功能，不修复 Python 版中已有的行为怪癖（"bug 兼容"，见 §2.4）。
- 不改变 API 契约，不新增鉴权。
- 本 spec 不包括前端改造。

### 1.4 已确认决策（2026-12，与需求方澄清）

| # | 决策 |
|---|------|
| D1 | **最终替换**。spec 中规划切换路线（打包、CI、launcher 改为启动 Rust 二进制）；本分支先只出 spec。 |
| D2 | **严格兼容**，同一个 `DATA_DIR` 两个后端可互换。 |
| D3 | GenAI Hub 的"浏览器自动登录"**复用 Node**：Rust 调用一个 Node + Playwright 小脚本作为 sidecar。 |
| D4 | 技术栈：**axum + tokio + tokio-postgres/deadpool-postgres + rusqlite + reqwest + tokio-tungstenite + fernet**。 |
| D5 | spec 中写出打包、CI、launcher 集成的设计（Rust 版 Dockerfile、CI 构建 job、launcher 开关选择后端）。实施阶段只新增文件，不修改现有文件。修改现有文件的切换工作单独作为 M7，需另行批准。 |
| D6 | 文档中英双版：`docs/specs/rust-backend-rewrite.zh.md` 和 `rust-backend-rewrite.en.md`。后续新增文档同样要有中英两版。 |
| D7 | 分支 `feat/rust-backend`，提交后用 gh（alickjoe）开 Draft PR。 |

---

## 2. 兼容性契约（总则）

### 2.1 权威来源

**唯一权威是 Python 源码**（基线 `2bd62e0`，以及之后合入 main 的变更）。本 spec 是对源码的结构化描述，两者冲突时以源码为准，并回头修订本 spec。已知的一处冲突：[conversation-skill-binding.md](./conversation-skill-binding.md) 写的是 `ConversationSkillsResponse` 返回 `skill_ids`，代码实际返回 `{id, bound_skill_ids}`，以代码为准。

Python 后端在 Rust 版完成切换之前仍可能演进。每个里程碑开始时都要 diff `backend/` 的增量，并同步到 Rust 版和本 spec（§15 同步机制）。

### 2.2 兼容面清单（必须一致）

| 面 | 要求 |
|----|------|
| 路由 | 46 个端点的路径、方法、路径参数类型、查询参数名和默认值（§5.2） |
| 状态码 | 成功码（200/201/204）、业务错误码（400/404/409/502/504）、校验错误 422、未知路由 404、方法不允许 405 |
| 响应体 | 字段名、**字段顺序**、`null` 与缺省的区别、`response_model` 过滤（例如不能泄露 `password`） |
| 错误体 | `{"detail": "<中文文案>"}`；GenAI Hub 登录错误为 `{"detail": {"code", "message"}}`；422 为 FastAPI/Pydantic v2 结构（§5.4） |
| 中文文案 | 所有面向用户的字符串**逐字一致**，包括全角标点、emoji 和空格 |
| SSE | 事件类型、字段、顺序、`data: <json>\n\n` 帧格式，以及 JSON 文本的分隔符和转义（§11.1） |
| LLM 请求 | 发给 LLM 的 URL、头、JSON 请求体（system prompt、工具定义、历史裁剪结果、提醒文本），必须在字节层面等价 |
| SQLite | 库路径、DDL、列顺序、默认值、迁移顺序、存储格式（JSON 列、时间文本、加密字段） |
| 加密 | Fernet 密钥文件位置、格式和权限；加密字段集合；legacy base64 回退和迁移 |
| 环境变量 | 名称、默认值、语义（§13） |
| 进程 | 默认监听 `0.0.0.0:8000`，支持 `--host`/`--port`；`/health` 返回 200 `{"status":"ok"}` |

### 2.3 字符串语义

Python 的 `str` 以 **Unicode 码点**为单位，Rust 的 `String` 以字节为单位。所有涉及长度和截断的逻辑都要按码点实现，例如：

- `question[:30]`（会话标题）
- `str(exc)[:300]`
- `detail[:500]`
- ledger 的 60 行 / 6,000 字符上限
- 缓存 payload 的 20,000 字符上限
- 退化检测的 2,000 字符窗口

统一使用 `util::pystr` 提供的 `py_slice`、`py_len`、`py_strip` 和 `py_splitlines`。`py_strip` 的空白集合与 Python 的 `str.strip()` 一致，包含 `\x1c`–`\x1f`。

### 2.4 允许的差异（白名单）

只有以下几类差异允许存在，并且必须在 `backend-rs/COMPAT.md`（中英双版）中逐条登记：

1. **底层库异常文本**：Python 中用 `str(e)` 拼进文案的底层异常，例如 OSError、httpx、websockets 抛出的异常。文案前缀必须一致，冒号后的异常描述允许不同。**例外**：PostgreSQL 服务端返回的错误必须一致（用 `DbError::message()`，与 asyncpg 的 `str(PostgresError)` 对齐）。
2. **日志**：日志格式和内容不属于契约，但关键日志点（带 `cid=` 的 stage 日志）要保留，方便排障。
3. **`/docs`、`/redoc`、`/openapi.json`**：前端不使用这些 FastAPI 自动生成的文档。Rust 版通过 `utoipa` 提供 `/openapi.json`（内容不要求和 FastAPI 逐字一致），`/docs` 可选。
4. **HTTP 头**：例如 `server`、`date`，以及 chunked 与 content-length 的差别。`content-type`、CORS 头、SSE 的 `Cache-Control`/`X-Accel-Buffering` 必须一致。
5. **安装提示类文案**：提示用户安装依赖的文案（例如 `PLAYWRIGHT_MISSING` 的 message）。`code` 必须一致，message 改为 Rust 部署形态下正确的指引。
6. **性能和计时**：`execution_time_ms`、`latency_ms`、`llm_time_ms` 等耗时数值。

---

## 3. 总体架构

### 3.1 目录结构（新增）

```text
backend-rs/
├── Cargo.toml                # workspace，单 crate 起步
├── rust-toolchain.toml       # 固定 stable 版本（MSRV 1.85，edition 2024）
├── COMPAT.md / COMPAT.en.md  # §2.4 差异登记
├── src/
│   ├── main.rs               # CLI 参数、tracing、启动和关闭
│   ├── app.rs                # Router 组装、CORS、fallback、AppState
│   ├── config.rs             # 环境变量（§13）
│   ├── error.rs              # ApiError → {"detail": ...}；422 构造
│   ├── json.rs               # Python 兼容的 JSON 编码（§5.3、§11.1）
│   ├── util/pystr.rs         # 码点语义字符串工具
│   ├── store/                # rusqlite：ddl.rs、migrate.rs、crypto.rs、*_store.rs
│   ├── pg/                   # pool.rs、ssl.rs、value.rs（PG → JSON）、timeout.rs
│   ├── tunnel.rs             # WSS 隧道管理器
│   ├── routes/               # 与 Python routers 一一对应
│   ├── schemas/              # serde 请求/响应结构，含校验
│   └── services/
│       ├── sql_validator.rs
│       ├── db_explorer.rs
│       ├── chart.rs
│       ├── autocomplete.rs
│       ├── ai_query_settings.rs
│       ├── llm_client.rs
│       ├── llm_service.rs        # 单轮 nl-query
│       ├── agent/                # mod.rs（主循环）、prompts.rs、memo.rs、budget.rs、degeneration.rs、history.rs
│       └── genaihub/             # environments.rs、errors.rs、oauth.rs、token_manager.rs、catalog.rs、browser_sidecar.rs
├── sidecar/aad-browser/      # Node + Playwright 浏览器登录脚本（§10.6）
│   ├── package.json          # 依赖 playwright-core
│   └── login.mjs
├── tests/                    # Rust 单元/集成测试
└── parity/                   # Python ⇄ Rust 对拍测试工具（§14.2）
```

### 3.2 模块映射

| Python | Rust |
|--------|------|
| `main.py` | `main.rs` + `app.rs` |
| `sqlite_store.py` | `store/*` |
| `database.py` | `pg/pool.rs`、`pg/ssl.rs` |
| `ws_tunnel.py` | `tunnel.rs` |
| `routers/connections.py` + `connection_admin.py` | `routes/connections.rs` |
| `routers/databases.py` | `routes/databases.rs` |
| `routers/charts.py` | `routes/charts.rs` |
| `routers/custom_query.py` | `routes/custom_query.rs` + `services/autocomplete.rs` |
| `routers/llm.py` | `routes/llm.rs`（配置、设置、GenAI Hub）、`routes/nl_query.rs`（nl-query、nl-query-stream） |
| `routers/conversations.py` | `routes/conversations.rs` |
| `routers/skills.py` | `routes/skills.rs` |
| `services/*.py` | `services/*`（同名） |
| `services/genaihub/entra_browser.py` | `sidecar/aad-browser/login.mjs` + `services/genaihub/browser_sidecar.rs` |
| `schemas/*.py` | `schemas/*` |

### 3.3 运行时模型

- 使用 tokio 多线程运行时。`AppState`（`Arc`）中包含：
  - `pools: RwLock<HashMap<String, Option<Pool>>>`
  - `tunnels: TunnelManager`
  - `genaihub: TokenManager`（内存中的 access token、每个 key 一把锁、最近一次错误）
  - `catalog_cache`
  - `learned_no_temperature: Mutex<HashSet<String>>`
  - `background_saves: JoinSet`
- SQLite 和 Python 一样，**每次操作新开一个连接**，在 `spawn_blocking` 中执行。连接打开后执行 `PRAGMA journal_mode=WAL` 和 `PRAGMA foreign_keys=ON`，并设置 `busy_timeout=5000`，与 Python `sqlite3` 默认的 5 秒超时一致。
- 关闭流程：收到 SIGINT、SIGTERM 或 Windows 的 Ctrl-C/Ctrl-Break 后，axum 优雅停机，然后关闭所有连接池，再停止所有隧道。对 `background_saves` 最多等待 5 秒，与 uvicorn 停机时尚未完成的任务行为相当。

---

## 4. 技术选型

| 领域 | crate | 说明 |
|------|-------|------|
| HTTP | `axum 0.8`、`tower-http`（cors、trace） | 路由、提取器、SSE（`axum::response::sse` 或自建 body 流，帧格式必须逐字一致，§11.1） |
| 异步 | `tokio` | `spawn_blocking` 跑 SQLite；`time::timeout` 实现各类超时 |
| PostgreSQL | `tokio-postgres`、`deadpool-postgres`、`tokio-postgres-rustls`、`rustls` | 自定义 `ServerCertVerifier`，**不校验证书**，与现状一致；不依赖 OpenSSL，便于 Windows 构建 |
| SQLite | `rusqlite`（`bundled`） | 与 Python 共用同一个库文件格式 |
| 加密 | `fernet` | 与 `cryptography.fernet` 互通（同一个 key 文件，token 可互相解密） |
| HTTP 客户端 | `reqwest`（rustls、stream、json） | OpenAI 兼容配置用 `danger_accept_invalid_certs(true)`（对应 `verify=False`）；GenAI Hub 默认校验证书，受 `AIDBQUERY_GENAIHUB_INSECURE_TLS` 控制 |
| WebSocket | `tokio-tungstenite`（rustls） | WSS 隧道；`permessage-deflate` 关闭；子协议 `binary` |
| JSON | `serde`、`serde_json`（`preserve_order`、`arbitrary_precision`）+ 自研 `json.rs` | 字段顺序；Python 风格的浮点数和分隔符（§5.3） |
| 正则 | `regex`；需要 lookaround 时用 `fancy-regex` | 逐个对照 Python `re` 的标志（`I`/`S`/`M`）和 Unicode 语义 |
| 日志 | `tracing`、`tracing-subscriber` | 输出到 stdout/stderr，launcher 照常收集 |
| CLI | `clap` | `--host`（默认 `0.0.0.0`）、`--port`（默认 `8000`） |
| OpenAPI | `utoipa`（可选） | `/openapi.json` |
| 测试 | `tokio::test`、`wiremock`、`testcontainers`（可选）、`insta` | 单元测试、HTTP mock、快照 |

---

## 5. HTTP 层契约

### 5.1 通用行为

- **CORS**：`CORS_ORIGINS` 按逗号分隔，每项 trim 后去掉空项；允许携带凭据；允许所有方法和请求头（与 Starlette `CORSMiddleware` 一致，包括预检请求的响应头和 `vary: Origin`）。
- **成功响应**：`application/json`。204 不带响应体。
- **JSON 编码**：与 Starlette `JSONResponse` 一致，即 `ensure_ascii=False`（中文不转义）、紧凑分隔符 `,`/`:`。浮点数按 Python `repr` 规则输出（§5.3）。
- **错误**：`HTTPException(status, detail)` 对应 `{"detail": <detail>}`，`detail` 可以是字符串或对象。未匹配的路由返回 404 `{"detail":"Not Found"}`；方法不匹配返回 405 `{"detail":"Method Not Allowed"}`，并带 `allow` 头。
- **尾斜杠**：FastAPI 默认的 `redirect_slashes`。路径带多余的 `/` 而去掉后能匹配某个路由时，返回 307 并重定向到无斜杠的路径。Rust 版要实现同样的行为。
- **路径参数**：`{config_id}`、`{conversation_id}`、`{skill_id}`、`{query_id}` 为 int，解析失败时返回 422（不是 404）。路由顺序和 FastAPI 声明顺序一致，例如 `/conversations/user-questions` 要先于 `/{conversation_id}` 匹配。
- **`response_model` 过滤**：响应只包含模型中声明的字段，按声明顺序输出，未设置的字段输出默认值。

### 5.2 端点清单

所有路径都以 `/api/v1` 为前缀（`/health` 除外）。"错误"一列只列主要业务错误，完整文案以源码为准，并通过对拍测试覆盖。

**系统**

| 方法 | 路径 | 成功 | 说明 |
|------|------|------|------|
| GET | `/health` | 200 | `{"status":"ok"}` |
| GET | `/setup/status` | 200 | `{"needs_setup": 无连接 && 无 LLM 配置}` |

**连接（connections + connection_admin）**

| 方法 | 路径 | 成功 | 要点和错误 |
|------|------|------|-----------|
| GET | `/connections` | 200 | `{"connections":[...]}`，每项 `status:"unknown"`，不含密码 |
| POST | `/connections/{name}/test` | 200 | `TestConnectionResponse` |
| POST | `/connections/test` | 200 | 用临时参数测试，连接池大小 1–2；隧道使用临时 key `temp-test-<uuid>`，测试完拆除 |
| POST | `/connections` | 201 | 名称已存在返回 409；建连接池失败时**删除刚写入的行**并返回 400 `无法建立连接: ...` |
| PUT | `/connections/{name}` | 200 | 没有任何字段时返回 400 `未提供任何更新字段`；空字符串或 None 的字段保留原值（包括两个密码）；更新后重建连接池；`tunnel_mode` 关闭时停止隧道 |
| DELETE | `/connections/{name}` | 204 | 不存在时返回 404 |

**数据浏览和注解（databases）**

| 方法 | 路径 | 要点 |
|------|------|------|
| GET | `/connections/{name}/schemas` | 排除 `pg_catalog` 和 `information_schema` |
| GET | `/connections/{name}/tables?schema=public` | 每项 `{table_name, schema, row_count_estimate, table_type}` |
| GET | `/connections/{name}/tables/{t}/columns` | 每项 `{column_name, data_type, is_nullable, is_primary_key}` |
| GET | `/connections/{name}/tables/{t}/data` | `page>=1`，`page_size` 1–200，`order_by`/`order_dir`，`time_column`/`time_from`/`time_to`（参数转换为 `::timestamptz`）；列名按字母排序；返回 `{page, page_size, total_rows, total_pages, columns, rows}`；`ValueError` 对应 404 |
| GET/PUT/DELETE | `/connections/{name}/annotations` | PUT 为 upsert，返回 201；DELETE 使用 `?table_name=&column_name=`，不存在时返回 404 `注解不存在` |

**图表**

| POST | `/connections/{name}/tables/{t}/chart-data` | `aggregation` ∈ sum/avg/count/none；`group_by` ∈ date_trunc_day/hour/month/none；`limit` 1–500；labels 转为字符串，data 转为 float（null→0）；系列名为 `"{y} (AGG)"`；错误返回 400 |
|---|---|---|

**自定义查询**

| 方法 | 路径 | 要点 |
|------|------|------|
| POST | `/connections/{name}/query` | 先校验，再 `SET TRANSACTION READ ONLY` 后执行；返回 `{columns, rows, execution_time_ms}`；失败返回 400 `SQL 执行失败: ...` |
| GET/POST | `/connections/{name}/queries` | POST 返回 201；冲突返回 409 `创建失败: ...` |
| PUT/DELETE | `/connections/{name}/queries/{query_id}` | 不存在时返回 404 `查询不存在` |
| GET | `/connections/{name}/autocomplete?prefix=&sql=` | 内置 SQL 关键字表、别名解析正则、1/2/3 段前缀逻辑，**逐条移植** |

**LLM 配置、设置和 GenAI Hub（llm）**

| 方法 | 路径 | 要点 |
|------|------|------|
| GET/POST | `/llm-configs` | POST 返回 201，重名返回 409；`provider` 校验见 §10.1 |
| PUT/DELETE | `/llm-configs/{config_id}` | 合并校验、切换 provider 的规则和 token 缓存清理（§10.1） |
| POST | `/llm-configs/{config_id}/test` | 超时 15 秒（GenAI Hub 为 60 秒），`max_tokens` 5（GenAI Hub 为 16），消息为 "Hi" |
| GET/PUT | `/ai-query-settings` | §12.5 |
| GET | `/genaihub/environments` | `[{key,label,base_url}]` |
| POST | `/genaihub/login` | 返回 `{account, expires_at, models, models_error}`；认证错误返回 400 `{"detail":{"code","message"}}` |
| GET | `/llm-configs/{id}/genaihub/status` | `GenaihubStatusResponse` |
| GET | `/llm-configs/{id}/genaihub/models` | 不会触发浏览器登录；认证错误返回 400 `{code,message}`；HTTP 错误返回 502 `模型目录获取失败: ...` |
| POST | `/llm-configs/{id}/genaihub/logout` | 204 |
| POST | `/nl-query` | 旧的单轮 NL→SQL，LLM 超时 90 秒 |
| POST | `/nl-query-stream` | SSE，见 §11 |

**会话（conversations）**

| 方法 | 路径 | 要点 |
|------|------|------|
| GET | `/conversations` | 按 `updated_at DESC` 排序；`message_count` 只统计 user 消息 |
| GET | `/conversations/user-questions` | 去重后的问题列表，最新的在前 |
| GET | `/conversations/{id}` | 详情；`skill_ids` 是所有消息的历史并集（升序），`bound_skill_ids` 取会话列 |
| POST | `/conversations` | 201 |
| PUT | `/conversations/{id}/skill-ids` | 去重；有未知 id 时返回 400 `未知技能 ID: [...]`；返回 `{id, bound_skill_ids}`；**不更新** `updated_at` |
| DELETE | `/conversations/{id}` | 204 |

**技能（skills）**

| 方法 | 路径 | 要点 |
|------|------|------|
| GET/POST | `/skills` | 重名返回 409 |
| GET/PUT/DELETE | `/skills/{skill_id}` | 删除技能时，同时从所有会话的绑定中移除该 id |
| POST | `/skills/enhance` | 使用默认 LLM 配置，没有则用第一个；temperature 0.3，`max_tokens` 2048，超时 120 秒；LLM 出错返回 502，超时返回 504，GenAI Hub 认证失败返回 502 `GenAI Hub 认证失败 [code]: msg` |

### 5.3 值的序列化

PostgreSQL 查询结果有两条序列化路径，两条路径的规则**不同**，都必须复现。

**A. REST 响应**（`/data`、`/query`、`/chart-data` 等）走 FastAPI 的 `jsonable_encoder` 和 Pydantic v2 的 JSON 模式。
**B. SSE 和工具结果**（`result` 事件、发给 LLM 的工具 payload）走 `json.dumps(..., ensure_ascii=False, default=str)`，即无法原生序列化的类型调用 `str(value)`。

| asyncpg 返回的 Python 类型（PG 类型） | A（REST） | B（SSE/工具） |
|-------------------------------------|-----------|---------------|
| `int`（int2/4/8） | number | number |
| `float`（float4/8） | number（Python repr）；NaN/Inf 的行为以金样为准 | `NaN`/`Infinity` 字面量（`json.dumps` 默认 `allow_nan=True`） |
| `Decimal`（numeric） | 以金样为准（Pydantic v2 在 Any 字段中通常输出字符串） | `str(Decimal)`，例如 `"12.30"`、`"1E+3"` |
| `datetime`（timestamp/timestamptz） | ISO 8601，`T` 分隔，UTC 写为 `Z` | `str()`，空格分隔，带 `+00:00` |
| `date`、`time`、`timedelta`（interval） | ISO 格式；timedelta 用 ISO 8601 时长（例如 `P1DT2H`） | `str()`，例如 `1 day, 2:00:00` |
| `UUID` | 字符串 | 字符串 |
| `bool`、`None` | true/false/null | 同左 |
| `str`（text/varchar/enum，**json/jsonb 默认作为 str 返回**） | 字符串 | 字符串 |
| `bytes`（bytea） | 以金样为准 | `str(b'..')` 形式 |
| `list`（数组） | 数组，元素递归套用规则 | 同左 |
| `asyncpg.Record`/其他（inet、cidr、range、几何类型等） | 以金样为准 | `str()` |

实现要求：

- `pg/value.rs` 定义 `PgValue` 枚举，按 OID 对内置类型做二进制解码，并提供 `to_rest_json()` 和 `to_py_str_json()` 两个出口。
- 未知 OID（扩展类型）：如果二进制载荷是合法 UTF-8 就按文本处理，否则输出十六进制字符串。登记到 COMPAT.md。
- Python 风格的浮点格式（`json.rs::py_float_repr`）：最短往返表示；指数形式的条件为 `exp < -4 || exp >= 16`；指数写成 `e-05`/`e+16`（至少两位）；整数值的浮点数带 `.0`。
- **M0 交付物**：针对上表每一种类型，各取一个代表值，由 Python 版生成 A/B 两条路径的金样 JSON（`parity/golden/values/*.json`）。标"以金样为准"的格子以金样为最终依据。

### 5.4 422 校验错误

格式与 FastAPI/Pydantic v2 一致：

```json
{"detail":[{"type":"greater_than_equal","loc":["body","page_size"],"msg":"Input should be greater than or equal to 1","input":0,"ctx":{"ge":1}}]}
```

需要覆盖的错误类型：

- `missing`、`json_invalid`、`model_attributes_type`
- `int_parsing`、`int_from_float`、`float_parsing`、`bool_parsing`、`string_type`
- `greater_than_equal`、`less_than_equal`、`literal_error`
- `value_error`（`model_validator` 抛出的 `ValueError`，例如 `OpenAI 兼容配置需要填写 api_base 和 api_key`，msg 前缀为 `Value error, `）

`url` 字段（Pydantic 的错误文档链接）要和当前 Pydantic 版本一致，版本号以金样为准。前端只把 `detail` 为字符串的情况展示给用户，但 422 的结构仍然属于契约。

---

## 6. 配置库（SQLite）

### 6.1 位置

- `DATA_DIR` 已设置时，库文件为 `$DATA_DIR/config.db`。
- 未设置时，Python 用 `backend/data/config.db`（相对源码目录）。Rust 版未设置时用 **`<当前工作目录>/data/config.db`**，在 Docker 中就是 `/app/data`，与现状一致。
- 目录不存在时自动创建。

### 6.2 DDL 和迁移

- 直接复用 Python 的 `DDL` 字符串（[sqlite_store.py](../../backend/app/sqlite_store.py)），**逐字**放进 `store/ddl.rs`，用 `execute_batch` 执行。
- 迁移按 Python `init_db` 的**相同顺序**执行，保证新建的库列顺序和老库一致：
  1. 执行 DDL。
  2. `_migrate_legacy_secrets`：处理 `db_connections.password` 和 `llm_configs.api_key`。
  3. `conversation_messages.skill_ids`。
  4. `conversations.connection_schemas`。
  5. `conversations.skill_ids`：**只有本次启动实际加上了这一列**时，才回填每个会话最后一条消息的 skill_ids。
  6. 依次加 5 个隧道列。
  7. 依次加 6 个 GenAI Hub 列（provider、genaihub_env、auth_mode、aad_username、aad_password、aad_totp_secret）。
  8. commit。
- `ALTER TABLE` 报 "duplicate column" 时忽略。要求忽略的范围和 Python `except sqlite3.OperationalError: pass` 一致。

### 6.3 存储格式

- 时间列使用 SQLite 的 `datetime('now')` 文本（`YYYY-MM-DD HH:MM:SS`，UTC），原样作为字符串返回。
- JSON 列写入时都使用 Python `json.dumps` 的默认分隔符 `", "`/`": "`。`ensure_ascii` 因写入点而异，Rust 中用 `json.rs::py_dumps(value, ensure_ascii)` 精确复现：
  - `ensure_ascii=False`：`conversations.connection_schemas`、`conversation_messages.answer_blocks`、`conversation_messages.raw_messages`、`skills.source_questions`。
  - 默认值（`ensure_ascii=True`）：所有 `skill_ids` 列，包括迁移回填和删除技能时的重写。
- `_parse_skill_ids`：解析失败或不是列表时返回 `[]`；只接受 int（排除 bool），并按首次出现顺序去重。

### 6.4 Store 语义（节选，以源码为准）

- 列表接口按 `created_at DESC` 排序；会话按 `updated_at DESC` 排序。
- 设置某个 LLM 配置的 `is_default=1` 时，在同一个事务内把其他配置清零。
- `mask_api_key`：长度小于 8 时返回 `***`，否则返回前 3 位 + `...` + 后 4 位。GenAI Hub 配置返回 `""`。
- `add_message` 会更新会话的 `updated_at`；`update_skill_ids` 不更新。
- 删除技能时，在同一事务中把该 id 从所有 `conversations.skill_ids` 中移除。
- `AadTokenCacheStore`：`INSERT ... ON CONFLICT(cache_key) DO UPDATE`，`refresh_token` 加密存储。

### 6.5 并发

单个后端进程内，SQLite 写操作靠"每次操作一个连接"加 WAL 和 busy_timeout 解决并发，与 Python 一致。

### 6.6 互换性边界

- **支持**：停掉 Python 后端，用同一个 `DATA_DIR`/密钥文件启动 Rust 后端，或者反过来。数据完全可读写，不需要迁移。
- **不支持**：两个后端**同时**指向同一个 `DATA_DIR`。GenAI Hub 内存 token 和连接池状态不共享，虽然不会损坏数据，但行为没有定义。launcher 的切换开关保证同一时间只启动其中一个。

---

## 7. 密钥与加密

- **密钥文件**：
  - `AIDBQUERY_KEY_FILE` 已设置时使用该路径。
  - 否则在 Windows 上用 `%APPDATA%\aidbquery\secret.key`（`APPDATA` 为空时用用户主目录）。
  - 其他平台用 `$XDG_CONFIG_HOME/aidbquery/secret.key`，`XDG_CONFIG_HOME` 默认 `~/.config`。
  - 文件不存在时生成一个 Fernet key（urlsafe base64 编码的 32 字节，以文本形式写入），并设置权限 `0600`（Windows 上忽略失败）。
- **加密字段**：`db_connections.password`、`db_connections.tunnel_auth_password`、`llm_configs.api_key`、`llm_configs.aad_password`、`llm_configs.aad_totp_secret`、`aad_token_cache.refresh_token`。
- **`_decrypt` 回退链**：先用 Fernet 解密；失败则按 legacy base64 解码并当作 UTF-8 文本；再失败就**原样返回**。
- **`_is_legacy_base64`**：Fernet 解密失败，并且 `b64decode(validate=True)` 成功时为真。这意味着一个恰好是合法 base64 的明文也会被当作 legacy 数据"迁移"，这是 bug 兼容，Rust 版保持相同行为。
- **启动迁移**只处理 `password` 和 `api_key` 两列（**不包括** `tunnel_auth_password`），与 Python 一致。
- **测试要求**：Python 加密的值 Rust 能解密，Rust 加密的值 Python 能解密，双向用例都要覆盖（§14）。

---

## 8. PostgreSQL 连接池

- **DSN**：`postgresql://{quote(user)}:{quote(password)}@{host}:{port}/{database}`，URL 编码规则与 Python `urllib.parse.quote(safe="")` 一致。Rust 实现时直接构造 `tokio_postgres::Config`，不拼接字符串，但要用测试证明特殊字符密码的连接行为与 Python 等价。
- **SSL 尝试顺序**：

  | ssl_mode | 尝试顺序 |
  |----------|---------|
  | prefer | SSL，失败再用明文 |
  | allow | 明文，失败再用 SSL |
  | require | 只用 SSL |
  | 其他 | 只用明文 |

  SSL **不校验证书和主机名**。
- **连接池参数映射**：

  | asyncpg | Rust 实现 |
  |---------|-----------|
  | `min_size=pool_min` | 建池时**预热**创建 `pool_min` 个连接；任何一个失败都视为建池失败（与 asyncpg 一致） |
  | `max_size=pool_max` | deadpool `max_size` |
  | `max_inactive_connection_lifetime=pool_idle` | 后台任务每 `min(pool_idle, 30)` 秒执行一次 `pool.retain(|_, m| m.last_used() < idle)`，但不低于 min |
  | `command_timeout=query_timeout` | 每条语句包一层 `tokio::time::timeout`；超时后通过 `cancel_token().cancel_query()` 取消查询，然后返回超时错误，文案和 Python 侧的捕获路径对齐 |

- **超时**：启动时每个连接池的创建超时为 10 秒，各连接池**并发**创建，失败的置为 `None` 并记录日志。测试连接执行 `SELECT 1`，超时 5 秒。
- **隧道连接**：`tunnel_mode=1` 时，host/port 替换为本地桥接地址 `127.0.0.1:<端口>`，并强制使用明文（TLS 由 WSS 承载）。
- **只读执行**：自定义查询在事务内先执行 `SET TRANSACTION READ ONLY`，再执行用户 SQL。
- **参数类型**：asyncpg 会按服务端推断的类型绑定参数（例如 `time_from` 以字符串传给 `$n::timestamptz`）。Rust 版用 `query_typed` 或显式声明参数类型，确保行为一致。

---

## 9. WSS 隧道

逐行移植 [ws_tunnel.py](../../backend/app/ws_tunnel.py)：

- 每个连接名对应一个监听器，监听 `127.0.0.1:0`。`(host, port, path, user, password)` 变化时重建监听器。
- 启动监听器前先做一次**探测握手**。探测失败时抛出错误：`隧道连接失败: 无法在 15 秒内建立 WSS 隧道（请检查企业网络、隧道路径与隧道服务是否可用）`（逐字一致）。
- WebSocket 参数：
  - URL：`wss://{host}:{tunnel_port}{tunnel_path}`
  - 不校验证书
  - `Authorization: Basic base64(user:password)`
  - 子协议 `binary`
  - 不压缩
  - 打开超时 15 秒
  - ping 间隔 30 秒，ping 超时 20 秒
- 每个 TCP 连接对应一个独立的 WebSocket，双向转发字节。任何一侧关闭时，另一侧也关闭。
- `stop(name)`、`stop_all()` 的语义与 Python 一致；临时测试用的 key `temp-test-<uuid>` 在测试结束后拆除。
- 服务端参考 [docs/wss-tunnel-server.md](../wss-tunnel-server.md)。Rust 客户端必须能接入现有的隧道服务，联调时验证。

---

## 10. LLM 客户端与 GenAI Hub

### 10.1 LLM 配置 CRUD 规则（routers/llm.py）

- **创建**：
  - `provider=genaihub` 时：校验模型名（`gaih-claude*` 返回 400，文案为 `本期 GenAI Hub 只支持 OpenAI 兼容模型，Claude（gaih-claude-*）暂不支持`）；`api_base` 设为对应环境的 `base_url`；`api_key=""`；`aad_username` 做 strip。
  - 其他 provider：把 GenAI Hub 的 5 个字段置为 None。
- **Pydantic `model_validator` 规则**：
  - genaihub 缺少 `genaihub_env`、`auth_mode`、`aad_username` 或 `aad_password` 时，返回 422 `GenAI Hub 配置缺少字段: a, b`。
  - openai_compatible 缺少 `api_base` 或 `api_key` 时，返回 422 `OpenAI 兼容配置需要填写 api_base 和 api_key`。
- **更新**：
  - 先去掉值为 None 的字段，`clear_totp_secret=false` 也去掉；之后没有剩余字段时返回 400 `未提供任何更新字段`。
  - 配置不存在时返回 404。
  - 与原记录合并后是 genaihub 时：检查缺失字段，返回 400 `GenAI Hub 配置缺少字段: ...`，其中 `aad_password` 只要原记录或本次请求中有一个即可；校验模型名；重设 `api_base`；从其他 provider 切换过来时把 `api_key` 置为 `""`。
  - 从 genaihub 切换为 openai_compatible 时，必须提供 `api_base` 和 `api_key`，否则返回 400 `切换为 OpenAI 兼容需要填写 api_base 和 api_key`。
  - 原记录是 genaihub，且 provider、env 或用户名（不区分大小写）发生变化时，调用 `_cleanup_token_cache`：没有其他配置再引用同一个 `env|username` 时，执行 logout。
- **删除**：被删的是 genaihub 配置时，同样调用 `_cleanup_token_cache`。

### 10.2 统一请求（llm_client）

- **openai_compatible**：`POST {api_base.rstrip('/')}/chat/completions`，头 `Authorization: Bearer {api_key}`，请求体原样发送，**不校验 TLS**。
- **genaihub**：
  - URL 为 `{env.base_url}` + `/openai/v1/chat/completions`（模型名以 `gaih-` 开头，不区分大小写）或 `/onprem/v1/chat/completions`。
  - token 来自 `token_manager.get_token`。
  - 请求体中 `max_tokens` 改名为 `max_completion_tokens`（使用 `setdefault` 语义）。
  - 模型名匹配 `^gaih-gpt-6`（不区分大小写），或在 `learned_no_temperature` 中时，去掉 `temperature`。
  - 默认**校验 TLS**；`AIDBQUERY_GENAIHUB_INSECURE_TLS` 为 `1`/`true`/`yes` 时关闭校验。
- **`send_chat` 重试**（只用于 genaihub）：
  - 401 时让 access token 失效，然后重试一次。
  - 400 且响应体中包含 `temperature` 加上 `unsupported` 或 `not support` 时，把模型加入 `learned_no_temperature`，然后重试一次。
  - 流式请求时，调用方负责关闭响应。
- **`error_detail`**：
  - 优先取 `json.error.message`，没有 `error` 时取 `json.message`，否则取原始文本。strip 后截取前 500 个码点。
  - genaihub 有 4 种特定改写（模型不在部署中、不支持工具调用、410 已下线、401），文案逐字一致。

### 10.3 环境预设

| key | label | base_url | client_id |
|-----|-------|----------|-----------|
| qa | QA | `https://api-gw.genaihub.qa.volvogroup.net` | `a18b5274-e7df-4ae7-a9af-b5d200dd200f` |
| prd | PROD | `https://api-gw.genaihub.prd.volvogroup.net` | `4fc1162a-2445-40f9-b3fd-0198e3c4f204` |

- tenant 为 `f25493ae-1c98-41d7-8a33-0be75f5fe603`，authority 为 `https://login.microsoftonline.com`。
- scope 为 `api://{client_id}/user.access openid profile offline_access`。
- 可通过 `AIDBQUERY_GENAIHUB_{QA|PRD}_BASE_URL` 覆盖 base_url（覆盖后 rstrip `/`），通过 `AIDBQUERY_GENAIHUB_{QA|PRD}_CLIENT_ID` 覆盖 client_id。

### 10.4 OAuth 与 token 管理

- **`_post_token`**：form POST，超时 30 秒，**默认校验 TLS**（Python 的 httpx 默认行为）。响应体不是 JSON 时，返回 `{"error":"invalid_response","error_description":text[:300]}`。
- **ROPC、refresh、device code 轮询**：参数和 Python 一致。设备码轮询的规则：
  - 收到 `slow_down` 时把间隔加 5 秒。
  - 只有 `authorization_pending` 时继续轮询，其他错误一律调用 `map_aad_error` 并结束。
  - 浏览器侧已经完成后，超过 30 秒仍拿不到 token，返回 `TIMEOUT 浏览器已完成登录，但未能取到 token`。
  - 总截止时间为 `min(timeout, expires_in) + 10` 秒。
- **`map_aad_error`**：使用 AADSTS 映射表（10 项）。`invalid_grant` 映射为 `INVALID_GRANT`，其余映射为 default。message 取描述的第一行，截取前 300 个码点。
- **JWT 账号名**：按 `upn`、`preferred_username`、`unique_name` 的顺序取第一个存在的值；不校验签名。
- **TokenManager**：
  - cache key 为 `"{env}|{username.strip().lower()}"`，每个 key 一把 `tokio::sync::Mutex`。
  - token 剩余有效期超过 300 秒时直接返回。
  - 否则用内存中或库中的 refresh token 刷新。刷新时遇到 `INVALID_GRANT`/`MFA_REQUIRED`，删除缓存并继续往下走；遇到其他错误，记录 `last_error` 后抛出。
  - `auth_mode=ropc` 时用 ROPC 登录。
  - 其他情况返回 `LoginRequired`，文案为 `GenAI Hub 登录已失效，请在「AI 配置」页重新登录`。
  - **查询过程中不会隐式触发浏览器登录。**
- **`status`**：`logged_in` = 未过期 **或** 有 refresh token **或** 库中有缓存记录。`expires_at` 只在未过期时返回。

### 10.5 模型目录

- 请求 `GET {base}/modelcatalog/deployments`，超时 30 秒，缓存 300 秒（login 时跳过缓存）。
- 过滤规则：
  - `type=ai-foundry-anthropic` 或名称以 `gaih-claude` 开头的跳过。
  - `capabilities.chatCompletion` 不为 `"true"` 的跳过。
  - `provisioningState` 存在且不是 `Succeeded` 的跳过。
  - 名称在已弃用集合中，或匹配排除正则的跳过。
- 输出字段：`onprem` = `type=="external"`；`supports_tools` = 名称不匹配 `^gaih-gpt-6`；`max_output_tokens` 只在值为纯数字时输出。
- 排序：`(onprem, !supports_tools, name)`。

### 10.6 浏览器自动登录 sidecar（D3）

**动机**：Python 版用 Playwright（sync API）驱动系统 Edge。Rust 生态里没有和 Playwright 对等的成熟库，因此改为调用 Node 版 Playwright 脚本，**逐步移植** [entra_browser.py](../../backend/app/services/genaihub/entra_browser.py) 的页面状态机。

**组件**：

- `backend-rs/sidecar/aad-browser/login.mjs`：依赖 `playwright-core`，不下载浏览器。channel 规则与 Python 一致：
  - `AIDBQUERY_PLAYWRIGHT_CHANNEL` 为 `chromium` 或 `bundled` 时使用 Playwright 自带的 Chromium（Docker 场景需要另装 `playwright` 并执行 `npx playwright install chromium`）。
  - 设置为其他值时，按该值作为 channel。
  - 未设置时，Windows 用 `msedge`，其他平台用自带 Chromium。
- `services/genaihub/browser_sidecar.rs`：负责启动、通信、取消和错误映射。

**Node 可执行文件查找顺序**：

1. `AIDBQUERY_NODE`（launcher 在切换后注入，可以指向 Electron 并同时设置 `ELECTRON_RUN_AS_NODE=1`）。
2. `PATH` 中的 `node`（`adq` 本身要求 Node ≥ 18）。

都找不到时返回 `GenaihubAuthError("PLAYWRIGHT_MISSING", "<Rust 部署形态下的安装指引>")`，属于 §2.4 第 5 类差异。

**脚本位置**：`AIDBQUERY_AAD_SIDECAR` 已设置时使用该路径，否则用 `<可执行文件所在目录>/sidecar/aad-browser/login.mjs`。

**通信协议**（stdio，UTF-8，NDJSON）：

- **请求**（Rust → stdin，第一行）：`{"verification_uri","user_code","username","password","totp_secret","timeout_s","channel","debug_dir"}`。**密码和 TOTP 只通过 stdin 传递**，不放在命令行参数或环境变量中。
- **事件**（stdout）：
  - `{"event":"step","name":"code-entered","host":"login.microsoftonline.com","note":""}`，Rust 记录到日志。
  - 终态：`{"event":"done","reason":"device-signed-in"|"token-received"}` 或 `{"event":"error","code":"CREDENTIALS","message":"Entra ID 报错：..."}`。
- **取消**：Rust 轮询拿到 token 后，向 stdin 写 `{"cmd":"stop"}`。脚本中的 `is_done()` 就是检查是否收到 stop。15 秒内没有退出就强制终止进程树。
- **stderr**：转发到后端日志。

**移植要求**：

- `login.mjs` 中的选择器、文案匹配、计数上限（邮箱 3 次、密码 2 次、TOTP 3 次、确认页 5 次、Approve 3 次等）、等待时长、错误码和中文 message 都要与 Python **逐条一致**。
- 包括"Approve sign-in on another device"页面绝不能按 Enter 的约束，以及 WebAuthn 屏蔽脚本。
- TOTP 在 Node 中用 `crypto` 实现，与 `totp_now` 一致，支持 `otpauth://` 以及 SHA1/256/512、digits、period。
- 用 RFC 6238 测试向量以及 Python 生成的向量交叉校验。

**`DEVICE_LOGIN_TIMEOUT_S`**：180 秒。`AIDBQUERY_AAD_DEBUG_DIR` 的截图功能保持不变。

---

## 11. AI 查询流（`POST /api/v1/nl-query-stream`）

### 11.1 SSE 帧格式

- 每个事件的格式为 `data: {json}\n\n`，其中 JSON 用 `json.dumps(obj, ensure_ascii=False, default=str)` 生成，即**带空格的分隔符** `", "`/`": "`。键顺序为 `type` 在前，其余按插入顺序。
- 响应头：`content-type: text/event-stream; charset=utf-8`、`Cache-Control: no-cache`、`Connection: keep-alive`、`X-Accel-Buffering: no`。
- `done` 事件由路由层先 `json.loads` 再 `json.dumps(event, ensure_ascii=False)` 重新编码，并补上 `conversation_id`。路由层自己生成的事件（conversation、内部错误、保存失败）不带 `default=str`。
- 事件类型：`conversation`、`think`、`sql`、`result`、`error`、`done`。

  | 事件 | 字段 |
  |------|------|
  | conversation | `{conversation_id}` |
  | think | `{content}` |
  | sql | `{content}` |
  | result | `{columns, rows, total_rows}` |
  | error | `{message}`；路由层产生的错误另带 `correlation_id`（`uuid4().hex[:12]`） |
  | done | `{message, llm_time_ms?, conversation_messages?, conversation_id?}` |

### 11.2 路由层流程（[routers/llm.py](../../backend/app/routers/llm.py)）

1. 生成 correlation id。连接选择用 `_resolve_connections`（新的 `connections` 列表优先，旧的单连接字段兜底）。
2. 计算 `effective_skill_ids`：请求中显式给了就用它（去重并保持顺序），否则用会话绑定的 skill_ids。拼接技能提示词：非空的 `system_prompt` 加上 `user_prompt_template`。
3. 没有 `conversation_id` 时**先创建会话**，标题为问题的前 30 个码点。第一个事件发 `conversation`。
4. 转发 agent 的事件，同时收集 blocks：`think`、`sql`、`result`、`error` 各自成块，**连续的 think 合并**为一块。
5. 收到 agent 的 `done` 后：从最后一个 think 块的末尾剪掉 summary 文本，作为 `summary` 块追加；然后持久化（user 消息 + assistant 消息，`raw_messages` 取 `conversation_messages`）；更新会话的技能绑定；最后发出带 `conversation_id` 的 `done` 事件。
6. **客户端断开**：如果正常的持久化流程还没开始，就启动一个**脱离请求生命周期**的后台任务做部分保存。保存内容附加提示 `⚠️ 连接中断，以上为部分结果；可继续提问接着分析。`，`raw_messages` 为 `"[]"`。正常持久化已经开始的话，跳过这一步。
   - **Rust 实现**：SSE body 用 `Stream`，把请求状态放进 `Arc`；在 Stream 的 `Drop` 中检测"未完成且未开始持久化"，此时 `tokio::spawn` 一个保存任务并登记到 `background_saves`。
7. **内部异常**：先做部分持久化（note 为 `查询过程中发生内部错误，以上为部分结果`），再发 error `查询过程中发生内部错误，请稍后重试`（带 `correlation_id`），然后发 `{"type": "done", "message": ""}`。
8. **持久化失败**：发 error `查询结果保存失败，请检查服务日志`（带 `correlation_id`），然后直接结束流，**不发 done**。
9. agent 流结束但没有发出 done 时，照样执行正常持久化，只是不发 done 事件。

### 11.3 Agent 循环（[llm_agent_service.py](../../backend/app/services/llm_agent_service.py)）

**策略**：**逐函数移植**，不做重新设计。所有常量、提示词、正则和文案集中放在 `agent/prompts.rs` 和 `agent/consts.rs`，每一项都用注释标出对应的 Python 源码行号，方便同步。

要点清单：

- **可用性检查**：所选连接中，连接池不可用的跳过。全部不可用时发出 error `所选数据库均不可用: a, b`，然后发 done。没有找到任何表时发出 `所选数据库中没有找到任何表`。部分不可用时，在 schema 文本后追加 `## Unavailable Databases` 段落。
- **Schema 文本**：最多 5 个 schema，每个 schema 最多 20 张表，每张表最多 50 列；附带注解；语言为 zh 时标签用"业务说明"。
- **提示词**：`AGENT_SYSTEM_PROMPT`、`TOOL_DEFINITION`（`query_database(database?, sql)`）、用户消息前的语言指令前缀、技能段落以及其后的语言 REMINDER。
- **历史**：过滤 system 消息和格式不对的 assistant 消息，然后用 `_trim_history(messages, max_history_messages)` 截取。**每一轮**只把最近的窗口发给 LLM；完整的 `messages` 一直累积，用于持久化。
- **Run memo**：
  - ledger 上限 60 行或 6,000 字符。
  - 每条 SQL 计算指纹。重复的 SQL 不再执行，直接回放缓存的 payload（≤ 20,000 字符）；重复达到 3 次后发出提醒。
- **预算**：`max_tool_calls` 和 `max_query_seconds`。用到 85% 时发收敛提醒。用完时发 error `本次查询已用完{SQL 条数|时间}预算（已执行 x/y 条 SQL，已用时 a/b 秒），正在强制收尾；可在「AI 配置 → 通用设置」调大预算。`，然后以 `tool_choice:"none"` 收尾，允许重试 1 次。
- **每一轮**：流式 chat/completions 请求，带 tools，`tool_choice` 为 `auto`（收尾时为 `none`）。逐块解析 SSE `data:` 行：
  - `delta.content` 累积后以 think 事件推送（推送节奏以源码为准）。
  - `delta.tool_calls` 按 index 拼接 `id`、`name`、`arguments`。
  - 记录 `finish_reason`。
- **退化看门狗**：每 2,000 字符检查一次 `prompt_echo`、`repetition` 和 `markup_prefix`。发现坏轮次（工具标记正则匹配）时重试 1 次，仍失败则发出固定文案的 error 和 done。
- **`finish_reason=length`**：按 `auto_continue_rounds` 自动续写。
- **超时**：读取超时为 `request_timeout_sec`。超时后发 error `LLM 响应超时（{n}s），结论不完整；...`，已生成的内容保留。
- **LLM 非 200**：发 error `LLM API 错误 ({status})`，genaihub 追加 `: {error_detail}`，然后发 done。GenAI Hub 认证失败时发 `GenAI Hub 认证失败 [code]: message`。
- **SQL 执行**：
  - 先用 `validate_readonly_sql` 校验。
  - 执行（超时使用该连接的 `query_timeout`，以及 `max_query_seconds` 的剩余量；以源码为准）。
  - 失败时，在错误后追加增强提示。
  - 成功时，结果截断到 `max_result_rows` 行并附加 note；发出 result 事件，其中 rows 截断、`total_rows` 为全量行数。
  - 工具结果前加语言 REMINDER。
  - 序列化使用 §5.3 的 B 规则。
- **结束**：
  - 正常结束时，done 带 `message=answer_text`、`llm_time_ms` 和 `conversation_messages`（裁剪后的历史）。
  - 达到 `max_rounds` 时发 error 和 done。
  - 预算用完但模型没有给出结论时，发固定文案的 error 和 done。
- **LLM 请求体的字节等价**：Python 通过 `httpx` 的 `json=` 生成请求体。httpx 0.28 使用 `json.dumps(ensure_ascii=False, separators=(",", ":"), allow_nan=False)`，即中文不转义、紧凑分隔符，遇到 NaN 报错。Rust 版必须构造同样的字节流。对拍测试中由 mock LLM 服务器记录请求体，逐字节比较（§14.2）。工具结果的 `content` 本身是用 `json.dumps(payload, ensure_ascii=False, default=str)` 生成的字符串，使用默认的带空格分隔符。

### 11.4 单轮 `POST /nl-query`

[llm_service.py](../../backend/app/services/llm_service.py)：生成 schema 文本，套用 `SYSTEM_PROMPT_TEMPLATE`，调用 LLM（90 秒超时，使用配置中的 temperature 和 max_tokens）；用 `_extract_sql` 提取 SQL，校验后执行，返回 `NLQueryResponse`。错误文案 `LLM API 调用失败 ({status}): {detail}` 和 `GenAI Hub 认证失败 [..]: ..` 都要逐字一致。

---

## 12. 其他服务

### 12.1 SQL 校验

[sql_validator.py](../../backend/app/services/sql_validator.py)：

1. 去掉 `--` 和 `/* */` 注释。
2. 用正则匹配禁止的关键字（单词边界，不区分大小写）：INSERT、UPDATE、DELETE、DROP、ALTER、TRUNCATE、CREATE、REPLACE、GRANT、REVOKE、COPY、VACUUM、EXECUTE、CALL、DO。
3. 拒绝多条语句。
4. 必须以 SELECT 或 WITH 开头。

各条中文错误文案逐字一致。用 Python 生成的 200 条以上的 SQL 语料做对拍。

### 12.2 数据浏览

[db_explorer_service.py](../../backend/app/services/db_explorer_service.py)：SQL 文本逐字移植。order_by 和 time_column 的列名用 `information_schema` 白名单校验，不合法时抛出 `ValueError`，对应 404。计数查询和分页逻辑保持一致。

### 12.3 图表

[chart_service.py](../../backend/app/services/chart_service.py)：SQL 拼接、聚合方式和时间截断的组合，以及 labels 和 data 的转换。

### 12.4 自动补全

[custom_query.py](../../backend/app/routers/custom_query.py)：关键字表顺序、别名正则、1/2/3 段前缀逻辑和返回顺序都要一致。

### 12.5 AI 查询设置

[ai_query_settings.py](../../backend/app/services/ai_query_settings.py)：

- 默认值：`max_rounds` 500、`max_tokens` None、`request_timeout_sec` 120、`max_result_rows` 100、`auto_continue_rounds` 1、`max_history_messages` 20、`max_tool_calls` 150、`max_query_seconds` 900。
- 上下界以源码为准。
- 只把被覆盖的值存入 `app_settings`，键加 `ai_query.` 前缀。
- PUT 区分字段**是否出现**：`max_tokens: null` 表示删除覆盖值。Rust 用 `Option<Option<T>>` 配合 `serde_with::double_option` 实现。

### 12.6 技能增强

[skills.py](../../backend/app/routers/skills.py)：`ENHANCE_SYSTEM_PROMPT` 逐字移植。用户消息为 `"Enhance the following prompt:\n\n" + raw_prompt`。

---

## 13. 运行与配置

| 变量 | 默认值 | 说明 |
|------|--------|------|
| `DATA_DIR` | `./data` | 配置库所在目录（§6.1） |
| `CORS_ORIGINS` | `http://localhost:5173,http://127.0.0.1:5173` | |
| `AIDBQUERY_KEY_FILE` | 按平台确定（§7） | |
| `AIDBQUERY_GENAIHUB_{QA,PRD}_BASE_URL` / `_CLIENT_ID` | 预设值 | §10.3 |
| `AIDBQUERY_GENAIHUB_INSECURE_TLS` | 空 | `1`/`true`/`yes` 表示关闭 TLS 校验 |
| `AIDBQUERY_PLAYWRIGHT_CHANNEL` | 空 | §10.6 |
| `AIDBQUERY_AAD_DEBUG_DIR` | 空 | 浏览器登录截图目录 |
| `AIDBQUERY_NODE` | 空 | **新增**，Node 可执行文件路径（§10.6） |
| `AIDBQUERY_AAD_SIDECAR` | 空 | **新增**，sidecar 脚本路径 |
| `RUST_LOG` | `info` | **新增**，日志级别 |

- CLI：`aidbquery-backend [--host 0.0.0.0] [--port 8000]`。
- 可执行文件名：开发阶段为 `aidbquery-backend`。切换时可以按需复制为 `aiquery-backend.exe`，以兼容 [electron/main.js](../../electron/main.js)。

---

## 14. 测试与验收

### 14.1 Rust 自测（`cargo test`）

- 单元测试：
  - `pystr`、`py_float_repr`、`py_dumps`
  - SQL 校验
  - 自动补全
  - `map_aad_error`
  - 目录过滤
  - `_rewrite_genaihub_body`
  - `error_detail`
  - JWT 账号名解析
  - 历史裁剪
  - memo 和指纹
  - 退化检测
  - 设置的上下界
- 加密互通：仓库中附带由 Python 生成的 key 和密文夹具，Rust 必须能解密；Rust 生成的密文由一个 Python 脚本在 CI 中解密验证。
- SQLite：从空库初始化后，`sqlite_master` 的 DDL 和 `PRAGMA table_info` 与 Python 的结果完全一致。用老库夹具（缺少各迁移列）验证迁移顺序和 skill_ids 回填。
- `respx` 用例的等价移植：把 [backend/tests/test_genaihub.py](../../backend/tests/test_genaihub.py) 中的用例迁到 `wiremock`。

### 14.2 对拍测试（Python ⇄ Rust）

`backend-rs/parity/` 下的工具，用 Python 编写，以便复用 httpx：

1. 准备环境：
   - PostgreSQL 16（Docker），灌入固定数据集，覆盖 §5.3 中的所有类型。
   - **mock LLM 服务器**：脚本化的流式回复，并记录收到的请求。
   - **mock Entra ID 和 GenAI Hub**。
   - 一个 WSS 隧道服务实例。
2. 用**相同的** `DATA_DIR` 副本和密钥文件，分别启动 Python 后端和 Rust 后端。
3. 按用例重放 HTTP 请求序列，覆盖 46 个端点和各类错误分支。比较的内容：
   - 状态码
   - 关键响应头
   - 响应体：先做归一化（`created_at`/`updated_at`/`id`/耗时字段换成占位符），再逐字节比较
   - SSE 事件序列：归一化后逐事件比较
   - mock LLM 收到的请求体：逐字节比较
   - 结束后的 SQLite 内容：密文字段先解密再比较
4. 互换性：先用 Python 运行一组用例，再用 Rust 在同一个 `DATA_DIR` 上继续运行，反过来也做一遍。

### 14.3 验收标准

- [ ] 对拍用例 100% 通过。差异只能出现在 COMPAT.md 登记过的白名单中。
- [ ] 前端（未修改）指向 Rust 后端，手工走查所有页面：连接管理（直连和隧道）、数据浏览、图表、自定义查询、AI 配置（OpenAI 兼容、GenAI Hub ROPC、浏览器登录）、AI 查询（多轮、技能、断线续问）、技能管理。
- [ ] 同一个 `DATA_DIR` 在两个后端之间来回切换 3 次，数据和登录状态（refresh token）不丢失。
- [ ] Windows x64 和 Linux x64 构建通过。冷启动到 `/health` 返回 200 的时间小于 1 秒（不含连接池建立）。
- [ ] 没有修改任何现有文件（M0–M6），由 CI 检查 diff 范围。

---

## 15. 打包、CI 与切换路线（D1、D5）

### 15.1 实施阶段：只新增文件

| 新增文件 | 内容 |
|----------|------|
| `backend-rs/Dockerfile` | 多阶段构建：`rust:1-bookworm` 构建，`debian:bookworm-slim` 运行。`ARG WITH_AAD_BROWSER=1` 时安装 Node 和 `playwright` 的 Chromium（含系统依赖），把 sidecar 复制到 `/app/sidecar`。`WORKDIR /app`，`EXPOSE 8000` |
| `docker-compose.rust.yml` | 覆盖文件：`docker compose -f docker-compose.yml -f docker-compose.rust.yml up`，backend 服务改用 `backend-rs/Dockerfile`，数据卷不变 |
| `.github/workflows/rust-backend.yml` | `paths: backend-rs/**`。依次执行 fmt、clippy（`-D warnings`）、test（ubuntu + windows）；用 PostgreSQL service 跑对拍；构建 `x86_64-pc-windows-msvc` 和 `x86_64-unknown-linux-gnu` release 产物，与 sidecar 一起上传为 artifact；附加"仅新增文件"的 diff 检查 |
| `backend-rs/scripts/build-sidecar.ps1` | 用 `npm ci --omit=dev` 安装 sidecar 的依赖（`playwright-core`），输出到 `dist/sidecar` |

### 15.2 切换阶段 M7（修改现有文件，需另行批准）

1. **launcher 开关**：[desktop/launcher/backend.js](../../desktop/launcher/backend.js) 新增环境变量 `AIDBQUERY_BACKEND=rust|python`。默认值第一个版本仍为 python，验证完成后改为 rust。
   - rust 模式下直接执行 `<runtime>/backend/aidbquery-backend.exe --host 127.0.0.1 --port <port>`，并注入 `DATA_DIR`、`CORS_ORIGINS` 和 `AIDBQUERY_NODE`（指向当前 Node：`process.execPath`）。
   - `waitForBackend` 和 `stopBackend` 不需要改。
   - `adq doctor` 增加检查项：Rust 二进制、sidecar 和 `playwright-core`。
2. **运行时包**：[scripts/build-runtime.ps1](../../scripts/build-runtime.ps1) 打入 Rust 二进制和 sidecar。保留 CPython 一个版本作为回退，之后移除，包体积预计显著减小。
3. **Electron 安装包**：[build.yml](../../.github/workflows/build.yml) 和 [release.yml](../../.github/workflows/release.yml) 中的 PyInstaller 步骤改为 cargo 构建，产物名保持 `aiquery-backend.exe`，`electron/main.js` 不需要改。
4. **Docker**：[docker-compose.yml](../../docker-compose.yml) 的 backend 服务切换为 `backend-rs/Dockerfile`。
5. **下线 Python 后端**：Rust 稳定运行一个发布周期之后进行，单独提 PR。

---

## 16. 里程碑

| 里程碑 | 内容 | 退出条件 |
|--------|------|----------|
| M0 | 脚手架；`json.rs`/`pystr`；**金样采集**（§5.3 值序列化、422、SSE 帧、LLM 请求体）；对拍工具骨架；CI | 金样入库，CI 通过 |
| M1 | SQLite store、迁移、Fernet；`/health`、`/setup/status`；技能、会话、注解、保存查询的 CRUD | 对应端点对拍通过，加密互通 |
| M2 | PG 连接池、SSL、值解码；连接 CRUD 和测试；数据浏览；图表；自定义查询；自动补全；SQL 校验 | 对应端点对拍通过 |
| M3 | WSS 隧道 | 与真实隧道服务联调通过 |
| M4 | LLM 配置、测试、设置；llm_client；单轮 nl-query；技能增强；GenAI Hub ROPC、refresh、目录、status、logout | mock 对拍通过，QA 环境 ROPC 实测通过 |
| M5 | nl-query-stream 和 Agent 循环（逐函数移植）、持久化、断线保存 | SSE 对拍与 LLM 请求体逐字节一致 |
| M6 | 浏览器登录 sidecar；Dockerfile；CI release 产物；COMPAT.md；手工验收 | §14.3 全部勾选 |
| M7 | 切换（§15.2，需另行批准） | 发布 |

---

## 17. 风险与应对

| 风险 | 影响 | 应对 |
|------|------|------|
| PG 值序列化细节（Decimal、NaN、时间、扩展类型）与 asyncpg/Pydantic 不一致 | 前端展示、LLM 输入出现偏差 | M0 先采集金样；按类型写快照测试；扩展类型的回退策略登记到 COMPAT |
| asyncpg 与 tokio-postgres 的行为差异（prepared statement、参数类型推断、`command_timeout` 取消） | 查询出错或超时语义不同 | 显式声明参数类型；超时后取消查询；对拍覆盖超时用例 |
| Python 浮点数 repr 和 JSON 分隔符 | 不满足字节级等价 | 自研 `py_float_repr`/`py_dumps`，加属性测试（与 Python 输出比较随机值） |
| Agent 循环逻辑复杂（约 1,300 行） | 移植时遗漏分支 | 逐函数移植并标注行号；mock LLM 脚本覆盖每一个分支（退化、续写、预算、重复 SQL、超时） |
| Python 后端在此期间继续演进 | 两边产生分歧 | 每个里程碑开始时 diff `backend/`；PR 模板中加"是否影响 Rust 版"勾选项（M7 时加入） |
| Node sidecar 依赖目标机上的 Node 和 Edge | 浏览器登录不可用 | 桌面版的 Node 由 `adq` 保证；Docker 中安装；缺失时返回 `PLAYWRIGHT_MISSING`，ROPC 仍可用 |
| rustls 关闭证书校验的实现 | 安全审计 | 与现状一致（Python 同样不校验）；只用在 PG SSL、OpenAI 兼容 LLM 和 WSS 隧道上；GenAI Hub 和 Entra ID 保持校验 |

---

## 18. 待定问题

1. M0 采集金样需要真实的 Pydantic 和 FastAPI 版本：以 `requirements.txt` 锁定的版本（`fastapi==0.115.*`、`pydantic>=2.11,<3`、`httpx>=0.28.0`）在 CI 中实际安装的版本为准，并把版本号记录到金样目录。
2. 切换（M7）后，Python 后端保留多久，是否保留 `AIDBQUERY_BACKEND=python` 作为回退：建议保留一个发布周期，到时再确认。
3. 是否需要 macOS 和 Linux 的桌面构建：目前桌面版只有 win32-x64，本 spec 只覆盖 Windows 桌面加 Linux Docker。

---

## 19. 决策记录

| 日期 | 决策 | 原因 |
|------|------|------|
| 2026-12 | D1–D7（§1.4） | 与需求方澄清 |
| 2026-12 | Rust 版 `DATA_DIR` 默认值为 `./data` | Python 的默认值依赖源码目录，Rust 二进制没有对应概念；Docker 中两者结果相同 |
| 2026-12 | SQLite 每次操作新开连接，在 `spawn_blocking` 中执行 | 与 Python 的并发语义一致，避免引入连接池带来的锁行为差异 |
| 2026-12 | PG TLS 使用 rustls 并关闭证书校验 | 与现状一致，并且不依赖 OpenSSL |

## 20. 实施记录

（实施阶段按里程碑追加。）

### 20.1 M1–M7：完整移植与切换（版本 0.2.0-rust.1）

- `backend-rs/` 完成全部路由、SQLite 存储、PostgreSQL 连接池、WSS 隧道、LLM/GenAI Hub 客户端和 Agent 流的移植。浏览器自动登录改由 Node sidecar（`backend-rs/sidecar/aad-browser/`）实现。
- 运行时包（M7）只包含 Rust 可执行文件和 sidecar，不再捆绑 CPython；npm 以 `next` 标签发布预览版 `0.2.0-rust.1`。
- 已知差异见 [backend-rs/COMPAT.md](../../backend-rs/COMPAT.md)。
- 验证：
  - `cargo test` 共 60 个单元/集成测试通过（包含 `test_genaihub.py` 中除 TOTP 外的全部用例）。
  - 用同一份 `DATA_DIR` 副本并排运行 Python 与 Rust 后端，逐字节比对 SQLite 相关接口、真实 PostgreSQL 上的元数据/表数据/查询/自动补全/连接测试接口，以及 404/405/307/422 响应；差异仅限 COMPAT 中列出的项。
  - 在 Rust 后端上用真实 LLM 跑通 `/nl-query-stream`（Agent 循环、SQL 执行、会话持久化），并验证 GenAI Hub 的状态、模型列表与连接测试。
- 未验证：浏览器自动登录 sidecar 的真实 Entra 登录流程。
