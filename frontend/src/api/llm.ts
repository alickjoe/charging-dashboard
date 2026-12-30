import api from './client';
import type {
  CopilotLoginStart,
  CopilotLoginStatus,
  CopilotModel,
  GenaihubAuthMode,
  GenaihubEnvironment,
  GenaihubEnvKey,
  GenaihubLoginResult,
  GenaihubModel,
  GenaihubStatus,
  LLMConfig,
  LLMConfigFormData,
  NLQueryRequest,
  NLQueryResponse,
  SSEEvent,
} from '../types';

export async function fetchLLMConfigs(): Promise<LLMConfig[]> {
  const { data } = await api.get<LLMConfig[]>('/llm-configs');
  return data;
}

export async function createLLMConfig(req: LLMConfigFormData): Promise<LLMConfig> {
  const { data } = await api.post<LLMConfig>('/llm-configs', req);
  return data;
}

export async function updateLLMConfig(id: number, req: Partial<LLMConfigFormData>): Promise<LLMConfig> {
  const { data } = await api.put<LLMConfig>(`/llm-configs/${id}`, req);
  return data;
}

export async function deleteLLMConfig(id: number): Promise<void> {
  await api.delete(`/llm-configs/${id}`);
}

export async function testLLMConfig(id: number): Promise<{ status: string; message: string; latency_ms: number }> {
  // GenAI Hub may need a token refresh before the request; allow more time.
  const { data } = await api.post(`/llm-configs/${id}/test`, undefined, { timeout: 90000 });
  return data;
}

// ─── Volvo GenAI Hub (Entra ID) ────────────────────────────────────

export async function fetchGenaihubEnvironments(): Promise<GenaihubEnvironment[]> {
  const { data } = await api.get<GenaihubEnvironment[]>('/genaihub/environments');
  return data;
}

export interface GenaihubLoginRequest {
  env: GenaihubEnvKey;
  auth_mode: GenaihubAuthMode;
  username?: string;
  password?: string;
  totp_secret?: string;
  /** Saved config used to fill blank credentials (edit form). */
  config_id?: number;
}

/** Explicit sign-in; the headless-browser mode can take up to ~3 minutes. */
export async function genaihubLogin(req: GenaihubLoginRequest): Promise<GenaihubLoginResult> {
  const { data } = await api.post<GenaihubLoginResult>('/genaihub/login', req, { timeout: 240000 });
  return data;
}

export async function fetchGenaihubStatus(configId: number): Promise<GenaihubStatus> {
  const { data } = await api.get<GenaihubStatus>(`/llm-configs/${configId}/genaihub/status`);
  return data;
}

export async function fetchGenaihubModels(configId: number): Promise<GenaihubModel[]> {
  const { data } = await api.get<GenaihubModel[]>(`/llm-configs/${configId}/genaihub/models`, { timeout: 60000 });
  return data;
}

export async function genaihubLogout(configId: number): Promise<void> {
  await api.post(`/llm-configs/${configId}/genaihub/logout`);
}

// ─── GitHub Copilot (GitHub device flow + Copilot SDK) ─────────────

/** `available: false` (or a 404 from an older backend) hides the provider. */
export async function fetchCopilotInfo(): Promise<{ available: boolean }> {
  try {
    const { data } = await api.get<{ available: boolean }>('/github-copilot/info');
    return data;
  } catch {
    return { available: false };
  }
}

export async function startCopilotLogin(): Promise<CopilotLoginStart> {
  const { data } = await api.post<CopilotLoginStart>('/github-copilot/login');
  return data;
}

export async function fetchCopilotLoginStatus(loginId: string): Promise<CopilotLoginStatus> {
  const { data } = await api.get<CopilotLoginStatus>(`/github-copilot/login/${loginId}`);
  return data;
}

export async function cancelCopilotLogin(loginId: string): Promise<void> {
  await api.delete(`/github-copilot/login/${loginId}`);
}

export async function fetchCopilotModels(configId: number): Promise<CopilotModel[]> {
  const { data } = await api.get<CopilotModel[]>(`/llm-configs/${configId}/github-copilot/models`, { timeout: 120000 });
  return data;
}

export async function copilotLogout(configId: number): Promise<void> {
  await api.post(`/llm-configs/${configId}/github-copilot/logout`);
}

/** Error text from an axios error; GenAI Hub auth errors carry `{code, message}`. */
export function apiErrorMessage(err: any, fallback: string): string {
  const detail = err?.response?.data?.detail;
  if (detail && typeof detail === 'object' && 'message' in detail) {
    return detail.code ? `[${detail.code}] ${detail.message}` : String(detail.message);
  }
  if (Array.isArray(detail)) {
    return detail.map((d: any) => d?.msg ?? String(d)).join('; ');
  }
  return detail || err?.message || fallback;
}

export async function executeNLQuery(req: NLQueryRequest): Promise<NLQueryResponse> {
  const { data } = await api.post<NLQueryResponse>('/nl-query', req, { timeout: 120000 });
  return data;
}

