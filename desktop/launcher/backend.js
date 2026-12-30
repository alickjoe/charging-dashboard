'use strict';

// Backend process management shared by the CLI and the Electron main process.
// The backend is the Rust binary `aidbquery-backend(.exe)` shipped in the
// runtime package (runtime/backend/).

const { spawn } = require('child_process');
const fs = require('fs');
const http = require('http');
const net = require('net');
const path = require('path');

const { HEALTH_RETRIES, HEALTH_DELAY_MS, PORT_SCAN_MIN, PORT_SCAN_MAX, DEFAULT_PORT } = require('./env');
const { copilotBridgePath } = require('./runtime');

function isPortFree(port, host = '127.0.0.1') {
  return new Promise((resolve) => {
    const srv = net.createServer();
    srv.once('error', () => resolve(false));
    srv.once('listening', () => srv.close(() => resolve(true)));
    srv.listen(port, host);
  });
}

// Prefer 8000 (same as the other deployment modes); when it is taken — e.g.
// by the Docker stack on the same machine — scan 8001..8099 for a free port.
async function pickPort() {
  if (await isPortFree(DEFAULT_PORT)) return DEFAULT_PORT;
  for (let p = PORT_SCAN_MIN; p <= PORT_SCAN_MAX; p++) {
    if (await isPortFree(p)) return p;
  }
  throw new Error(`端口 ${DEFAULT_PORT}-${PORT_SCAN_MAX} 均被占用，无法启动后端`);
}

// Node executable the backend uses to run the browser sign-in sidecar
// (login.mjs). Returns the extra env entries to hand to the backend.
//   - explicit AIDBQUERY_NODE in the environment always wins;
//   - plain Node (the `adq` CLI): process.execPath is node.exe;
//   - Electron main process: prefer the real node.exe of the `adq` CLI that
//     spawned us (AIDB_LAUNCHER_NODE); only when that is unavailable fall
//     back to electron.exe + ELECTRON_RUN_AS_NODE=1. That variable is set on
//     the backend's env only (never on the Electron process itself); the
//     backend's only child is the sidecar, so it is harmless there.
function nodeEnvForSidecar() {
  if (process.env.AIDBQUERY_NODE) return { AIDBQUERY_NODE: process.env.AIDBQUERY_NODE };
  if (!process.versions.electron) return { AIDBQUERY_NODE: process.execPath };
  const launcherNode = process.env.AIDB_LAUNCHER_NODE;
  if (launcherNode && fs.existsSync(launcherNode)) return { AIDBQUERY_NODE: launcherNode };
  return { AIDBQUERY_NODE: process.execPath, ELECTRON_RUN_AS_NODE: '1' };
}

// Version (without "v") of the Node executable the sidecars run on, or ''.
function nodeVersion(nodeExe) {
  if (nodeExe === process.execPath && !process.versions.electron) return process.versions.node;
  try {
    const { spawnSync } = require('child_process');
    const res = spawnSync(nodeExe, ['-p', 'process.versions.node'], {
      env: { ...process.env, ELECTRON_RUN_AS_NODE: '1' },
      encoding: 'utf8',
      timeout: 10000,
      windowsHide: true,
    });
    return res.status === 0 ? String(res.stdout).trim() : '';
  } catch {
    return '';
  }
}

function backendEnv(dataDir) {
  return {
    ...process.env,
    DATA_DIR: dataDir,
    // Same origins as the stock backend default: the Electron main process
    // rewrites the request Origin header to http://localhost:5173.
    CORS_ORIGINS: 'http://localhost:5173,http://127.0.0.1:5173',
    RUST_LOG: process.env.RUST_LOG || 'info',
    AIDBQUERY_COPILOT_SIDECAR: copilotBridgePath(),
    ...nodeEnvForSidecar(),
  };
}

function startBackend({ backendExe, port, dataDir }) {
  fs.mkdirSync(dataDir, { recursive: true });
  const pidFile = path.join(dataDir, 'backend.pid');

  // Bind to 127.0.0.1 only: no Windows Firewall prompt, not reachable from LAN.
  const proc = spawn(
    backendExe,
    ['--host', '127.0.0.1', '--port', String(port)],
    {
      cwd: path.dirname(backendExe),
      env: backendEnv(dataDir),
      windowsHide: true,
      stdio: ['ignore', 'pipe', 'pipe'],
    },
  );

  fs.writeFileSync(pidFile, String(proc.pid), 'utf8');
  return { proc, pidFile, port };
}

function pipeBackendLogs(proc, writeLog) {
  const forward = (chunk, level) => {
    const text = chunk.toString().trim();
    if (text) text.split(/\r?\n/).forEach((line) => writeLog(level, line));
  };
  proc.stdout.on('data', (chunk) => forward(chunk, 'backend'));
  proc.stderr.on('data', (chunk) => forward(chunk, 'backend/err'));
  proc.on('error', (err) => writeLog('electron', `Failed to start backend: ${err.message}`));
  proc.on('exit', (code) => writeLog('electron', `Backend exited with code ${code}`));
}

function waitForBackend(port, { retries = HEALTH_RETRIES, delayMs = HEALTH_DELAY_MS, log = () => {} } = {}) {
  return new Promise((resolve) => {
    let attempts = 0;
    const attempt = () => {
      const req = http.get(`http://127.0.0.1:${port}/health`, (res) => {
        res.resume();
        if (res.statusCode === 200) {
          resolve(true);
        } else {
          retry();
        }
      });
      req.on('error', retry);
      req.setTimeout(1000, () => {
        req.destroy();
        retry();
      });
    };
    const retry = () => {
      attempts += 1;
      if (attempts >= retries) {
        resolve(false);
      } else {
        if (attempts % 10 === 0) log(`waiting for backend (attempt ${attempts}/${retries})`);
        setTimeout(attempt, delayMs);
      }
    };
    attempt();
  });
}

// Kill the whole process tree: taskkill /T also takes down a running
// browser sign-in sidecar (node + Edge) spawned by the backend.
function stopBackend({ proc, pidFile }) {
  let pid = null;
  if (pidFile) {
    try {
      pid = parseInt(fs.readFileSync(pidFile, 'utf8').trim(), 10);
    } catch (err) {
      // no pid file — fall through to the child process handle
    }
  }
  if (!pid && proc && proc.pid) pid = proc.pid;

  if (pid && !Number.isNaN(pid)) {
    try {
      if (process.platform === 'win32') {
        const { execSync } = require('child_process');
        execSync(`taskkill /F /T /PID ${pid}`, { stdio: 'ignore' });
      } else {
        process.kill(pid, 'SIGTERM');
      }
    } catch (err) {
      // already gone — nothing to do
    }
  }
  try {
    if (proc && !proc.killed) proc.kill('SIGTERM');
  } catch (err) {
    // ignore
  }
  if (pidFile) {
    try { fs.unlinkSync(pidFile); } catch (err) { // ignore
    }
  }
}

module.exports = {
  isPortFree,
  pickPort,
  nodeEnvForSidecar,
  nodeVersion,
  backendEnv,
  startBackend,
  pipeBackendLogs,
  waitForBackend,
  stopBackend,
};
