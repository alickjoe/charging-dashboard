# GitHub Copilot model provider — Spec

> Scope: Rust backend `backend-rs`, frontend, npm desktop packaging and installer (the Python/Docker backend is not supported). Chinese version: [github-copilot-provider.zh.md](./github-copilot-provider.zh.md).

## 1. Goals

1. Add a **GitHub Copilot** provider to AI Config: users sign in with their own GitHub account and use its Copilot subscription (including Volvo enterprise accounts).
2. Sign-in shows a code in a dialog and completes in the system browser (GitHub OAuth device flow).
3. After sign-in, list every model available to the account.
4. Copilot configs work for AI query (with the database tool), connection test and prompt enhancement, like the existing providers.

## 2. Decisions

| Question | Decision | Why |
| --- | --- | --- |
| How to call Copilot | Official **Copilot SDK** (`@microsoft/copilot-sdk` 2.0.16 stable) | GitHub Models was retired on 2026-07-30; calling internal Copilot APIs directly is not a public integration |
| Where it runs | Node sidecar `backend-rs/sidecar/copilot/bridge.mjs` | Same pattern as the GenAI Hub browser sign-in sidecar; the Rust SDK is 2.x preview only and needs OpenSSL to build on Windows |
| Sign-in | Device flow implemented by the backend with the project's own OAuth App | Never reuse the VS Code / Copilot CLI client IDs (impersonating official clients violates GitHub's terms) |
| OAuth App | Client ID `Ov23liny1IZZq64PF6RM` (public, device flow enabled, no secret), overridable via `AIDBQUERY_GITHUB_CLIENT_ID` | Device flow needs no client secret |
| Model loop | The SDK runs the agent loop; its only tool, `query_database`, calls back into the backend | The SDK is not OpenAI-compatible; SQL validation, budgets, de-duplication and events stay in the backend |

## 3. Architecture

```
frontend ──HTTP──▶ Rust backend ──spawn + NDJSON(stdio)──▶ node bridge.mjs ──▶ Copilot SDK (in-process runtime) ──▶ GitHub Copilot
                        ▲                                        │
                        └──────── tool_call / tool_result ───────┘   (query_database runs read-only SQL in the backend)
```

- One sidecar process per request; it exits when done. When the backend disconnects (e.g. the user stops a query) stdin closes and the sidecar aborts the session.
- The SDK runs in `empty` mode: no built-in tools (shell, file I/O, …), no custom instructions or config discovery; agent sessions allow only `query_database`; every permission request is denied.
- Runtime state lives in `<DATA_DIR>/copilot`, isolated from the user's `~/.copilot`; sessions are deleted after each request.
- SDK auth uses `github: { token, useLoggedInUser: false }`, so local gh / Copilot CLI logins and `GH_TOKEN`-style variables are never used.

### 3.1 Sidecar protocol

- stdin line 1: `{"cmd": "models" | "complete" | "agent", "token", "home", "model", "system", "prompt", "tool", "max_turns", "timeout_s"}`
- later stdin lines: `{"cmd": "tool_result", "call_id", "result"}` or `{"cmd": "abort"}`
- stdout: `{"event": "models" | "delta" | "tool_call" | "done" | "error", ...}`; stderr is for logs only.
- Error codes such as `LOGIN_REQUIRED`, `AUTHENTICATION`, `AUTHORIZATION`, `POLICY`, `QUOTA`, `RATE_LIMIT`, `TIMEOUT`, `NODE_TOO_OLD`, `SIDECAR_MISSING` become actionable messages in the backend.

## 4. Sign-in and storage

1. `POST /api/v1/github-copilot/login` requests a device code and returns `login_id`, `user_code`, `verification_uri`; the backend polls GitHub in the background at `interval` (handling `slow_down`, expiry and denial).
2. The dialog shows the code with "Copy code and open GitHub" and polls `GET /api/v1/github-copilot/login/{login_id}` every 2 s: `pending` → `loading_models` → `ready` / `failed`.
3. After authorization the backend reads the GitHub login and loads the models through the sidecar; the status endpoint **never returns the token**.
4. Saving a config sends `copilot_login_id`; the backend encrypts the token into `llm_configs.api_key` (existing encryption) and stores the login in the new column `github_login`. A login is consumed once a config is saved with it (single use); unsaved logins live in memory only and are dropped after 30 minutes; closing the dialog calls `DELETE …/login/{login_id}` to stop polling.
5. Saved configs: `GET /llm-configs/{id}/github-copilot/models` refreshes models; `POST /llm-configs/{id}/github-copilot/logout` clears token and login; "Sign in again" on the card updates the config with a new `copilot_login_id`.
6. `GET /api/v1/github-copilot/info` reports whether the sidecar exists; the frontend shows the provider only when available (also hidden when an older backend answers 404).
7. The OAuth scope is `read:user`. **Token refresh**: when GitHub returns `expires_in` / `refresh_token` (token expiration enabled on the app, or mandatory for apps registered from 2027-01-05: 8 h access tokens, refresh tokens expire after 6 months unused), the refresh token is encrypted into `github_refresh_token` and the expiry stored in `github_token_expires_at`. Before each use the remaining lifetime is checked (at least 10 minutes for short calls, the whole time budget for AI queries); if too short, the token is refreshed (device-flow tokens need no client secret). A refresh rotates the pair, so refreshes are serialised globally and re-read the row under the lock, preventing concurrent requests from invalidating each other. A rejected refresh token (`bad_refresh_token`) signs the config out and asks the user to sign in again; on a network failure a still-valid token keeps being used. Tokens without `expires_in` never expire and are used as-is.

