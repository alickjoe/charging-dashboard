# GenAI Hub 429 (quota exceeded) handling — Spec

> 中文版: [genaihub-quota-429.zh.md](./genaihub-quota-429.zh.md)
>
> Status: draft, pending review · Branch: `fix/genaihub-429-quota` (from `main`) · Scope: Rust backend (`backend-rs`) + frontend. The Python backend is not changed.

## 1. Background and problem

An AI query with a GenAI Hub model fails partway through:

```text
LLM API 错误 (429): Token limit is exceeded. Try again in 33 seconds.
```

The backend log shows only `stage=llm_api status=429`. The query stops at the first 429. Nothing is retried, and the user sees only the raw gateway text.

## 2. GenAI Hub AI Gateway v2 quota model

Source: the Confluence page "GenAI Hub AI Gateway v2" and its 9 child pages, mainly "Reliability, Quotas, Usage, and Traceability".

### 2.1 Tiers

| Tier | RPM (requests/min) | TPM (tokens/min) | Tokens/month |
| --- | --- | --- | --- |
| DEFAULT | 100 | 25,000 | 5M |
| TIER_1 | 200 | 50,000 | 10M |
| TIER_2 | 300 | 100,000 | 50M |
| TIER_3 | 500 | 200,000 | 100M |
| TIER_4 | 500 | 200,000 | 500M |
| TIER_5 | 500 | 200,000 | 1B |

- RPM, TPM and the monthly limit are independent. **Whichever is hit first** returns 429.
- Quota is counted per identity. This app logs in as the user's own Entra account (Direct User), so it is counted **per user**. Every config that uses the same account (same environment and username) shares one quota.
- The gateway already retries eligible throttling internally, up to 3 times across Sweden Central and East US 2. A 429 that still reaches us means the consumer's quota is exhausted, or upstream capacity is short.
- Guidance for consumers:
  - handle 429 and temporary 5xx;
  - honour returned reset or remaining-limit information;
  - use **bounded** retries, never immediate or unbounded ones;
  - reduce concurrency;
  - give a controlled user experience;
  - request a quota review if demand stays high;
  - never retry 401/403;
  - capture request IDs.

### 2.2 Why the agent hits it easily

- Every agent round re-sends the system prompt (full schema text), the history window and the earlier tool results (up to `max_result_rows` rows each).
- One request is commonly 5k–20k tokens. A query that runs 3–6 rounds within a minute can therefore exceed the DEFAULT tier's 25k TPM, and even TIER_1's 50k.
- The 429 is not a code defect. It is a quota limit the client must adapt to.

## 3. Requester decisions

| Question | Decision |
| --- | --- |
| Current tier | Unknown → the config exposes a tier choice, defaulting to the most conservative one (§4.2) |
| Automatic wait-and-retry on 429 | **Yes, on by default** |
| Retries per LLM call | **3** |
| Total wait per query | **60 s** |
| Client-side proactive throttling by tier | **Yes** |
| Reduce tokens per round | **Yes** |
| Apply retry to OpenAI-compatible providers | **No**, GenAI Hub only |
| Which backend to change | **Rust only** (Python stays as it is) |

**Principle:** all new behaviour in §4.1–§4.6 applies only to configs with `provider = genaihub`. The behaviour of `openai_compatible` configs stays byte-for-byte unchanged. The one exception is §4.7, which keeps the context after an interruption for all providers; the requester asked for it to be merged into this spec.

## 4. Design

### 4.1 Automatic wait-and-retry on 429 (`llm_client::send_chat`)

**Scope.** GenAI Hub only, and only status 429. Do not retry 5xx. Retrying them is out of scope, because the gateway already retries regionally.

**Wait time.** Take the first available value, in this order:

