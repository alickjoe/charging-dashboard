# Backend Rust Rewrite Spec

> English · [中文版](./rust-backend-rewrite.zh.md)
>
> Status: **Draft (pending review)** · Branch: `feat/rust-backend` · Baseline: `origin/main` @ `2bd62e0` (includes GenAI Hub #7)
>
> The Chinese and English versions are equivalent. If they diverge, the version approved in review wins, and both versions must be revised together.

---

## 1. Background and Goals

### 1.1 Current State

The AI DB Query backend is Python 3.12 + FastAPI ([backend/app](../../backend/app)), about 5,000 lines. Main components:

| Module | Role |
|--------|------|
| [main.py](../../backend/app/main.py) | App entry, lifespan (init SQLite and create pools on startup; release pools and stop tunnels on shutdown), CORS, `/health`, `/api/v1/setup/status` |
| [sqlite_store.py](../../backend/app/sqlite_store.py) | Config DB `config.db`: DDL, migrations, Fernet encryption, stores |
| [database.py](../../backend/app/database.py) | asyncpg pools, SSL attempt order, tunnel bridging |
| [ws_tunnel.py](../../backend/app/ws_tunnel.py) | Local TCP ⇄ WSS tunnel (corporate network mode) |
| [routers/](../../backend/app/routers) | 8 router modules, 46 endpoints in total |
| [services/](../../backend/app/services) | Data browsing, charts, SQL validation, single-turn NL→SQL, streaming agent query, AI query settings, LLM client, GenAI Hub (Entra ID) |
| [schemas/](../../backend/app/schemas) | Pydantic request/response models |

There are four deployment modes, all of which start the same Python backend:

1. **Docker**: [backend/Dockerfile](../../backend/Dockerfile) and [docker-compose.yml](../../docker-compose.yml) run `uvicorn app.main:app --host 0.0.0.0 --port 8000`.
2. **npm desktop (`adq`)**: [desktop/launcher/backend.js](../../desktop/launcher/backend.js) runs `python -m uvicorn` with the bundled portable CPython, listening on `127.0.0.1:<8000 or 8001..8099>`. The runtime bundle is built by [scripts/build-runtime.ps1](../../scripts/build-runtime.ps1); it includes playwright and drives the system Edge.
3. **Electron installer**: [electron/main.js](../../electron/main.js) starts the PyInstaller-built `aiquery-backend.exe` ([scripts/backend.spec](../../scripts/backend.spec) + [backend/run.py](../../backend/run.py), listening on `0.0.0.0:8000`).
4. **Local development**: `uvicorn app.main:app --reload`.

### 1.2 Goals

- Implement a Rust backend service `backend-rs` whose **features and external behavior strictly match** the current Python backend, and **eventually replace** the Python backend.
- **Strict compatibility** (D2): URLs, HTTP methods, status codes, JSON fields and their order, Chinese error messages, SSE event sequences, the SQLite database file and the Fernet key file all match the Python version. Given the same `DATA_DIR` and key file, the two backends are **interchangeable** (not concurrently, see §6.6).
- The frontend, Electron and the npm launcher need **no changes** when switching backends.
- Reduce desktop bundle size and cold-start time: no portable CPython or site-packages needed.

### 1.3 Non-goals

- **No changes to any existing feature or implementation**: neither this branch nor the implementation phase (M0–M6) touches `backend/`, `frontend/`, `desktop/`, `electron/`, `scripts/`, existing workflows or Dockerfiles. All work **only adds** files (D1, D5).
- No new business features, and no fixes for existing quirks of the Python version ("bug compatibility", see §2.4).
- No API contract changes and no new authentication.
- Frontend changes are out of scope for this spec.

### 1.4 Confirmed Decisions (2026-12, clarified with the requester)

| # | Decision |
|---|----------|
| D1 | **Eventual replacement**. The spec plans the cutover (packaging, CI, launcher starting the Rust binary); this branch delivers the spec only. |
| D2 | **Strict compatibility**: the same `DATA_DIR` is interchangeable between both backends. |
| D3 | GenAI Hub "browser auto-login" **reuses Node**: Rust invokes a small Node + Playwright script as a sidecar. |
| D4 | Stack: **axum + tokio + tokio-postgres/deadpool-postgres + rusqlite + reqwest + tokio-tungstenite + fernet**. |
| D5 | The spec designs packaging, CI and launcher integration (Rust Dockerfile, CI build job, launcher switch to select the backend). The implementation phase only adds files and never modifies existing ones. The cutover that modifies existing files is a separate M7 and needs separate approval. |
| D6 | Bilingual docs: `docs/specs/rust-backend-rewrite.zh.md` and `rust-backend-rewrite.en.md`. All future docs also need both Chinese and English versions. |
| D7 | Branch `feat/rust-backend`; after committing, open a Draft PR via gh (alickjoe). |

---

## 2. Compatibility Contract (General Rules)

### 2.1 Source of Truth

**The Python source code is the only source of truth** (baseline `2bd62e0`, plus later changes merged into main). This spec is a structured description of the source; on conflict, the source wins and this spec is revised. One known conflict: [conversation-skill-binding.md](./conversation-skill-binding.md) says `ConversationSkillsResponse` returns `skill_ids`, but the code actually returns `{id, bound_skill_ids}`. The code wins.

The Python backend may keep evolving until the Rust version is cut over. At the start of each milestone, diff the increments in `backend/` and sync them into the Rust version and this spec (§15 sync mechanism).

### 2.2 Compatibility Surface (Must Match)

| Surface | Requirement |
|---------|-------------|
| Routes | Paths, methods, path parameter types, query parameter names and defaults of all 46 endpoints (§5.2) |
| Status codes | Success codes (200/201/204), business errors (400/404/409/502/504), validation error 422, unknown route 404, method not allowed 405 |
| Response bodies | Field names, **field order**, `null` vs. absent, `response_model` filtering (e.g. `password` must never leak) |
| Error bodies | `{"detail": "<Chinese message>"}`; GenAI Hub login errors are `{"detail": {"code", "message"}}`; 422 uses the FastAPI/Pydantic v2 structure (§5.4) |
| Chinese messages | Every user-facing string matches **character for character**, including full-width punctuation, emoji and spaces |
| SSE | Event types, fields, order, the `data: <json>\n\n` frame format, and the JSON separators and escaping (§11.1) |
| LLM requests | URL, headers and JSON body sent to the LLM (system prompt, tool definitions, trimmed history, reminder texts) must be byte-equivalent |
| SQLite | DB path, DDL, column order, defaults, migration order, storage formats (JSON columns, time text, encrypted fields) |
| Encryption | Fernet key file location, format and permissions; the set of encrypted fields; legacy base64 fallback and migration |
| Environment variables | Names, defaults, semantics (§13) |
| Process | Listens on `0.0.0.0:8000` by default, supports `--host`/`--port`; `/health` returns 200 `{"status":"ok"}` |

### 2.3 String Semantics

Python `str` works in **Unicode code points**; Rust `String` works in bytes. All length and truncation logic must be implemented in code points, for example:

- `question[:30]` (conversation title)
- `str(exc)[:300]`
- `detail[:500]`
- The ledger limit of 60 lines / 6,000 characters
- The cached payload limit of 20,000 characters
- The 2,000-character window of degeneration detection

Always use `py_slice`, `py_len`, `py_strip` and `py_splitlines` from `util::pystr`. The whitespace set of `py_strip` matches Python's `str.strip()`, including `\x1c`–`\x1f`.

### 2.4 Allowed Deviations (Whitelist)

Only the following kinds of deviation are allowed, and each one must be registered in `backend-rs/COMPAT.md` (bilingual):

1. **Underlying library exception text**: underlying exceptions concatenated into messages with `str(e)` in Python, such as those raised by OSError, httpx or websockets. The message prefix must match; the exception description after the colon may differ. **Exception**: errors returned by the PostgreSQL server must match (use `DbError::message()`, aligned with asyncpg's `str(PostgresError)`).
2. **Logs**: log format and content are not part of the contract, but key log points (stage logs with `cid=`) are kept for troubleshooting.
3. **`/docs`, `/redoc`, `/openapi.json`**: the frontend does not use these FastAPI-generated docs. The Rust version serves `/openapi.json` via `utoipa` (content need not match FastAPI exactly); `/docs` is optional.
4. **HTTP headers**: e.g. `server` and `date`, and chunked vs. content-length. `content-type`, CORS headers and the SSE `Cache-Control`/`X-Accel-Buffering` must match.
5. **Install-hint messages**: messages telling the user to install dependencies (e.g. the message of `PLAYWRIGHT_MISSING`). The `code` must match; the message is changed to correct guidance for the Rust deployment form.
6. **Performance and timing**: duration values such as `execution_time_ms`, `latency_ms` and `llm_time_ms`.

---

## 3. Architecture

### 3.1 Directory Layout (New)

```text
backend-rs/
├── Cargo.toml                # workspace, single crate to start
├── rust-toolchain.toml       # pinned stable (MSRV 1.85, edition 2024)
├── COMPAT.md / COMPAT.en.md  # §2.4 deviation register
├── src/
│   ├── main.rs               # CLI args, tracing, startup and shutdown
│   ├── app.rs                # Router assembly, CORS, fallback, AppState
│   ├── config.rs             # Environment variables (§13)
│   ├── error.rs              # ApiError → {"detail": ...}; 422 construction
│   ├── json.rs               # Python-compatible JSON encoding (§5.3, §11.1)
│   ├── util/pystr.rs         # Code-point string utilities
│   ├── store/                # rusqlite: ddl.rs, migrate.rs, crypto.rs, *_store.rs
│   ├── pg/                   # pool.rs, ssl.rs, value.rs (PG → JSON), timeout.rs
│   ├── tunnel.rs             # WSS tunnel manager
│   ├── routes/               # One-to-one with the Python routers
│   ├── schemas/              # serde request/response structs, with validation
│   └── services/
│       ├── sql_validator.rs
│       ├── db_explorer.rs
│       ├── chart.rs
│       ├── autocomplete.rs
│       ├── ai_query_settings.rs
│       ├── llm_client.rs
│       ├── llm_service.rs        # single-turn nl-query
│       ├── agent/                # mod.rs (main loop), prompts.rs, memo.rs, budget.rs, degeneration.rs, history.rs
│       └── genaihub/             # environments.rs, errors.rs, oauth.rs, token_manager.rs, catalog.rs, browser_sidecar.rs
├── sidecar/aad-browser/      # Node + Playwright browser login script (§10.6)
│   ├── package.json          # depends on playwright-core
│   └── login.mjs
├── tests/                    # Rust unit/integration tests
└── parity/                   # Python ⇄ Rust parity harness (§14.2)
```

### 3.2 Module Mapping

| Python | Rust |
|--------|------|
| `main.py` | `main.rs` + `app.rs` |
| `sqlite_store.py` | `store/*` |
| `database.py` | `pg/pool.rs`, `pg/ssl.rs` |
| `ws_tunnel.py` | `tunnel.rs` |
| `routers/connections.py` + `connection_admin.py` | `routes/connections.rs` |
| `routers/databases.py` | `routes/databases.rs` |
| `routers/charts.py` | `routes/charts.rs` |
| `routers/custom_query.py` | `routes/custom_query.rs` + `services/autocomplete.rs` |
| `routers/llm.py` | `routes/llm.rs` (configs, settings, GenAI Hub), `routes/nl_query.rs` (nl-query, nl-query-stream) |
| `routers/conversations.py` | `routes/conversations.rs` |
| `routers/skills.py` | `routes/skills.rs` |
| `services/*.py` | `services/*` (same names) |
| `services/genaihub/entra_browser.py` | `sidecar/aad-browser/login.mjs` + `services/genaihub/browser_sidecar.rs` |
| `schemas/*.py` | `schemas/*` |

### 3.3 Runtime Model

- tokio multi-threaded runtime. `AppState` (`Arc`) holds:
  - `pools: RwLock<HashMap<String, Option<Pool>>>`
  - `tunnels: TunnelManager`
  - `genaihub: TokenManager` (in-memory access tokens, one lock per key, last error)
  - `catalog_cache`
  - `learned_no_temperature: Mutex<HashSet<String>>`
  - `background_saves: JoinSet`
- As in Python, SQLite **opens a new connection per operation**, run inside `spawn_blocking`. After opening, run `PRAGMA journal_mode=WAL` and `PRAGMA foreign_keys=ON`, and set `busy_timeout=5000`, matching Python `sqlite3`'s default 5-second timeout.
- Shutdown: on SIGINT, SIGTERM or Windows Ctrl-C/Ctrl-Break, axum shuts down gracefully, then closes all pools, then stops all tunnels. Wait at most 5 seconds for `background_saves`, comparable to uvicorn's behavior for unfinished tasks at shutdown.

---

## 4. Technology Choices

| Area | Crate | Notes |
|------|-------|-------|
| HTTP | `axum 0.8`, `tower-http` (cors, trace) | Routing, extractors, SSE (`axum::response::sse` or a custom body stream; the frame format must match exactly, §11.1) |
| Async | `tokio` | `spawn_blocking` for SQLite; `time::timeout` for all timeouts |
| PostgreSQL | `tokio-postgres`, `deadpool-postgres`, `tokio-postgres-rustls`, `rustls` | Custom `ServerCertVerifier` that **does not verify certificates**, as today; no OpenSSL dependency, which eases Windows builds |
| SQLite | `rusqlite` (`bundled`) | Shares the same DB file format with Python |
| Encryption | `fernet` | Interoperable with `cryptography.fernet` (same key file; tokens decrypt both ways) |
| HTTP client | `reqwest` (rustls, stream, json) | OpenAI-compatible configs use `danger_accept_invalid_certs(true)` (matches `verify=False`); GenAI Hub verifies certificates by default, controlled by `AIDBQUERY_GENAIHUB_INSECURE_TLS` |
| WebSocket | `tokio-tungstenite` (rustls) | WSS tunnel; `permessage-deflate` off; subprotocol `binary` |
| JSON | `serde`, `serde_json` (`preserve_order`, `arbitrary_precision`) + custom `json.rs` | Field order; Python-style floats and separators (§5.3) |
| Regex | `regex`; `fancy-regex` where lookaround is needed | Check each Python `re` flag (`I`/`S`/`M`) and Unicode semantics |
| Logging | `tracing`, `tracing-subscriber` | Output to stdout/stderr; the launcher collects it as before |
| CLI | `clap` | `--host` (default `0.0.0.0`), `--port` (default `8000`) |
| OpenAPI | `utoipa` (optional) | `/openapi.json` |
| Testing | `tokio::test`, `wiremock`, `testcontainers` (optional), `insta` | Unit tests, HTTP mocks, snapshots |

---

## 5. HTTP Layer Contract

### 5.1 General Behavior

- **CORS**: `CORS_ORIGINS` is split on commas, each item trimmed, empty items dropped; credentials allowed; all methods and request headers allowed (matching Starlette `CORSMiddleware`, including preflight response headers and `vary: Origin`).
- **Success responses**: `application/json`. 204 has no body.
- **JSON encoding**: matches Starlette `JSONResponse`: `ensure_ascii=False` (Chinese not escaped), compact separators `,`/`:`. Floats follow Python `repr` rules (§5.3).
- **Errors**: `HTTPException(status, detail)` maps to `{"detail": <detail>}`, where `detail` may be a string or an object. Unmatched routes return 404 `{"detail":"Not Found"}`; method mismatches return 405 `{"detail":"Method Not Allowed"}` with an `allow` header.
- **Trailing slash**: FastAPI's default `redirect_slashes`. If a path has an extra `/` and matches a route once it is removed, return 307 redirecting to the path without the slash. The Rust version must behave the same.
- **Path parameters**: `{config_id}`, `{conversation_id}`, `{skill_id}` and `{query_id}` are ints; a parse failure returns 422 (not 404). Route order follows the FastAPI declaration order, e.g. `/conversations/user-questions` must match before `/{conversation_id}`.
- **`response_model` filtering**: responses contain only fields declared in the model, output in declaration order; unset fields output their defaults.

### 5.2 Endpoints

All paths are prefixed with `/api/v1` (except `/health`). The "errors" column lists only the main business errors; the source has the full messages, and the parity tests cover them.

**System**

| Method | Path | Success | Notes |
|--------|------|---------|-------|
| GET | `/health` | 200 | `{"status":"ok"}` |
| GET | `/setup/status` | 200 | `{"needs_setup": no connections && no LLM configs}` |

**Connections (connections + connection_admin)**

| Method | Path | Success | Key points and errors |
|--------|------|---------|-----------------------|
| GET | `/connections` | 200 | `{"connections":[...]}`; each item has `status:"unknown"`, no password |
| POST | `/connections/{name}/test` | 200 | `TestConnectionResponse` |
| POST | `/connections/test` | 200 | Tests with ad-hoc parameters, pool size 1–2; the tunnel uses a temporary key `temp-test-<uuid>` and is torn down after the test |
| POST | `/connections` | 201 | Duplicate name returns 409; if creating the pool fails, **delete the row just written** and return 400 `无法建立连接: ...` |
| PUT | `/connections/{name}` | 200 | No fields at all returns 400 `未提供任何更新字段`; empty-string or None fields keep the original value (including both passwords); rebuild the pool after update; stop the tunnel when `tunnel_mode` is turned off |
| DELETE | `/connections/{name}` | 204 | Returns 404 if not found |

**Data browsing and annotations (databases)**

| Method | Path | Key points |
|--------|------|------------|
| GET | `/connections/{name}/schemas` | Excludes `pg_catalog` and `information_schema` |
| GET | `/connections/{name}/tables?schema=public` | Each item `{table_name, schema, row_count_estimate, table_type}` |
| GET | `/connections/{name}/tables/{t}/columns` | Each item `{column_name, data_type, is_nullable, is_primary_key}` |
| GET | `/connections/{name}/tables/{t}/data` | `page>=1`, `page_size` 1–200, `order_by`/`order_dir`, `time_column`/`time_from`/`time_to` (parameters cast to `::timestamptz`); columns sorted alphabetically; returns `{page, page_size, total_rows, total_pages, columns, rows}`; `ValueError` maps to 404 |
| GET/PUT/DELETE | `/connections/{name}/annotations` | PUT is an upsert and returns 201; DELETE uses `?table_name=&column_name=` and returns 404 `注解不存在` if not found |

**Charts**

| POST | `/connections/{name}/tables/{t}/chart-data` | `aggregation` ∈ sum/avg/count/none; `group_by` ∈ date_trunc_day/hour/month/none; `limit` 1–500; labels converted to strings, data to float (null→0); series name is `"{y} (AGG)"`; errors return 400 |
|---|---|---|

**Custom queries**

| Method | Path | Key points |
|--------|------|------------|
| POST | `/connections/{name}/query` | Validate first, then run after `SET TRANSACTION READ ONLY`; returns `{columns, rows, execution_time_ms}`; failure returns 400 `SQL 执行失败: ...` |
| GET/POST | `/connections/{name}/queries` | POST returns 201; conflict returns 409 `创建失败: ...` |
| PUT/DELETE | `/connections/{name}/queries/{query_id}` | Returns 404 `查询不存在` if not found |
| GET | `/connections/{name}/autocomplete?prefix=&sql=` | Built-in SQL keyword list, alias-resolution regex, 1/2/3-part prefix logic, **ported item by item** |

**LLM configs, settings and GenAI Hub (llm)**

| Method | Path | Key points |
|--------|------|------------|
| GET/POST | `/llm-configs` | POST returns 201; duplicate name returns 409; `provider` validation in §10.1 |
| PUT/DELETE | `/llm-configs/{config_id}` | Merge validation, provider switching rules and token cache cleanup (§10.1) |
| POST | `/llm-configs/{config_id}/test` | Timeout 15 seconds (60 for GenAI Hub), `max_tokens` 5 (16 for GenAI Hub), message "Hi" |
| GET/PUT | `/ai-query-settings` | §12.5 |
| GET | `/genaihub/environments` | `[{key,label,base_url}]` |
| POST | `/genaihub/login` | Returns `{account, expires_at, models, models_error}`; auth errors return 400 `{"detail":{"code","message"}}` |
| GET | `/llm-configs/{id}/genaihub/status` | `GenaihubStatusResponse` |
| GET | `/llm-configs/{id}/genaihub/models` | Never triggers browser login; auth errors return 400 `{code,message}`; HTTP errors return 502 `模型目录获取失败: ...` |
| POST | `/llm-configs/{id}/genaihub/logout` | 204 |
| POST | `/nl-query` | Legacy single-turn NL→SQL, LLM timeout 90 seconds |
| POST | `/nl-query-stream` | SSE, see §11 |

**Conversations**

| Method | Path | Key points |
|--------|------|------------|
| GET | `/conversations` | Sorted by `updated_at DESC`; `message_count` counts user messages only |
| GET | `/conversations/user-questions` | Deduplicated question list, newest first |
| GET | `/conversations/{id}` | Details; `skill_ids` is the historical union over all messages (ascending), `bound_skill_ids` comes from the conversation column |
| POST | `/conversations` | 201 |
| PUT | `/conversations/{id}/skill-ids` | Deduplicated; unknown ids return 400 `未知技能 ID: [...]`; returns `{id, bound_skill_ids}`; does **not** update `updated_at` |
| DELETE | `/conversations/{id}` | 204 |

**Skills**

| Method | Path | Key points |
|--------|------|------------|
| GET/POST | `/skills` | Duplicate name returns 409 |
| GET/PUT/DELETE | `/skills/{skill_id}` | Deleting a skill also removes its id from every conversation's bindings |
| POST | `/skills/enhance` | Uses the default LLM config, or the first one if there is no default; temperature 0.3, `max_tokens` 2048, timeout 120 seconds; LLM errors return 502, timeout returns 504, GenAI Hub auth failure returns 502 `GenAI Hub 认证失败 [code]: msg` |

### 5.3 Value Serialization

PostgreSQL query results take two serialization paths with **different** rules. Both must be reproduced.

**A. REST responses** (`/data`, `/query`, `/chart-data`, etc.) go through FastAPI's `jsonable_encoder` and Pydantic v2 JSON mode.
**B. SSE and tool results** (the `result` event, tool payloads sent to the LLM) go through `json.dumps(..., ensure_ascii=False, default=str)`, i.e. types that cannot be serialized natively are converted with `str(value)`.

| Python type returned by asyncpg (PG type) | A (REST) | B (SSE/tools) |
|-------------------------------------------|----------|---------------|
| `int` (int2/4/8) | number | number |
| `float` (float4/8) | number (Python repr); NaN/Inf behavior per golden samples | `NaN`/`Infinity` literals (`json.dumps` defaults to `allow_nan=True`) |
| `Decimal` (numeric) | Per golden samples (Pydantic v2 usually outputs a string for Any fields) | `str(Decimal)`, e.g. `"12.30"`, `"1E+3"` |
| `datetime` (timestamp/timestamptz) | ISO 8601, `T` separator, UTC as `Z` | `str()`, space separator, with `+00:00` |
| `date`, `time`, `timedelta` (interval) | ISO format; timedelta as ISO 8601 duration (e.g. `P1DT2H`) | `str()`, e.g. `1 day, 2:00:00` |
| `UUID` | string | string |
| `bool`, `None` | true/false/null | same |
| `str` (text/varchar/enum; **json/jsonb are returned as str by default**) | string | string |
| `bytes` (bytea) | Per golden samples | `str(b'..')` form |
| `list` (arrays) | array, rules applied recursively to elements | same |
| `asyncpg.Record`/others (inet, cidr, range, geometric types, etc.) | Per golden samples | `str()` |

Implementation requirements:

- `pg/value.rs` defines a `PgValue` enum that binary-decodes built-in types by OID and offers two outputs: `to_rest_json()` and `to_py_str_json()`.
- Unknown OIDs (extension types): if the binary payload is valid UTF-8, treat it as text; otherwise output a hex string. Register this in COMPAT.md.
- Python-style float formatting (`json.rs::py_float_repr`): shortest round-trip representation; exponent form when `exp < -4 || exp >= 16`; exponent written as `e-05`/`e+16` (at least two digits); integral floats get `.0`.
- **M0 deliverable**: for each type in the table above, take one representative value and have the Python version generate golden JSON for paths A and B (`parity/golden/values/*.json`). Cells marked "per golden samples" are decided by the golden samples.

### 5.4 422 Validation Errors

The format matches FastAPI/Pydantic v2:

```json
{"detail":[{"type":"greater_than_equal","loc":["body","page_size"],"msg":"Input should be greater than or equal to 1","input":0,"ctx":{"ge":1}}]}
```

Error types to cover:

- `missing`, `json_invalid`, `model_attributes_type`
- `int_parsing`, `int_from_float`, `float_parsing`, `bool_parsing`, `string_type`
- `greater_than_equal`, `less_than_equal`, `literal_error`
- `value_error` (`ValueError` raised in a `model_validator`, e.g. `OpenAI 兼容配置需要填写 api_base 和 api_key`; the msg is prefixed with `Value error, `)

The `url` field (Pydantic's error docs link) must match the Pydantic version in use; the version is taken from the golden samples. The frontend only shows `detail` to the user when it is a string, but the 422 structure is still part of the contract.

---

## 6. Config Database (SQLite)

### 6.1 Location

- When `DATA_DIR` is set, the DB file is `$DATA_DIR/config.db`.
- When it is not set, Python uses `backend/data/config.db` (relative to the source directory). The Rust version uses **`<current working directory>/data/config.db`**, which is `/app/data` in Docker, the same as today.
- Missing directories are created automatically.

### 6.2 DDL and Migrations

- Reuse Python's `DDL` string ([sqlite_store.py](../../backend/app/sqlite_store.py)) **verbatim** in `store/ddl.rs`, run with `execute_batch`.
- Migrations run in the **same order** as Python's `init_db`, so new DBs have the same column order as old ones:
  1. Run the DDL.
  2. `_migrate_legacy_secrets`: handle `db_connections.password` and `llm_configs.api_key`.
  3. `conversation_messages.skill_ids`.
  4. `conversations.connection_schemas`.
  5. `conversations.skill_ids`: backfill each conversation's last-message skill_ids **only if this startup actually added the column**.
  6. Add the 5 tunnel columns in order.
  7. Add the 6 GenAI Hub columns in order (provider, genaihub_env, auth_mode, aad_username, aad_password, aad_totp_secret).
  8. Commit.
- Ignore "duplicate column" errors from `ALTER TABLE`. The ignored scope must match Python's `except sqlite3.OperationalError: pass`.

### 6.3 Storage Formats

- Time columns use SQLite `datetime('now')` text (`YYYY-MM-DD HH:MM:SS`, UTC) and are returned as strings unchanged.
- JSON columns are all written with Python `json.dumps`'s default separators `", "`/`": "`. `ensure_ascii` differs per write site; reproduce it exactly in Rust with `json.rs::py_dumps(value, ensure_ascii)`:
  - `ensure_ascii=False`: `conversations.connection_schemas`, `conversation_messages.answer_blocks`, `conversation_messages.raw_messages`, `skills.source_questions`.
  - Default (`ensure_ascii=True`): every `skill_ids` column, including the migration backfill and the rewrite on skill deletion.
- `_parse_skill_ids`: returns `[]` on parse failure or when the value is not a list; accepts only ints (excluding bool) and deduplicates in first-occurrence order.

### 6.4 Store Semantics (Excerpt; the Source Wins)

- List endpoints sort by `created_at DESC`; conversations sort by `updated_at DESC`.
- Setting `is_default=1` on an LLM config clears it on all other configs in the same transaction.
- `mask_api_key`: returns `***` if the length is under 8, otherwise the first 3 characters + `...` + the last 4. GenAI Hub configs return `""`.
- `add_message` updates the conversation's `updated_at`; `update_skill_ids` does not.
- Deleting a skill removes its id from every `conversations.skill_ids` in the same transaction.
- `AadTokenCacheStore`: `INSERT ... ON CONFLICT(cache_key) DO UPDATE`; `refresh_token` is stored encrypted.

### 6.5 Concurrency

Within one backend process, SQLite write concurrency is handled by one connection per operation plus WAL and busy_timeout, the same as Python.

### 6.6 Interchangeability Boundary

- **Supported**: stop the Python backend and start the Rust backend with the same `DATA_DIR`/key file, or vice versa. Data is fully readable and writable without migration.
- **Not supported**: both backends pointing at the same `DATA_DIR` **at the same time**. In-memory GenAI Hub tokens and pool state are not shared; data will not be corrupted, but the behavior is undefined. The launcher switch guarantees only one of them runs at a time.

---

## 7. Keys and Encryption

- **Key file**:
  - If `AIDBQUERY_KEY_FILE` is set, use that path.
  - Otherwise, on Windows use `%APPDATA%\aidbquery\secret.key` (the user home directory if `APPDATA` is empty).
  - On other platforms use `$XDG_CONFIG_HOME/aidbquery/secret.key`, where `XDG_CONFIG_HOME` defaults to `~/.config`.
  - If the file does not exist, generate a Fernet key (urlsafe base64 of 32 bytes, written as text) and set permissions `0600` (failures ignored on Windows).
- **Encrypted fields**: `db_connections.password`, `db_connections.tunnel_auth_password`, `llm_configs.api_key`, `llm_configs.aad_password`, `llm_configs.aad_totp_secret`, `aad_token_cache.refresh_token`.
- **`_decrypt` fallback chain**: try Fernet decryption first; on failure, decode as legacy base64 and treat as UTF-8 text; if that also fails, **return the value unchanged**.
- **`_is_legacy_base64`**: true when Fernet decryption fails and `b64decode(validate=True)` succeeds. This means a plaintext that happens to be valid base64 is also "migrated" as legacy data. This is bug compatibility; the Rust version keeps the same behavior.
- **Startup migration** only handles the `password` and `api_key` columns (**not** `tunnel_auth_password`), as in Python.
- **Test requirement**: values encrypted by Python must decrypt in Rust, and values encrypted by Rust must decrypt in Python. Both directions must be covered (§14).

---

## 8. PostgreSQL Pools

- **DSN**: `postgresql://{quote(user)}:{quote(password)}@{host}:{port}/{database}`, URL-encoded the same way as Python `urllib.parse.quote(safe="")`. The Rust implementation builds a `tokio_postgres::Config` directly instead of concatenating strings, but tests must prove that connections with special-character passwords behave the same as in Python.
- **SSL attempt order**:

  | ssl_mode | Attempt order |
  |----------|---------------|
  | prefer | SSL, then plaintext on failure |
  | allow | Plaintext, then SSL on failure |
  | require | SSL only |
  | others | Plaintext only |

  SSL **does not verify certificates or host names**.
- **Pool parameter mapping**:

  | asyncpg | Rust implementation |
  |---------|---------------------|
  | `min_size=pool_min` | **Pre-warm** `pool_min` connections when creating the pool; any failure means pool creation fails (as in asyncpg) |
  | `max_size=pool_max` | deadpool `max_size` |
  | `max_inactive_connection_lifetime=pool_idle` | A background task runs `pool.retain(|_, m| m.last_used() < idle)` every `min(pool_idle, 30)` seconds, never going below min |
  | `command_timeout=query_timeout` | Wrap each statement in `tokio::time::timeout`; on timeout, cancel the query via `cancel_token().cancel_query()` and return a timeout error whose message matches the Python capture path |

- **Timeouts**: at startup each pool has a 10-second creation timeout; pools are created **concurrently**, and failed ones are set to `None` and logged. Connection tests run `SELECT 1` with a 5-second timeout.
- **Tunnel connections**: when `tunnel_mode=1`, host/port are replaced with the local bridge address `127.0.0.1:<port>`, and plaintext is forced (TLS is carried by WSS).
- **Read-only execution**: custom queries run `SET TRANSACTION READ ONLY` inside a transaction before the user's SQL.
- **Parameter types**: asyncpg binds parameters using the type inferred by the server (e.g. `time_from` is passed as a string to `$n::timestamptz`). The Rust version uses `query_typed` or explicit parameter types to get the same behavior.

---

## 9. WSS Tunnel

Port [ws_tunnel.py](../../backend/app/ws_tunnel.py) line by line:

- One listener per connection name, listening on `127.0.0.1:0`. The listener is rebuilt when `(host, port, path, user, password)` changes.
- Before starting the listener, do one **probe handshake**. If the probe fails, raise: `隧道连接失败: 无法在 15 秒内建立 WSS 隧道（请检查企业网络、隧道路径与隧道服务是否可用）` (verbatim).
- WebSocket parameters:
  - URL: `wss://{host}:{tunnel_port}{tunnel_path}`
  - No certificate verification
  - `Authorization: Basic base64(user:password)`
  - Subprotocol `binary`
  - No compression
  - Open timeout 15 seconds
  - Ping interval 30 seconds, ping timeout 20 seconds
- Each TCP connection gets its own WebSocket, and bytes are forwarded both ways. When either side closes, the other is closed too.
- `stop(name)` and `stop_all()` semantics match Python; the temporary test key `temp-test-<uuid>` is torn down after the test.
- For the server side see [docs/wss-tunnel-server.md](../wss-tunnel-server.md). The Rust client must work with the existing tunnel service; verify during integration.

---

## 10. LLM Client and GenAI Hub

### 10.1 LLM Config CRUD Rules (routers/llm.py)

- **Create**:
  - When `provider=genaihub`: validate the model name (`gaih-claude*` returns 400 with `本期 GenAI Hub 只支持 OpenAI 兼容模型，Claude（gaih-claude-*）暂不支持`); set `api_base` to the environment's `base_url`; `api_key=""`; strip `aad_username`.
  - Other providers: set the 5 GenAI Hub fields to None.
- **Pydantic `model_validator` rules**:
  - genaihub missing `genaihub_env`, `auth_mode`, `aad_username` or `aad_password` returns 422 `GenAI Hub 配置缺少字段: a, b`.
  - openai_compatible missing `api_base` or `api_key` returns 422 `OpenAI 兼容配置需要填写 api_base 和 api_key`.
- **Update**:
  - First drop fields whose value is None, and also drop `clear_totp_secret=false`; if no fields remain, return 400 `未提供任何更新字段`.
  - Return 404 if the config does not exist.
  - If the merged result is genaihub: check missing fields and return 400 `GenAI Hub 配置缺少字段: ...`, where `aad_password` is satisfied by either the original record or this request; validate the model name; reset `api_base`; set `api_key` to `""` when switching from another provider.
  - Switching from genaihub to openai_compatible requires `api_base` and `api_key`, otherwise return 400 `切换为 OpenAI 兼容需要填写 api_base 和 api_key`.
  - If the original record is genaihub and the provider, env or username (case-insensitive) changes, call `_cleanup_token_cache`: log out if no other config still references the same `env|username`.
- **Delete**: if the deleted config is genaihub, also call `_cleanup_token_cache`.

### 10.2 Unified Requests (llm_client)

- **openai_compatible**: `POST {api_base.rstrip('/')}/chat/completions` with header `Authorization: Bearer {api_key}`; the body is sent as is; **TLS is not verified**.
- **genaihub**:
  - The URL is `{env.base_url}` + `/openai/v1/chat/completions` (when the model name starts with `gaih-`, case-insensitive) or `/onprem/v1/chat/completions`.
  - The token comes from `token_manager.get_token`.
  - In the body, `max_tokens` is renamed to `max_completion_tokens` (with `setdefault` semantics).
  - Drop `temperature` when the model name matches `^gaih-gpt-6` (case-insensitive) or is in `learned_no_temperature`.
  - **TLS is verified** by default; it is turned off when `AIDBQUERY_GENAIHUB_INSECURE_TLS` is `1`/`true`/`yes`.
- **`send_chat` retries** (genaihub only):
  - On 401, invalidate the access token and retry once.
  - On 400 whose body contains `temperature` together with `unsupported` or `not support`, add the model to `learned_no_temperature` and retry once.
  - For streaming requests, the caller is responsible for closing the response.
- **`error_detail`**:
  - Prefer `json.error.message`; fall back to `json.message` when there is no `error`; otherwise use the raw text. Strip it and take the first 500 code points.
  - genaihub has 4 specific rewrites (model not in deployment, tool calls not supported, 410 retired, 401), with messages matching verbatim.

### 10.3 Environment Presets

| key | label | base_url | client_id |
|-----|-------|----------|-----------|
| qa | QA | `https://api-gw.genaihub.qa.volvogroup.net` | `a18b5274-e7df-4ae7-a9af-b5d200dd200f` |
| prd | PROD | `https://api-gw.genaihub.prd.volvogroup.net` | `4fc1162a-2445-40f9-b3fd-0198e3c4f204` |

- The tenant is `f25493ae-1c98-41d7-8a33-0be75f5fe603`, and the authority is `https://login.microsoftonline.com`.
- The scope is `api://{client_id}/user.access openid profile offline_access`.
- base_url can be overridden with `AIDBQUERY_GENAIHUB_{QA|PRD}_BASE_URL` (rstrip `/` after overriding), and client_id with `AIDBQUERY_GENAIHUB_{QA|PRD}_CLIENT_ID`.

### 10.4 OAuth and Token Management

- **`_post_token`**: form POST, 30-second timeout, **TLS verified by default** (Python httpx's default). If the response body is not JSON, return `{"error":"invalid_response","error_description":text[:300]}`.
- **ROPC, refresh, device code polling**: parameters match Python. Device code polling rules:
  - On `slow_down`, increase the interval by 5 seconds.
  - Keep polling only on `authorization_pending`; any other error calls `map_aad_error` and stops.
  - If the browser side has finished but no token arrives within 30 seconds, return `TIMEOUT 浏览器已完成登录，但未能取到 token`.
  - The overall deadline is `min(timeout, expires_in) + 10` seconds.
- **`map_aad_error`**: uses the AADSTS mapping table (10 entries). `invalid_grant` maps to `INVALID_GRANT`; everything else maps to the default. The message is the first line of the description, truncated to 300 code points.
- **JWT account name**: take the first present value among `upn`, `preferred_username` and `unique_name`; the signature is not verified.
- **TokenManager**:
  - The cache key is `"{env}|{username.strip().lower()}"`, with one `tokio::sync::Mutex` per key.
  - If the token has more than 300 seconds left, return it directly.
  - Otherwise refresh with the refresh token from memory or the DB. If refreshing hits `INVALID_GRANT`/`MFA_REQUIRED`, delete the cache and continue; on any other error, record `last_error` and raise.
  - When `auth_mode=ropc`, log in with ROPC.
  - Otherwise return `LoginRequired` with the message `GenAI Hub 登录已失效，请在「AI 配置」页重新登录`.
  - **Queries never implicitly trigger browser login.**
- **`status`**: `logged_in` = not expired **or** has a refresh token **or** has a cache record in the DB. `expires_at` is returned only when not expired.

### 10.5 Model Catalog

- Request `GET {base}/modelcatalog/deployments` with a 30-second timeout; cache for 300 seconds (login bypasses the cache).
- Filter rules:
  - Skip entries with `type=ai-foundry-anthropic` or a name starting with `gaih-claude`.
  - Skip entries whose `capabilities.chatCompletion` is not `"true"`.
  - Skip entries where `provisioningState` exists and is not `Succeeded`.
  - Skip names in the deprecated set or matching the exclusion regex.
- Output fields: `onprem` = `type=="external"`; `supports_tools` = name does not match `^gaih-gpt-6`; `max_output_tokens` is output only when the value is purely numeric.
- Sort by `(onprem, !supports_tools, name)`.

### 10.6 Browser Auto-login Sidecar (D3)

**Motivation**: the Python version drives the system Edge with Playwright (sync API). The Rust ecosystem has no mature equivalent of Playwright, so Rust calls a Node Playwright script instead and **ports step by step** the page state machine of [entra_browser.py](../../backend/app/services/genaihub/entra_browser.py).

**Components**:

- `backend-rs/sidecar/aad-browser/login.mjs`: depends on `playwright-core` and downloads no browser. Channel rules match Python:
  - When `AIDBQUERY_PLAYWRIGHT_CHANNEL` is `chromium` or `bundled`, use Playwright's bundled Chromium (in Docker, also install `playwright` and run `npx playwright install chromium`).
  - Any other value is used as the channel.
  - When unset, use `msedge` on Windows and the bundled Chromium on other platforms.
- `services/genaihub/browser_sidecar.rs`: handles start-up, communication, cancellation and error mapping.

**Node executable lookup order**:

1. `AIDBQUERY_NODE` (injected by the launcher after cutover; may point to Electron with `ELECTRON_RUN_AS_NODE=1` also set).
2. `node` on `PATH` (`adq` itself requires Node ≥ 18).

If neither is found, return `GenaihubAuthError("PLAYWRIGHT_MISSING", "<install guidance for the Rust deployment form>")`, which is a §2.4 category 5 deviation.

**Script location**: use `AIDBQUERY_AAD_SIDECAR` if set, otherwise `<executable directory>/sidecar/aad-browser/login.mjs`.

**Protocol** (stdio, UTF-8, NDJSON):

- **Request** (Rust → stdin, first line): `{"verification_uri","user_code","username","password","totp_secret","timeout_s","channel","debug_dir"}`. **The password and TOTP are passed only via stdin**, never in command-line arguments or environment variables.
- **Events** (stdout):
  - `{"event":"step","name":"code-entered","host":"login.microsoftonline.com","note":""}`, logged by Rust.
  - Terminal: `{"event":"done","reason":"device-signed-in"|"token-received"}` or `{"event":"error","code":"CREDENTIALS","message":"Entra ID 报错：..."}`.
- **Cancellation**: once Rust's polling obtains a token, it writes `{"cmd":"stop"}` to stdin. The script's `is_done()` checks whether stop has been received. If the process has not exited within 15 seconds, kill the process tree.
- **stderr**: forwarded to the backend log.

**Porting requirements**:

- Selectors, text matching, attempt limits (email 3, password 2, TOTP 3, confirmation page 5, Approve 3, etc.), wait durations, error codes and Chinese messages in `login.mjs` must match Python **item by item**.
- This includes the rule that Enter must never be pressed on the "Approve sign-in on another device" page, and the WebAuthn blocking script.
- TOTP is implemented in Node with `crypto`, matching `totp_now`, and supports `otpauth://` as well as SHA1/256/512, digits and period.
- Cross-check with RFC 6238 test vectors and vectors generated by Python.

**`DEVICE_LOGIN_TIMEOUT_S`**: 180 seconds. The screenshot feature of `AIDBQUERY_AAD_DEBUG_DIR` stays unchanged.

---

## 11. AI Query Stream (`POST /api/v1/nl-query-stream`)

### 11.1 SSE Frame Format

- Each event has the format `data: {json}\n\n`, where the JSON is produced by `json.dumps(obj, ensure_ascii=False, default=str)`, i.e. **separators with spaces** `", "`/`": "`. Key order: `type` first, then insertion order.
- Response headers: `content-type: text/event-stream; charset=utf-8`, `Cache-Control: no-cache`, `Connection: keep-alive`, `X-Accel-Buffering: no`.
- The router layer re-encodes the `done` event with `json.loads` followed by `json.dumps(event, ensure_ascii=False)`, adding `conversation_id`. Events generated by the router layer itself (conversation, internal error, save failure) do not use `default=str`.
- Event types: `conversation`, `think`, `sql`, `result`, `error`, `done`.

  | Event | Fields |
  |-------|--------|
  | conversation | `{conversation_id}` |
  | think | `{content}` |
  | sql | `{content}` |
  | result | `{columns, rows, total_rows}` |
  | error | `{message}`; errors produced by the router layer also carry `correlation_id` (`uuid4().hex[:12]`) |
  | done | `{message, llm_time_ms?, conversation_messages?, conversation_id?}` |

### 11.2 Router Flow ([routers/llm.py](../../backend/app/routers/llm.py))

1. Generate a correlation id. Connections are chosen by `_resolve_connections` (the new `connections` list takes priority; the old single-connection fields are the fallback).
2. Compute `effective_skill_ids`: use the ids given explicitly in the request if any (deduplicated, order preserved), otherwise the conversation's bound skill_ids. Build the skill prompts: a non-empty `system_prompt` plus `user_prompt_template`.
3. If there is no `conversation_id`, **create the conversation first**, titled with the first 30 code points of the question. The first event sent is `conversation`.
4. Forward the agent's events while collecting blocks: `think`, `sql`, `result` and `error` each form a block, and **consecutive think events are merged** into one block.
5. After the agent's `done`: trim the summary text from the end of the last think block and append it as a `summary` block; then persist (user message + assistant message, with `raw_messages` taken from `conversation_messages`); update the conversation's skill bindings; finally send the `done` event with `conversation_id`.
6. **Client disconnect**: if the normal persistence flow has not started, start a background task **detached from the request lifecycle** to save partial results. The saved content gets the note `⚠️ 连接中断，以上为部分结果；可继续提问接着分析。`, and `raw_messages` is `"[]"`. If normal persistence has already started, skip this step.
   - **Rust implementation**: the SSE body is a `Stream` with request state held in an `Arc`. In the Stream's `Drop`, detect "not finished and persistence not started"; in that case `tokio::spawn` a save task and register it in `background_saves`.
7. **Internal exception**: first persist partial results (note `查询过程中发生内部错误，以上为部分结果`), then send error `查询过程中发生内部错误，请稍后重试` (with `correlation_id`), then send `{"type": "done", "message": ""}`.
8. **Persistence failure**: send error `查询结果保存失败，请检查服务日志` (with `correlation_id`) and end the stream **without sending done**.
9. If the agent stream ends without a done event, normal persistence still runs; only the done event is not sent.

### 11.3 Agent Loop ([llm_agent_service.py](../../backend/app/services/llm_agent_service.py))

**Strategy**: **port function by function**, no redesign. All constants, prompts, regexes and messages live in `agent/prompts.rs` and `agent/consts.rs`, each annotated with the corresponding Python source line number to make syncing easy.

Checklist:

- **Availability check**: skip selected connections whose pool is unavailable. If all are unavailable, send error `所选数据库均不可用: a, b`, then done. If no tables are found at all, send `所选数据库中没有找到任何表`. If some are unavailable, append a `## Unavailable Databases` section after the schema text.
- **Schema text**: at most 5 schemas, at most 20 tables per schema, at most 50 columns per table; annotations included; when the language is zh, the label is "业务说明".
- **Prompts**: `AGENT_SYSTEM_PROMPT`, `TOOL_DEFINITION` (`query_database(database?, sql)`), the language instruction prefix before the user message, the skill section and the language REMINDER after it.
- **History**: filter out system messages and malformed assistant messages, then cut with `_trim_history(messages, max_history_messages)`. **Each round** sends only the most recent window to the LLM; the full `messages` keeps accumulating for persistence.
- **Run memo**:
  - Ledger limit 60 lines or 6,000 characters.
  - Each SQL statement gets a fingerprint. Repeated SQL is not run again; the cached payload (≤ 20,000 characters) is replayed instead, and a reminder is sent after 3 repeats.
- **Budget**: `max_tool_calls` and `max_query_seconds`. At 85% usage, send a convergence reminder. When exhausted, send error `本次查询已用完{SQL 条数|时间}预算（已执行 x/y 条 SQL，已用时 a/b 秒），正在强制收尾；可在「AI 配置 → 通用设置」调大预算。`, then wrap up with `tool_choice:"none"`, allowing 1 retry.
- **Each round**: a streaming chat/completions request with tools, `tool_choice` `auto` (`none` when wrapping up). Parse SSE `data:` lines chunk by chunk:
  - Accumulate `delta.content` and push it as think events (push cadence per the source).
  - Concatenate `id`, `name` and `arguments` of `delta.tool_calls` by index.
  - Record `finish_reason`.
- **Degeneration watchdog**: check `prompt_echo`, `repetition` and `markup_prefix` every 2,000 characters. On a bad round (tool-markup regex match), retry once; if it still fails, send the fixed-text error and done.
- **`finish_reason=length`**: continue automatically per `auto_continue_rounds`.
- **Timeout**: the read timeout is `request_timeout_sec`. On timeout, send error `LLM 响应超时（{n}s），结论不完整；...`; content generated so far is kept.
- **LLM non-200**: send error `LLM API 错误 ({status})`, with `: {error_detail}` appended for genaihub, then done. On GenAI Hub auth failure, send `GenAI Hub 认证失败 [code]: message`.
- **SQL execution**:
  - Validate with `validate_readonly_sql` first.
  - Execute (the timeout uses the connection's `query_timeout` and the remainder of `max_query_seconds`; per the source).
  - On failure, append the enhanced hint to the error.
  - On success, truncate the result to `max_result_rows` rows with a note; send a result event whose rows are truncated and whose `total_rows` is the full row count.
  - Prefix tool results with the language REMINDER.
  - Serialize with rule B from §5.3.
- **Ending**:
  - On normal completion, done carries `message=answer_text`, `llm_time_ms` and `conversation_messages` (the trimmed history).
  - On reaching `max_rounds`, send error and done.
  - If the budget is exhausted and the model gives no conclusion, send the fixed-text error and done.
- **Byte equivalence of LLM request bodies**: Python builds the request body with `httpx`'s `json=`. httpx 0.28 uses `json.dumps(ensure_ascii=False, separators=(",", ":"), allow_nan=False)`: Chinese not escaped, compact separators, and an error on NaN. The Rust version must produce the same byte stream. In parity tests, the mock LLM server records request bodies for byte-by-byte comparison (§14.2). The `content` of a tool result is itself a string produced by `json.dumps(payload, ensure_ascii=False, default=str)`, using the default separators with spaces.

### 11.4 Single-turn `POST /nl-query`

[llm_service.py](../../backend/app/services/llm_service.py): build the schema text, apply `SYSTEM_PROMPT_TEMPLATE`, call the LLM (90-second timeout, with the config's temperature and max_tokens); extract SQL with `_extract_sql`, validate and execute it, and return `NLQueryResponse`. The error messages `LLM API 调用失败 ({status}): {detail}` and `GenAI Hub 认证失败 [..]: ..` must match verbatim.

---

## 12. Other Services

### 12.1 SQL Validation

[sql_validator.py](../../backend/app/services/sql_validator.py):

1. Strip `--` and `/* */` comments.
2. Match forbidden keywords with a regex (word boundaries, case-insensitive): INSERT, UPDATE, DELETE, DROP, ALTER, TRUNCATE, CREATE, REPLACE, GRANT, REVOKE, COPY, VACUUM, EXECUTE, CALL, DO.
3. Reject multiple statements.
4. Must start with SELECT or WITH.

All Chinese error messages match verbatim. Run parity tests with a corpus of 200+ SQL statements generated by Python.

### 12.2 Data Browsing

[db_explorer_service.py](../../backend/app/services/db_explorer_service.py): SQL text ported verbatim. Column names for order_by and time_column are validated against an `information_schema` whitelist; invalid names raise `ValueError`, which maps to 404. Count queries and pagination logic stay the same.

### 12.3 Charts

[chart_service.py](../../backend/app/services/chart_service.py): SQL construction, combinations of aggregation and time truncation, and the conversion of labels and data.

### 12.4 Autocomplete

[custom_query.py](../../backend/app/routers/custom_query.py): keyword list order, alias regex, 1/2/3-part prefix logic and result order must all match.

### 12.5 AI Query Settings

[ai_query_settings.py](../../backend/app/services/ai_query_settings.py):

- Defaults: `max_rounds` 500, `max_tokens` None, `request_timeout_sec` 120, `max_result_rows` 100, `auto_continue_rounds` 1, `max_history_messages` 20, `max_tool_calls` 150, `max_query_seconds` 900.
- Bounds per the source.
- Only overridden values are stored in `app_settings`, with keys prefixed by `ai_query.`.
- PUT distinguishes whether a field is **present**: `max_tokens: null` deletes the override. Rust implements this with `Option<Option<T>>` and `serde_with::double_option`.

### 12.6 Skill Enhancement

[skills.py](../../backend/app/routers/skills.py): `ENHANCE_SYSTEM_PROMPT` ported verbatim. The user message is `"Enhance the following prompt:\n\n" + raw_prompt`.

---

## 13. Running and Configuration

| Variable | Default | Notes |
|----------|---------|-------|
| `DATA_DIR` | `./data` | Directory of the config DB (§6.1) |
| `CORS_ORIGINS` | `http://localhost:5173,http://127.0.0.1:5173` | |
| `AIDBQUERY_KEY_FILE` | Platform-specific (§7) | |
| `AIDBQUERY_GENAIHUB_{QA,PRD}_BASE_URL` / `_CLIENT_ID` | Presets | §10.3 |
| `AIDBQUERY_GENAIHUB_INSECURE_TLS` | empty | `1`/`true`/`yes` turns off TLS verification |
| `AIDBQUERY_PLAYWRIGHT_CHANNEL` | empty | §10.6 |
| `AIDBQUERY_AAD_DEBUG_DIR` | empty | Screenshot directory for browser login |
| `AIDBQUERY_NODE` | empty | **New**: path to the Node executable (§10.6) |
| `AIDBQUERY_AAD_SIDECAR` | empty | **New**: path to the sidecar script |
| `RUST_LOG` | `info` | **New**: log level |

- CLI: `aidbquery-backend [--host 0.0.0.0] [--port 8000]`.
- Executable name: `aidbquery-backend` during development. At cutover it can be copied to `aiquery-backend.exe` as needed for compatibility with [electron/main.js](../../electron/main.js).

---

## 14. Testing and Acceptance

### 14.1 Rust Self-tests (`cargo test`)

- Unit tests:
  - `pystr`, `py_float_repr`, `py_dumps`
  - SQL validation
  - Autocomplete
  - `map_aad_error`
  - Catalog filtering
  - `_rewrite_genaihub_body`
  - `error_detail`
  - JWT account name parsing
  - History trimming
  - Memo and fingerprints
  - Degeneration detection
  - Settings bounds
- Encryption interop: the repo ships a Python-generated key and ciphertext fixtures that Rust must decrypt; ciphertext generated by Rust is decrypted by a Python script in CI.
- SQLite: after initializing from an empty DB, the DDL in `sqlite_master` and `PRAGMA table_info` match Python's exactly. Use old-DB fixtures (missing each migration column) to verify migration order and the skill_ids backfill.
- Port the `respx` cases: move the cases in [backend/tests/test_genaihub.py](../../backend/tests/test_genaihub.py) to `wiremock`.

### 14.2 Parity Tests (Python ⇄ Rust)

A harness under `backend-rs/parity/`, written in Python to reuse httpx:

1. Set up the environment:
   - PostgreSQL 16 (Docker), loaded with a fixed dataset covering every type in §5.3.
   - **Mock LLM server**: scripted streaming replies, recording received requests.
   - **Mock Entra ID and GenAI Hub**.
   - A WSS tunnel service instance.
2. Start the Python backend and the Rust backend, each with a copy of the **same** `DATA_DIR` and key file.
3. Replay HTTP request sequences per test case, covering all 46 endpoints and the error branches. Compare:
   - Status codes
   - Key response headers
   - Response bodies: normalize first (replace `created_at`/`updated_at`/`id`/timing fields with placeholders), then compare byte by byte
   - SSE event sequences: normalize, then compare event by event
   - Request bodies received by the mock LLM: byte by byte
   - SQLite contents afterwards: decrypt encrypted fields before comparing
4. Interchangeability: run a set of cases with Python, then continue with Rust on the same `DATA_DIR`, and also the reverse.

### 14.3 Acceptance Criteria

- [ ] 100% of parity cases pass. Differences may only appear in the whitelist registered in COMPAT.md.
- [ ] Point the (unmodified) frontend at the Rust backend and walk through every page by hand: connection management (direct and tunnel), data browsing, charts, custom queries, AI config (OpenAI-compatible, GenAI Hub ROPC, browser login), AI query (multi-turn, skills, resuming after disconnect), skill management.
- [ ] Switch the same `DATA_DIR` back and forth between the two backends 3 times without losing data or login state (refresh token).
- [ ] Windows x64 and Linux x64 builds pass. Cold start to `/health` returning 200 takes under 1 second (excluding pool creation).
- [ ] No existing files modified (M0–M6), checked by a CI diff-scope check.

---

## 15. Packaging, CI and Cutover Plan (D1, D5)

### 15.1 Implementation Phase: New Files Only

| New file | Content |
|----------|---------|
| `backend-rs/Dockerfile` | Multi-stage: build on `rust:1-bookworm`, run on `debian:bookworm-slim`. With `ARG WITH_AAD_BROWSER=1`, install Node and `playwright`'s Chromium (with system deps) and copy the sidecar to `/app/sidecar`. `WORKDIR /app`, `EXPOSE 8000` |
| `docker-compose.rust.yml` | Override file: `docker compose -f docker-compose.yml -f docker-compose.rust.yml up`; the backend service uses `backend-rs/Dockerfile`; data volumes unchanged |
| `.github/workflows/rust-backend.yml` | `paths: backend-rs/**`. Runs fmt, clippy (`-D warnings`) and test (ubuntu + windows) in order; runs parity with a PostgreSQL service; builds `x86_64-pc-windows-msvc` and `x86_64-unknown-linux-gnu` release binaries and uploads them with the sidecar as artifacts; plus a "new files only" diff check |
| `backend-rs/scripts/build-sidecar.ps1` | Installs the sidecar's dependencies (`playwright-core`) with `npm ci --omit=dev`, outputting to `dist/sidecar` |

### 15.2 Cutover Phase M7 (Modifies Existing Files; Needs Separate Approval)

1. **Launcher switch**: [desktop/launcher/backend.js](../../desktop/launcher/backend.js) gets a new environment variable `AIDBQUERY_BACKEND=rust|python`. The default stays python in the first release and changes to rust after validation.
   - In rust mode, run `<runtime>/backend/aidbquery-backend.exe --host 127.0.0.1 --port <port>` directly, injecting `DATA_DIR`, `CORS_ORIGINS` and `AIDBQUERY_NODE` (pointing to the current Node: `process.execPath`).
   - `waitForBackend` and `stopBackend` need no changes.
   - `adq doctor` gets new checks: the Rust binary, the sidecar and `playwright-core`.
2. **Runtime bundle**: [scripts/build-runtime.ps1](../../scripts/build-runtime.ps1) bundles the Rust binary and the sidecar. CPython is kept for one release as a fallback and then removed; the bundle size is expected to shrink significantly.
3. **Electron installer**: the PyInstaller steps in [build.yml](../../.github/workflows/build.yml) and [release.yml](../../.github/workflows/release.yml) become cargo builds; the artifact name stays `aiquery-backend.exe`, so `electron/main.js` needs no changes.
4. **Docker**: the backend service in [docker-compose.yml](../../docker-compose.yml) switches to `backend-rs/Dockerfile`.
5. **Retire the Python backend**: after Rust has run stably for one release cycle, in a separate PR.

---

## 16. Milestones

| Milestone | Content | Exit criteria |
|-----------|---------|---------------|
| M0 | Scaffolding; `json.rs`/`pystr`; **golden sample collection** (§5.3 value serialization, 422, SSE frames, LLM request bodies); parity harness skeleton; CI | Golden samples committed, CI green |
| M1 | SQLite store, migrations, Fernet; `/health`, `/setup/status`; CRUD for skills, conversations, annotations and saved queries | Parity passes for those endpoints; encryption interop works |
| M2 | PG pools, SSL, value decoding; connection CRUD and tests; data browsing; charts; custom queries; autocomplete; SQL validation | Parity passes for those endpoints |
| M3 | WSS tunnel | Integration with the real tunnel service passes |
| M4 | LLM configs, tests, settings; llm_client; single-turn nl-query; skill enhancement; GenAI Hub ROPC, refresh, catalog, status, logout | Mock parity passes; ROPC verified against the QA environment |
| M5 | nl-query-stream and the agent loop (function-by-function port), persistence, disconnect save | SSE parity and byte-identical LLM request bodies |
| M6 | Browser login sidecar; Dockerfile; CI release artifacts; COMPAT.md; manual acceptance | Everything in §14.3 checked |
| M7 | Cutover (§15.2, needs separate approval) | Released |

---

## 17. Risks and Mitigations

| Risk | Impact | Mitigation |
|------|--------|------------|
| PG value serialization details (Decimal, NaN, time, extension types) differ from asyncpg/Pydantic | Frontend display and LLM input drift | Collect golden samples first in M0; per-type snapshot tests; register the extension-type fallback in COMPAT |
| Behavior differences between asyncpg and tokio-postgres (prepared statements, parameter type inference, `command_timeout` cancellation) | Query errors or different timeout semantics | Declare parameter types explicitly; cancel queries on timeout; parity covers timeout cases |
| Python float repr and JSON separators | Byte-level equivalence not met | Custom `py_float_repr`/`py_dumps` with property tests (comparing random values against Python output) |
| Complex agent loop (about 1,300 lines) | Branches missed during porting | Port function by function with line-number annotations; mock LLM scripts cover every branch (degeneration, continuation, budget, repeated SQL, timeout) |
| The Python backend keeps evolving meanwhile | The two diverge | Diff `backend/` at the start of each milestone; add an "affects the Rust version?" checkbox to the PR template (added in M7) |
| The Node sidecar depends on Node and Edge on the target machine | Browser login unavailable | `adq` guarantees Node on desktop; install it in Docker; return `PLAYWRIGHT_MISSING` when missing, ROPC still works |
| Disabling certificate verification in rustls | Security audit | Same as today (Python does not verify either); used only for PG SSL, OpenAI-compatible LLMs and the WSS tunnel; GenAI Hub and Entra ID keep verification |

---

## 18. Open Questions

1. M0 golden sample collection needs real Pydantic and FastAPI versions: use whatever CI actually installs from the versions pinned in `requirements.txt` (`fastapi==0.115.*`, `pydantic>=2.11,<3`, `httpx>=0.28.0`), and record the versions in the golden directory.
2. After cutover (M7), how long to keep the Python backend, and whether to keep `AIDBQUERY_BACKEND=python` as a fallback: suggest keeping it for one release cycle, to be confirmed then.
3. Whether macOS and Linux desktop builds are needed: the desktop edition is currently win32-x64 only; this spec covers only the Windows desktop plus Linux Docker.

---

## 19. Decision Log

| Date | Decision | Reason |
|------|----------|--------|
| 2026-12 | D1–D7 (§1.4) | Clarified with the requester |
| 2026-12 | The Rust `DATA_DIR` default is `./data` | Python's default depends on the source directory, which has no equivalent for a Rust binary; in Docker both give the same result |
| 2026-12 | SQLite opens a new connection per operation inside `spawn_blocking` | Matches Python's concurrency semantics and avoids lock-behavior differences from a connection pool |
| 2026-12 | PG TLS uses rustls with certificate verification disabled | Same as today, and no OpenSSL dependency |

## 20. Implementation Log

(Appended per milestone during implementation.)

### 20.1 M1–M7: full port and cutover (version 0.2.0-rust.1)

- `backend-rs/` ports every route, the SQLite stores, the PostgreSQL pools, the WSS tunnel, the LLM/GenAI Hub clients and the agent stream. Browser auto-login is implemented by a Node sidecar (`backend-rs/sidecar/aad-browser/`).
- The runtime package (M7) contains only the Rust executable and the sidecar; CPython is no longer bundled. npm publishes the preview `0.2.0-rust.1` under the `next` dist-tag.
- Known differences are listed in [backend-rs/COMPAT.en.md](../../backend-rs/COMPAT.en.md).
- Verification:
  - `cargo test`: 60 unit/integration tests pass (including every `test_genaihub.py` case except TOTP).
  - The Python and Rust backends were run side by side on copies of the same `DATA_DIR` and their responses compared byte for byte: SQLite-backed endpoints, metadata/table-data/query/autocomplete/connection-test endpoints against real PostgreSQL, and 404/405/307/422 responses. The only differences are those listed in COMPAT.
  - `/nl-query-stream` ran end to end on the Rust backend with a real LLM (agent loop, SQL execution, conversation persistence). GenAI Hub status, model list and connection test were verified.
- Not verified: the real Entra login flow of the browser auto-login sidecar.