/**
 * Execute NL query with SSE streaming (Agent mode).
 * Returns an abort function to cancel the stream.
 *
 * Robustness rules:
 * - If the stream ends BEFORE a `done` event arrives (proxy timeout, backend
 *   restart, network drop), this is reported via onError instead of failing
 *   silently.
 * - An inactivity watchdog aborts the request when no bytes arrive for
 *   INACTIVITY_TIMEOUT_MS, so a dead connection cannot hang the UI forever.
 */
export function executeNLQueryStream(
  req: NLQueryRequest,
  onEvent: (event: SSEEvent) => void,
  onError: (error: string) => void,
  onDone: () => void,
): AbortController {
  const controller = new AbortController();

  const INACTIVITY_TIMEOUT_MS = 240_000; // server gaps stay under ~120s (httpx read timeout + SQL timeout)

  const isElectron = typeof window !== 'undefined' && window.__ELECTRON__ === true;
  const url = isElectron
    ? 'http://localhost:8000/api/v1/nl-query-stream'
    : '/api/v1/nl-query-stream';

  let sawDone = false;
  let watchdogTimer: ReturnType<typeof setTimeout> | null = null;
  let reportedError = false;

  const reportError = (msg: string) => {
    if (reportedError) return;
    reportedError = true;
    onError(msg);
  };

  const clearWatchdog = () => {
    if (watchdogTimer) {
      clearTimeout(watchdogTimer);
      watchdogTimer = null;
    }
  };

  const resetWatchdog = () => {
    clearWatchdog();
    watchdogTimer = setTimeout(() => {
      controller.abort();
      reportError(
        `连接空闲超过 ${Math.round(INACTIVITY_TIMEOUT_MS / 1000)} 秒无数据，已中断，请重试` +
        ` (no data for ${Math.round(INACTIVITY_TIMEOUT_MS / 1000)}s, connection aborted)`,
      );
    }, INACTIVITY_TIMEOUT_MS);
  };

  fetch(url, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
    signal: controller.signal,
  })
    .then(async (response) => {
      if (!response.ok) {
        const text = await response.text();
        reportError(`HTTP ${response.status}: ${text}`);
        onDone();
        return;
      }

      const reader = response.body?.getReader();
      if (!reader) {
        reportError('Unable to read response stream');
        onDone();
        return;
      }

      const decoder = new TextDecoder();
      let buffer = '';
      resetWatchdog();

      while (true) {
        const { done, value } = await reader.read();
        resetWatchdog(); // any bytes from the server prove the connection is alive
        if (done) break;

        buffer += decoder.decode(value, { stream: true });

        // Parse complete SSE events from buffer
        const lines = buffer.split('\n\n');
        buffer = lines.pop() || '';  // Keep incomplete last chunk

        for (const block of lines) {
          for (const line of block.split('\n')) {
            if (line.startsWith('data: ')) {
              try {
                const event: SSEEvent = JSON.parse(line.slice(6));
                onEvent(event);
                if (event.type === 'done') {
                  sawDone = true;
                  clearWatchdog();
                  reader.cancel();
                  onDone();
                  return;
                }
              } catch {
                // Skip malformed JSON
              }
            }
          }
        }
      }

      // Stream closed before the `done` event — the query did NOT finish.
      clearWatchdog();
      if (!sawDone) {
        reportError(
          '连接在查询完成前中断，未收到完成事件，结果可能不完整' +
          ' (connection closed before the query finished)',
        );
      }
      onDone();
    })
    .catch((err: Error) => {
      clearWatchdog();
      if (err.name !== 'AbortError') {
        reportError(err.message || 'Network error');
      }
      // Manual stop or watchdog abort: watchdog already reported its own error.
      onDone();
    });

  return controller;
}

// ─── AI 查询通用设置（全局，对所有模型 / 所有 AI 查询生效） ──────

/**
 * Effective + default values of the global AI-query settings.
 *
 * `max_tokens: null` means "no global override" — each model config's own
 * `max_tokens` is used instead.
 */
export interface AIQuerySettingsValues {
  max_rounds: number;
  /** Hard cap on executed SQL statements per query (10..3000). */
  max_tool_calls: number;
  /** Hard cap on total query wall-clock time in seconds (60..7200). */
  max_query_seconds: number;
  max_tokens: number | null;
  request_timeout_sec: number;
  max_result_rows: number;
  auto_continue_rounds: number;
  max_history_messages: number;
}

export interface AIQuerySettings {
  values: AIQuerySettingsValues;
  defaults: AIQuerySettingsValues;
}

/** Partial update: omitting a field keeps the stored value; `max_tokens: null` clears the override. */
export type AIQuerySettingsUpdate = Partial<AIQuerySettingsValues>;

export async function fetchAIQuerySettings(): Promise<AIQuerySettings> {
  const { data } = await api.get<AIQuerySettings>('/ai-query-settings');
  return data;
}

export async function updateAIQuerySettings(payload: AIQuerySettingsUpdate): Promise<AIQuerySettings> {
  const { data } = await api.put<AIQuerySettings>('/ai-query-settings', payload);
  return data;
}
