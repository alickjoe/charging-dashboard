// GitHub Copilot SDK bridge for the aidbquery Rust backend.
//
// One process per request. Protocol (stdio, UTF-8, NDJSON):
//   stdin line 1:  {"cmd": "models" | "complete" | "agent", "token", "home", ...}
//   stdin later:   {"cmd": "tool_result", "call_id", "result"} | {"cmd": "abort"}
//   stdout:        {"event": "models" | "delta" | "tool_call" | "done" | "error", ...}
//   stderr:        logs only
//
// The client runs in "empty" mode: no built-in tools, no instruction or config
// discovery. Agent sessions expose exactly one host tool whose calls are
// answered by the backend; every permission request is denied.

import { createInterface } from 'node:readline';
import { mkdirSync } from 'node:fs';

const APP = { applicationName: 'aidbquery' };
// Mirrors the SDK's engines field: ^20.19.0 || >=22.12.0.
const MIN_NODE = '20.19.0 / 22.12.0';
let sdk = null;
const STOP_TIMEOUT_MS = 10_000;

// The backend may stop reading (e.g. the user cancelled the query); keep
// running so the session is still aborted and deleted before exiting.
let stdoutClosed = false;
process.stdout.on('error', () => { stdoutClosed = true; });
const emit = (event) => {
  if (stdoutClosed) return;
  try {
    process.stdout.write(`${JSON.stringify(event)}\n`);
  } catch {
    stdoutClosed = true;
  }
};
const log = (msg) => process.stderr.write(`[copilot] ${msg}\n`);
process.stderr.on('error', () => undefined);

class BridgeError extends Error {
  constructor(code, message) {
    super(message);
    this.code = code;
  }
}

const pendingTools = new Map();
let abortRequested = null;
let onAbort = () => {};

function readRequests() {
  const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
  let first = null;
  const firstLine = new Promise((resolve) => { first = resolve; });
  let gotFirst = false;
  rl.on('line', (line) => {
    if (!line.trim()) return;
    let msg;
    try {
      msg = JSON.parse(line);
    } catch {
      log('ignoring malformed stdin line');
      return;
    }
    if (!gotFirst) {
      gotFirst = true;
      first(msg);
      return;
    }
    if (msg.cmd === 'tool_result') {
      const waiter = pendingTools.get(msg.call_id);
      if (waiter) {
        pendingTools.delete(msg.call_id);
        waiter.resolve(String(msg.result ?? ''));
      }
    } else if (msg.cmd === 'abort') {
      requestAbort('aborted');
    }
  });
  // The backend going away (or dropping the stream) closes stdin.
  rl.on('close', () => {
    if (!gotFirst) first(null);
    else requestAbort('aborted');
  });
  return firstLine;
}

function requestAbort(reason) {
  if (abortRequested) return;
  abortRequested = reason;
  for (const waiter of pendingTools.values()) waiter.reject(new BridgeError('ABORTED', 'aborted'));
  pendingTools.clear();
  onAbort();
}

function nodeSupported() {
  const [major, minor] = process.versions.node.split('.').map(Number);
  return (major === 20 && minor >= 19) || (major === 22 && minor >= 12) || major > 22;
}

async function newClient(req) {
  if (!req.token) throw new BridgeError('LOGIN_REQUIRED', 'GitHub token missing');
  if (!nodeSupported()) {
    throw new BridgeError('NODE_TOO_OLD', `Node.js ${process.versions.node} is too old; GitHub Copilot needs ${MIN_NODE}+`);
  }
  try {
    sdk ??= await import('@microsoft/copilot-sdk');
  } catch (err) {
    throw new BridgeError('SIDECAR_MISSING', `@microsoft/copilot-sdk is not installed (${err?.code || err?.message})`);
  }
  mkdirSync(req.home, { recursive: true });
  return new sdk.CopilotClient({
    mode: 'empty',
    runtime: sdk.RuntimeConnection.forDefault({ baseDirectory: req.home }),
    github: { token: req.token, useLoggedInUser: false },
    observability: { logLevel: 'error' },
    clientInfo: APP,
  });
}

async function stopClient(client) {
  const timer = new Promise((resolve) => setTimeout(resolve, STOP_TIMEOUT_MS, 'timeout'));
  const result = await Promise.race([client.stop().then(() => 'ok', () => 'error'), timer]);
  if (result !== 'ok') await client.forceStop().catch(() => undefined);
}

async function ensureAuthenticated(client) {
  const status = await client.getAuthStatus();
  if (!status?.isAuthenticated) {
    throw new BridgeError('LOGIN_REQUIRED', status?.statusMessage || 'GitHub Copilot sign-in required');
  }
  return status.login || '';
}

