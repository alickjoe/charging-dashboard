# WSS Tunnel (Corporate Network Mode) Connection Timeout Improvements — Spec

> Scope: Rust backend `backend-rs` (the Python backend is unchanged). Chinese version: [wss-tunnel-timeout.zh.md](./wss-tunnel-timeout.zh.md).

## 1. Background and problem

The user reported that a database configured with Corporate Network Mode (WSS Tunnel) (`vm dump` → `wss://sanidb.aznewtech.site:443/pgwss`) could not connect.

Findings (12-09):

- **Not a regression from 0.2.1**: between `npm-v0.2.0..npm-v0.2.1` there are no changes in `tunnel.rs`, `pg/`, the connection routes/services or the packaging scripts.
- **The tunnel itself works**: the WSS handshake returns 101 and a PG `SSLRequest` sent through the tunnel gets a reply. Testing `vm dump` on the user's running backend returned "connected", but took **15.8 s**.
- **Root cause: the timeout budget is too tight.** Pool creation must finish within `CONNECTION_TIMEOUT = 10s`, while a tunnelled connection has to do, in sequence:
  1. a tunnel probe (one WSS handshake; 1–4 s measured today);
  2. connection #1: another WSS handshake plus PG startup/SCRAM auth through the tunnel (Hong Kong VM, several round trips, ~3 s);
  3. the remaining `pool_min - 1` warm-up connections (in parallel, each with its own WSS handshake and auth).

  A slightly slow network exceeds 10 s. Logs: pool creation timed out at startup at 05:32 UTC; three "Test connection" clicks in the edit dialog at 05:36–05:38 were each cut off at exactly 10 s. Yesterday the same connection was ready in 4 s, so this is intermittent failure caused by latency variance. The old Python backend has the same logic (also 10 s); the Rust port copied it.
- **Behaviours that amplify the problem** (same as Python):
  - once pool creation fails at startup, the connection stays "unavailable" for the whole run (AI queries report "所选数据库均不可用") until the connection is edited and saved or the app is restarted;
  - clicking "Test" in the connection list, even when it succeeds, only builds a temporary pool and closes it; it does not register the pool;
  - startup waits for all pools, so a slow tunnel delays app startup;
  - the timeout message always says "could not connect within 10 seconds" and does not tell whether the tunnel handshake or DB auth was slow.

## 2. Goals

1. Tunnelled connections build their pool reliably under normal network variance.
2. One failure no longer makes the connection unusable for the whole run: reconnect automatically on use.
3. A slow tunnel does not delay app startup.
4. Failures say which step stalled and how long was waited.
5. Direct (non-tunnel) connections behave exactly as today.

## 3. Design

### 3.1 Longer timeout for tunnelled connections

- Add `TUNNEL_CONNECTION_TIMEOUT = 30s` for connections with `tunnel_mode=1` (startup, rebuild, test, on-demand reconnect). Direct connections keep `CONNECTION_TIMEOUT = 10s`.
- The budget covers "tunnel probe + pool creation" as a whole; the test path (`test_temp_connection`) also switches to whole-operation timing (today the probe is not counted in the 10 s).
- `WS_OPEN_TIMEOUT` (15 s per WSS handshake) is unchanged.

### 3.2 Warm up only one connection for tunnels

- For tunnelled pools the effective warm-up count is `min(pool_min, 1)`: pool creation succeeds once connection #1 is up; the rest are created on demand (`pool_max` unchanged).
- Each tunnelled connection needs its own WSS handshake, so this cuts pool creation from "probe + 2 handshakes/auths" to "probe + 1".
- Direct connections are unchanged and still warm up `pool_min`.

### 3.3 On-demand reconnect for unavailable connections

- Add `Pools::get_or_connect(name)`: return the pool if present; otherwise (startup failure or never built) load the connection config from SQLite, build the pool and register it.
  - Only one reconnect per connection runs at a time (single-flight, locked by name); concurrent callers await the same result.
  - After a failure, a **30 s** cool-down returns the last error immediately, so requests do not each block for 30 s.