## 5. Model list

Each model reports `id`, `name`, `vendor`, `multiplier`, `policy_state`, `supports_tools`, `max_context_tokens`, …. The picker groups by vendor, is searchable, shows the billing multiplier when the account reports one, and disables models whose `policy_state` is not `enabled` or that lack tool calling. After sign-in the first usable model is selected and an empty name becomes `GitHub Copilot (<login>)`. Copilot ignores temperature / max tokens, so the form hides them.

## 6. AI query behaviour

- System prompt, schema, skills and language rules match the existing loop, plus a note on the SQL and time budgets.
- SDK `maxToolTurns` = "max tool-call rounds"; every `query_database` call goes through `run_query_tool`: database check, SQL budget, duplicate skipping, read-only validation, execution and truncation, and the `sql` / `result` / `error` SSE events.
- Once the SQL or time budget is used up, tools stop executing and return a wrap-up instruction; at 85% usage a convergence notice is appended to the tool result; 90 s past the time budget the sidecar is aborted with an error.
- Model output deltas stream as `think` events; the answer is the last assistant message without tool requests.
- History: each query opens a fresh Copilot session and earlier **plain-text** user/assistant turns are rendered into the prompt; saved history is plain text only, so switching providers mid-conversation keeps working.
- `LLM Time` counts model time only, excluding schema loading and SQL execution.
- Connection test, prompt enhancement and single-shot NL→SQL go through `send_chat` as a tool-less single turn that returns an OpenAI-shaped response, so callers are unchanged.

## 7. Packaging and runtime environment

- Distribution: `@microsoft/copilot-sdk@2.0.16` is an **optionalDependency** of the main `aidbquery` package, installed by npm from the official registry (with its win32-x64 runtime, about 245 MB unpacked). `desktop/scripts/pack.js` copies `bridge.mjs` into the main package's `vendor/copilot/`, and the launcher passes its path to the backend via `AIDBQUERY_COPILOT_SIDECAR`; Node resolves the SDK from `vendor/copilot` up to the main package's `node_modules`. It is not bundled into `aidbquery-runtime-win32-x64`: npm limits package size, and the first 0.4.0 publish of a 228 MB runtime package was rejected (413), so the runtime package stays as before. If the SDK fails to install the app still works, only Copilot is unavailable (the bridge returns `SIDECAR_MISSING`), and the installer warns.
- The SDK needs Node.js `^20.19.0 || >=22.12.0`. Installer: below Node 18 it installs the portable Node and prepends it to PATH as before; with Node ≥ 18 that is too old for Copilot it downloads a private portable Node and sets the user variable `AIDBQUERY_NODE`, **leaving PATH unchanged**.
- `adq doctor` reports GitHub Copilot availability (missing files or old Node are informational, not failures).
- In Electron, `window.open` / new-window links open in the system browser so the user's GitHub and enterprise SSO sessions are reused.

## 8. Limitations

- Every user needs an active Copilot subscription; requests count against that account's Copilot quota. Enterprise orgs may require admin approval of the OAuth App or disable the Copilot SDK / some models by policy.
- Starting the sidecar takes about 5–10 s per request (the first load of the runtime is slower).
- The Docker / Python backend does not support this provider.

## 9. Acceptance

1. Rust `cargo test`; frontend `npm run build`; sidecar: an invalid token returns `LOGIN_REQUIRED`, a missing token a clear error.
2. Device login: closing the dialog deletes the login; denial and expiry show their messages; the status endpoint contains no token.
3. An enterprise account lists models grouped by vendor; after saving, the card shows the account and "Test" succeeds.
4. AI query: tool calls produce SQL and result events and an answer; follow-ups use the previous turn; stopping a query terminates the sidecar.
5. After sign-out, queries ask the user to sign in again; switching a config between OpenAI / GenAI Hub and Copilot clears the other provider's fields, the refresh token and the login cache.
6. Token refresh: tokens close to expiry are refreshed and the new pair is persisted (refresh token encrypted); concurrent requests refresh once; a rejected refresh token signs the config out; non-expiring tokens never trigger a refresh.
7. The main tarball contains `vendor/copilot/bridge.mjs` and declares the SDK optional dependency; after a global install the SDK resolves from the bridge; `adq doctor` reports Copilot availability; on Node 18–20.18 the installer leaves PATH unchanged and points `AIDBQUERY_NODE` at the private Node.