1. The `retry-after-ms` header, in milliseconds.
2. The `Retry-After` header, as seconds or an HTTP date.
3. `x-ratelimit-reset-tokens` / `x-ratelimit-reset-requests`, for example `33s`, `1m2s` or `500ms`. Use the larger of the two.
4. The response body's `error.message` matching `try again in (\d+(\.\d+)?) seconds?` (case-insensitive).
5. Fallback exponential backoff: 5 s, 10 s, 20 s.

Add a random jitter of 0–1 s on top. Clamp the result to [1 s, 60 s].

**Limits.**
- Retry each LLM call at most **3** times.
- Track the total wait for the whole query, at most **60 s**.
- If the next required wait exceeds the remaining budget, **do not wait**. Fail immediately with a friendly error (§4.5).
- If the request's monthly quota is exhausted, the gateway message indicates monthly or quota exhaustion, or the wait is longer than 60 s. In any of these cases, do not retry and go straight to the friendly error.

**Interface.**
- `send_chat` gets an optional retry context: remaining budget, plus a callback or channel for waits.
- Before each wait it reports `{attempt, max_attempts, wait_sec, reason}` so the agent can push an SSE event.
- The retry happens **before** the stream body is consumed, so no partial output is ever mixed in.

**Waiting and cancellation.**
- The wait uses `tokio::time::sleep`. When the client disconnects, the SSE stream is dropped and the wait is cancelled with it.
- The wait counts towards `max_query_seconds`. This does not change the meaning of the existing budget.

**Logging.**
- On every 429, log at warn level: `stage=llm_429 attempt=… wait_ms=… source=header|body|backoff`.
- Also log the request ID: the first available of `x-request-id`, `apim-request-id`, `x-ms-request-id`, `x-correlation-id`.
- Log all `x-ratelimit-remaining-*` values that are present.
- Never log the token or the request body.

**Other callers.**
- The GenAI Hub connection test and the prompt-enhance calls in `llm_service` use the same retry. They have no SSE progress, and their total wait is also capped at 60 s.
- The skills route `routes/skills.rs` does the same.

### 4.2 Client-side proactive throttling (pacing)

**New field.** Add `genaihub_tier TEXT` to `llm_configs`, migrated with `ALTER TABLE … ADD COLUMN`. Allowed values: `DEFAULT`, `TIER_1` to `TIER_5`, `OFF`.
- New and existing GenAI Hub configs default to **`DEFAULT`**, the most conservative tier, because the user does not know their tier.
- `OFF` turns pacing off and keeps only the 429 retry.
- The column is ignored for `openai_compatible`.

**Limiter.**
- An in-memory, process-wide limiter keyed by quota identity `(genaihub_env, aad_username)`, matching the gateway's per-user counting.
- It keeps two 60-second sliding windows: requests and estimated tokens.
- The thresholds are **90%** of the tier's RPM and TPM, to leave room for other clients using the same account.

**Admission.** Before sending a request, estimate its tokens as follows:
- Prompt: CJK characters count as 1 token each. Other characters are counted as `ceil(chars / 4)`. Add a fixed allowance for the tool definition.
- Completion reservation: `min(max_tokens, 1024)`.
- When the stream ends, correct the record using the response's `usage` field if present, otherwise the actual number of output characters.

If adding the request would exceed the window, wait until the oldest records expire, then send.

**Special cases.**
- If a single request's estimate exceeds the whole window's threshold (a very large schema, for example), wait until the window is empty and then send it anyway. This avoids deadlock.
- Pacing waits share the same **60 s** budget with the 429 waits in §4.1. If the budget would be exceeded, send immediately and let the gateway decide; a 429 at that point still follows §4.1.
- The monthly quota is not pre-checked locally, because we cannot know how much other clients have used.

Each pacing wait also pushes an SSE progress event (§4.4).

### 4.3 Reducing tokens per round (GenAI Hub only)

This changes only the `request_messages` sent to the model. The persisted `messages` and the conversation history stay unchanged.