function compactModel(m) {
  const supports = m.capabilities?.supports ?? {};
  const limits = m.capabilities?.limits ?? {};
  return {
    id: m.id,
    name: m.name || m.id,
    vendor: m.vendor ?? null,
    category: m.modelPickerCategory ?? null,
    multiplier: m.billing?.multiplier ?? null,
    policy_state: m.policy?.state ?? null,
    supports_tools: supports.toolCalls !== false,
    supports_vision: supports.vision === true,
    max_context_tokens: limits.max_context_window_tokens ?? null,
    max_output_tokens: limits.max_output_tokens ?? null,
    reasoning_efforts: m.supportedReasoningEfforts ?? [],
  };
}

async function listModels(client) {
  const login = await ensureAuthenticated(client);
  const models = await client.listModels();
  emit({ event: 'models', login, models: models.filter((m) => m?.id).map(compactModel) });
}

const denyAll = () => ({ kind: 'user-not-available' });

function sessionOptions(req, tools, toolNames, streaming) {
  const options = {
    model: req.model,
    clientName: APP.applicationName,
    systemMessage: { mode: 'replace', content: req.system || '' },
    tools: { definitions: tools, availableTools: toolNames },
    permissions: { onRequest: denyAll },
    events: { streaming },
    execution: { maxToolTurns: Math.max(1, Number(req.max_turns) || 1) },
    workingDirectory: req.home,
  };
  if (req.reasoning_effort) options.inference = { reasoningEffort: req.reasoning_effort };
  return options;
}

function queryTool(spec) {
  return {
    name: spec.name,
    description: spec.description,
    parameters: spec.parameters,
    skipPermission: true,
    defer: 'never',
    handler: (args, invocation) => new Promise((resolve, reject) => {
      if (abortRequested) {
        reject(new BridgeError('ABORTED', 'aborted'));
        return;
      }
      const callId = invocation.toolCallId;
      pendingTools.set(callId, { resolve, reject });
      emit({ event: 'tool_call', call_id: callId, arguments: args ?? {} });
    }),
  };
}

async function runSession(client, req, agent) {
  const login = await ensureAuthenticated(client);
  const tools = agent ? [queryTool(req.tool)] : [];
  const names = tools.map((t) => t.name);
  const session = await client.createSession(sessionOptions(req, tools, names, agent));

  let answer = '';
  let failure = null;
  let usage = { input_tokens: 0, output_tokens: 0, model: req.model };
  let settle;
  const finished = new Promise((resolve) => { settle = resolve; });

  const off = session.on((event) => {
    const data = event.data ?? {};
    switch (event.type) {
      case 'assistant.message_delta':
        if (data.deltaContent) emit({ event: 'delta', content: data.deltaContent });
        break;
      case 'assistant.message':
        // Only a message without tool requests is a candidate final answer.
        if (!data.toolRequests?.length && data.content) answer = data.content;
        break;
      case 'assistant.usage':
        usage = {
          input_tokens: usage.input_tokens + (data.inputTokens ?? 0),
          output_tokens: usage.output_tokens + (data.outputTokens ?? 0),
          model: data.model || usage.model,
        };
        break;
      case 'session.error':
        failure = new BridgeError(
          (data.errorType || 'error').toUpperCase(),
          data.message || 'GitHub Copilot request failed',
        );
        failure.status = data.statusCode ?? null;
        settle();
        break;
      case 'session.idle':
        settle();
        break;
      default:
        break;
    }
  });

  onAbort = () => {
    session.abort().catch(() => undefined);
    settle();
  };
  const timeoutMs = Math.max(10, Number(req.timeout_s) || 600) * 1000;
  const timer = setTimeout(() => requestAbort('timeout'), timeoutMs);

  try {
    if (!abortRequested) {
      await session.send({ prompt: req.prompt || '' });
      await finished;
    }
  } finally {
    clearTimeout(timer);
    off();
    const sessionId = session.sessionId;
    await session.disconnect().catch(() => undefined);
    if (sessionId) await client.deleteSession(sessionId).catch(() => undefined);
  }

  if (abortRequested === 'timeout') throw new BridgeError('TIMEOUT', 'GitHub Copilot request timed out');
  if (abortRequested) throw new BridgeError('ABORTED', 'aborted');
  if (failure) throw failure;
  emit({ event: 'done', content: answer, login, usage });
}

async function main() {
  const req = await readRequests();
  if (!req) process.exit(2);
  let client = null;
  let exitCode = 0;
  try {
    client = await newClient(req);
    if (req.cmd === 'models') await listModels(client);
    else if (req.cmd === 'complete') await runSession(client, req, false);
    else if (req.cmd === 'agent') await runSession(client, req, true);
    else throw new BridgeError('BAD_REQUEST', `unknown command: ${req.cmd}`);
  } catch (err) {
    exitCode = 1;
    const code = err instanceof BridgeError ? err.code : 'SDK_ERROR';
    emit({ event: 'error', code, message: err?.message || String(err), status: err?.status ?? null });
  } finally {
    if (client) await stopClient(client);
  }
  process.exit(exitCode);
}

main();