- These call sites move from `get` / `is_available` to `get_or_connect`: AI query database selection (`agent/mod.rs`, `llm_service.rs`), data browsing (`db_explorer.rs`), custom queries (`custom_query.rs`) and connection tests (`connection_service.rs`).
- Connection-list status (`is_available`) does not trigger a reconnect, so opening the page never blocks.

### 3.4 A successful test registers the pool

- "Test" on a saved connection: if the pool is missing, build it via `get_or_connect` and register it; on success the connection is immediately usable for AI queries, with no edit/save or restart needed.
- "Test connection" for an unsaved form in the edit dialog (temporary `temp-test-*` tunnel) is unchanged except for using the 3.1 timeout.

### 3.5 Startup is not delayed by tunnels

- At startup, direct connections still build their pools synchronously (up to 10 s, as today); tunnelled connections build **in the background** and the server starts listening immediately.
- Until the background build finishes the connection shows as not connected; if used meanwhile, `get_or_connect` awaits the same in-flight build (single-flight) instead of starting another.

### 3.6 Clearer errors and logs

- Timeout messages distinguish the stage and state the actual budget:
  - tunnel handshake: keep "隧道连接失败: 无法在 15 秒内建立 WSS 隧道（…）";
  - pool/auth stage: "连接超时：经 WSS 隧道在 30 秒内未能完成数据库连接（隧道已建立，可能是网络较慢或数据库无响应），请稍后重试" (Connection timed out: the database connection over the WSS tunnel did not complete within 30 s — the tunnel is up; the network may be slow or the DB unresponsive; please retry);
  - direct connections keep "连接超时：无法在 10 秒内连接到数据库，请检查网络或主机地址".
- Pool logs include duration: `Pool created: vm dump -> … (tunnel, 6.4s)`; timeout logs include the stage and budget.
- On-demand reconnect success/failure logs one INFO/WARN line each.

## 4. Changes

| File | Change |
|---|---|
| `backend-rs/src/pg/mod.rs` | `TUNNEL_CONNECTION_TIMEOUT`; budget by connection type; tunnel warm-up ≤1; `get_or_connect` (single-flight + 30 s failure cool-down); background tunnel pools at startup; durations in logs |
| `backend-rs/src/tunnel.rs` | Distinguish "handshake timeout" from other errors for staged messages |
| `backend-rs/src/services/connection_service.rs` | Saved-connection test uses `get_or_connect` and registers; temp test timed as a whole; staged timeout text |
| `backend-rs/src/services/agent/mod.rs`, `llm_service.rs`, `db_explorer.rs`, `routes/custom_query.rs` | Use `get_or_connect` |
| `backend-rs/src/main.rs` | Startup split: direct synchronous, tunnels in background |

No frontend changes (error text comes from the backend).

## 5. Tests

- Unit/integration tests with a locally simulated slow WSS tunnel (a WebSocket server forwarding to a local PG with injected delay):
  - a tunnel pool build taking 12 s total: times out with the old logic, succeeds with the new one;
  - tunnelled pools warm up only one connection;
  - after a startup failure, the first use reconnects and registers the pool; 3 concurrent requests trigger only one build;
  - no rebuild during the failure cool-down;
  - direct connections keep the 10 s budget and `pool_min` warm-up.
- Manual: the user's `vm dump` connection — startup, test, AI query.

## 6. Acceptance criteria

1. With a slow tunnel (pool build 10–30 s), startup, test and AI queries all connect.
2. After a failed tunnel pool build at startup, the next use recovers automatically without restart or edit/save.
3. After a successful "Test", the connection is immediately usable for AI queries.
4. App startup no longer waits on tunnelled connections.
5. Direct connections keep today's behaviour, timeouts and messages.

## 7. Open questions

1. Is a 30 s tunnel timeout right (options: 20 / 30 / 60 s)?
2. Is a 30 s failure cool-down right?
3. Is warming up only one tunnelled connection acceptable (a second concurrent query pays one extra handshake)?