**Compress older tool results.**
- The 2 most recent `role=tool` messages keep their full content.
- Earlier `role=tool` messages longer than 2,000 characters are cut to the first 2,000 characters. The marker `…[truncated N chars; the SQL is listed in the run ledger, re-run it if the detail is needed]` is appended.
- The run context (ledger) still lists every SQL statement already executed, so the model does not lose track.

The schema text and the history window size (`max_history_messages`) are not changed. Their existing setting meanings stay the same.

Log `stage=token_trim tool_msgs=… saved_chars=…`.

### 4.4 SSE progress event (frontend)

Add a new event type, `status`:

```json
{"kind": "rate_limit_wait", "wait_sec": 33, "attempt": 1, "max_attempts": 3, "reason": "429|pacing"}
```

**Frontend handling.**
- `queryStreamManager.ts` handles `status`.
- The answer area shows a temporary notice:
  - for 429: "GenAI Hub quota limit reached, retrying in N s (attempt 1/3)…";
  - for pacing: "Pacing requests by quota tier, waiting N s…".
- The notice counts down every second. It disappears when the next round starts or the query ends.
- It is **not** persisted into the conversation or message blocks.

**Compatibility.** Older frontends ignore unknown events, as the current `switch` has no `default` branch that raises. Older backends never send this event.

### 4.5 Friendly error message

When retries or the wait budget are exhausted, or a non-retryable 429 occurs, `error_detail` returns the following for a GenAI Hub 429:

> GenAI Hub quota limit reached (429; current config tier: DEFAULT, 25,000 tokens/min). Tried N times, waited M s in total. Suggestions: try again later; narrow the selected databases or tables to reduce schema size; check your tier in Backstage and request a higher one or a quota review. Gateway message: <raw message> (request-id: …)

When the message indicates the monthly quota is exhausted, say that waiting will not help.

### 4.6 Configuration UI (`LLMConfigPage.tsx`)

When the provider is GenAI Hub, add a **Quota tier** Select. Each option is labelled with its RPM and TPM, plus "Off (retry only)". The default is `DEFAULT`.

The help text explains that the tier can be found in Backstage, that a too-low choice only slows queries, and that a too-high choice can cause 429s.

Add bilingual i18n keys.

The create, update and read endpoints (`routes/llm.rs`) accept and return `genaihub_tier`, validated against the allowed values. An invalid value returns 422. This is consistent with the existing `genaihub_env` validation.

### 4.7 Keep the conversation context after an interruption (all providers)

**Symptom.** After a query stopped on a 429, the user sent "continue from where it stopped". The model answered that it had no earlier question or results.

**Root cause.** This is not related to the Rust rewrite. The Python backend behaves identically, and the behaviour has existed since conversation history was introduced in 2026-06.

- Each request takes only the `raw_messages` of the conversation's **latest** row as LLM history (`get_latest_raw_messages`).
- On an LLM API error (non-200) or a GenAI Hub auth failure, the agent's `done` event carries no `conversation_messages`. The route therefore stores `raw_messages = "[]"`.
- Partial saves after a client disconnect or internal error also store `"[]"`.
- As a result, the next question loses **all** earlier context, not only the interrupted round. The database confirms this: conversation 39, row 234 has `raw_messages = []`.
- Other interruptions already keep the context: stream timeout, budget exhausted, round limit, truncated output.

**Fix.**

1. **LLM API error and auth failure** (`agent/mod.rs`): the `done` event includes `conversation_messages` (`conversation_json(&messages, max_history_messages)`) and `llm_time_ms`, the same as the other early-exit paths.
   - The error happens between rounds, before any assistant output of that round is appended. Every assistant `tool_calls` message is therefore already paired with its tool results, so the history is safe to persist.
   - The error block gets the suffix "you can keep asking to continue the analysis".
2. **Partial save** (`routes/nl_query.rs`, client disconnect or internal error): instead of `"[]"`, store the history loaded at the start of the request (`history_messages`) plus this round's question as `{"role":"user","content":question}`.
   - Half-finished tool-call sequences from the interrupted round are still never persisted.
   - Earlier turns and the question stay available.
