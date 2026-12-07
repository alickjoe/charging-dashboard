# Rust backend — compatibility notes

[中文](./COMPAT.md)

The Rust backend (`backend-rs/`) is a drop-in replacement for the Python/FastAPI backend (`backend/`).
Routes, request/response bodies, status codes, SQLite schema, and the secret-key file format are unchanged.
This document lists the known, intentional, or unavoidable differences.

## HTTP layer

| Area | Python (FastAPI/Starlette) | Rust (axum) |
|------|---------------------------|-------------|
| `json_invalid` 422 `ctx.error` | Python `json` module message | serde_json message (`type`, `loc`, `msg` are the same) |
| 405 `Allow` header | Methods of the first partially matching route, in set order (e.g. `GET`) | All methods registered on the path in axum order (e.g. `GET,HEAD,POST`) |
| Empty body + invalid path parameter | Both errors returned in one 422 | Only the `body` `missing` error is returned |
| NaN / ±Infinity in responses | Rendered as `NaN` / `Infinity` (not valid JSON) | Rendered as `null` |
| CORS | Starlette `CORSMiddleware` | tower-http `CorsLayer` with the same origins/methods/credentials, mirrored request headers, `max-age: 600` |
| Unhandled 500 | `text/plain`, without CORS headers | `text/plain`, with CORS headers |
| Trailing-slash redirect | 307 to the alternate path | Same (307, absolute `Location`, empty body) |

## Storage

- The schema, migrations (`ALTER TABLE` order), and the Fernet key file (`aidbquery/secret.key`) are the same, so an existing `DATA_DIR` can be reused directly.
- The unused Python helper `SettingsStore.get_many` is not ported.

## PostgreSQL

**Values**
- NaN / ±Infinity floats become `null`.
- `reg*` types render as their numeric OID; `money` renders as text in `$` format; range and bit types render as text.
- Unknown binary types render as UTF-8 text, or hex when not valid UTF-8. Composite (record) values serialize differently.
- Intervals count a year as 365 days and a month as 30 days (same as asyncpg).

**Errors**
- Error texts for rare parameter/type combinations are approximations of asyncpg's.
- OS/DNS errors use the CPython wording (e.g. `[Errno 111] Connect call failed (...)`); TLS handshake errors use rustls wording instead of OpenSSL wording.

**Connections and pools**
- DSN query parameters are ignored; the connection reset query is always the standard PostgreSQL set.
- A pooled connection is dropped after a command timeout.
- A null `pool_*` value is treated as the default; a port above 65535 fails with a different message.
- `execution_time_ms` / `latency_ms` use a high-resolution clock (Python's `time.monotonic()` on Windows has ~15.6 ms resolution, so its values were usually whole numbers).

**WSS tunnel**
- A client that requires a subprotocol may reject a server that omits it.
- Stopping a tunnel only stops accepting; already open connections keep running.
- The temporary tunnel used by `POST /connections/test` is always stopped (Python leaked it when pool creation failed).

## LLM / GenAI Hub / agent

- Error texts from the HTTP client and the JSON parser are reqwest/serde wording rather than httpx/Python `json` wording (including the JSON decode error in `/skills/enhance`). httpx's default request headers are not replicated.
- When node or the sidecar script is missing, the error is `PLAYWRIGHT_MISSING` (the same code Python used when Playwright was missing). If the sidecar exits without emitting any event, the error is `BROWSER_ERROR`.
- Catalog deployments that are not JSON objects are skipped.
- Agent stream: malformed chunks (non-string content, null `tool_calls`) are tolerated; non-string `sql`/`database` tool arguments are converted Python-style; tool arguments that are non-object JSON go down the error path.
- `/nl-query`: a failure calling the LLM that is neither a timeout nor an auth error returns 400; a missing JSON key returns 500; a non-array `raw_messages` history is treated as empty.

## Browser auto-login sidecar (`sidecar/aad-browser`)

Python's in-process Playwright is replaced by a Node.js sidecar (`login.mjs`, playwright-core). Differences:

- Unexpected errors use the code `BROWSER_ERROR` with the message `浏览器自动登录出错：…`.
- Invalid stdin input uses the code `CONFIG` with the message `sidecar 输入无效：…`.
- `browser.close()` is capped at 10 s. A headless Edge process may be left running if it does not exit in time.
- The reported `host` field excludes URL userinfo.
- `debug_dir` from stdin takes priority over the environment variable.

## Runtime packaging

- The runtime package contains only the Rust executable (`backend/aidbquery-backend.exe`) and the sidecar. No CPython is bundled.
- The sidecar runs on `AIDBQUERY_NODE`, falling back to the Electron executable with `ELECTRON_RUN_AS_NODE=1`.
- Logging is configured with `RUST_LOG` (default `info`).