3. Both fixes apply to **all providers**. They change only what is persisted after a failure; successful queries are unaffected.



| File | Change |
| --- | --- |
| `backend-rs/src/services/llm_client.rs` | 429 retry, wait-time parsing, request ID and ratelimit logging, friendly `error_detail` |
| `backend-rs/src/services/genaihub/rate_limiter.rs` (new) | Tier table, sliding-window limiter, token estimation |
| `backend-rs/src/services/agent/mod.rs` / `helpers.rs` | Retry context and SSE `status`; tool-result compression in `request_messages`; usage correction |
| `backend-rs/src/services/llm_service.rs`, `routes/skills.rs` | Use the retry (no progress events) |
| `backend-rs/src/store/{ddl.rs,mod.rs}`, `routes/llm.rs` | `genaihub_tier` column, migration, read/write and validation |
| `frontend/src/services/queryStreamManager.ts` + answer area component | Handle and show the `status` event |
| `frontend/src/pages/LLMConfigPage.tsx`, `frontend/src/i18n/locales/{zh,en}.json` | Tier Select and copy |
| `backend-rs/src/services/agent/mod.rs`, `backend-rs/src/routes/nl_query.rs` | §4.7: keep the context after LLM API errors, auth failures and partial saves |

The Python backend and the existing settings are unchanged. `openai_compatible` behaviour is unchanged, except for the §4.7 context-keeping after failures.

## 6. Testing

**Rust unit tests:**
- Wait-time parsing covers `Retry-After` (seconds and date), `retry-after-ms`, `x-ratelimit-reset-*` (`1m2s` / `500ms`), body text and the fallback.
- Clamping and jitter bounds.
- Retry logic, against a local mock server:
  - 429 → 429 → 200 succeeds;
  - 4 consecutive 429s fail after 3 retries;
  - a wait exceeding the budget fails at once;
  - `openai_compatible` is not retried.
- Limiter:
  - the window is exceeded and the request waits;
  - an oversized single request does not deadlock;
  - the limiter is shared by identity;
  - `OFF` does not throttle.
- Tool-result compression:
  - only older results are truncated;
  - persisted messages are untouched.
- Migration: an old database gains the column and defaults to `DEFAULT`.
- Context keeping:
  - after a mocked LLM 500 or 429 that is no longer retried, `done` contains `conversation_messages`, and the next request's history includes the earlier turns and the question;
  - a partial save stores the previous history plus the question, never `[]`.

**Regression and manual checks:**
- `cargo test` and `npm run build` pass.
- Manual check on QA with config "GenAI QA":
  1. Set the tier to DEFAULT and run a multi-round query. A countdown notice appears and the query finishes.
  2. With the tier OFF, a real 429 is retried automatically and the query finishes, or a friendly error appears.
  3. Confirm that the backend log contains the request ID and the rate-limit headers.

## 7. Acceptance criteria

1. A GenAI Hub query that hits a 429 is retried automatically, up to 3 times per call, with at most 60 s of total waiting per query. The UI shows a countdown and the query continues.
2. When retries are impossible or exhausted, a friendly message appears containing the tier, the suggestions and the request ID.
3. With tier pacing on, typical multi-round queries rarely reach the gateway's 429.
4. Request token volume drops when earlier tool results are long, while answer quality shows no obvious regression.
5. `openai_compatible` configs and the Python backend behave exactly as before, apart from §4.7.
6. After a query is interrupted by an LLM error, auth failure or disconnect, asking "continue" keeps the earlier context. The model knows the original question and the steps already completed.

## 8. Open items

- The actual 429 response headers have not been captured. The parser therefore supports several sources, and the real headers will be confirmed during implementation from the logs.
- Whether `stream_options.include_usage` is accepted by every `gaih-*` / on-prem model is unverified. For now usage is only read when it happens to be returned. Turning it on actively would need a separate verification.
