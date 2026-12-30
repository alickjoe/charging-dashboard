'use strict';

// Locates the runtime pieces (Rust backend binary, its browser-login sidecar,
// Electron binary) and the vendored app assets (frontend dist).
//
// Resolution order per component:
//   1. AIDB_* environment override (development against a repo checkout)
//   2. The platform runtime package `aidbquery-runtime-win32-x64`
//   3. Electron only: the `electron` devDependency binary (dev convenience)

const fs = require('fs');
const path = require('path');

const { RUNTIME_PACKAGE } = require('./env');

const BACKEND_EXE_NAME = process.platform === 'win32' ? 'aidbquery-backend.exe' : 'aidbquery-backend';

// Files the GenAI Hub browser sign-in sidecar needs at runtime (relative to
// the sidecar directory).
const SIDECAR_FILES = [
  'package.json',
  'login.mjs',
  'totp.mjs',
  path.join('node_modules', 'playwright-core', 'package.json'),
];

function vendorDirs() {
  const frontendDist = process.env.AIDB_FRONTEND_DIST
    || path.join(__dirname, '..', 'vendor', 'frontend-dist');
  return { frontendDist };
}

function findRuntimeDir(hasComponentOverrides) {
  if (process.env.AIDB_RUNTIME) {
    return path.resolve(process.env.AIDB_RUNTIME);
  }
  // Dev mode with every component overridden: the platform runtime package
  // is not needed at all.
  if (hasComponentOverrides) {
    return '';
  }
  if (process.platform !== 'win32') {
    throw new Error(
      'aidbquery 桌面版运行时目前仅提供 Windows x64 版本。\n'
      + '开发环境请通过 AIDB_BACKEND_EXE / AIDB_ELECTRON '
      + '等环境变量指向本地组件。'
    );
  }
  const pkgJsonPath = require.resolve(`${RUNTIME_PACKAGE}/package.json`);
  return path.join(path.dirname(pkgJsonPath), 'runtime');
}

// Returns the path to the `electron` devDependency binary, or null.
function devElectronPath() {
  try {
    const p = require('electron');
    if (typeof p === 'string' && fs.existsSync(p)) return p;
  } catch (err) {
    // electron package not installed (normal for end users).
  }
  return null;
}

// Sidecar location as the backend will resolve it: AIDBQUERY_AAD_SIDECAR
// (path to login.mjs) wins, otherwise <exe dir>/sidecar/aad-browser.
function sidecarDirFor(backendExe) {
  if (process.env.AIDBQUERY_AAD_SIDECAR) {
    return path.dirname(path.resolve(process.env.AIDBQUERY_AAD_SIDECAR));
  }
  return path.join(path.dirname(backendExe), 'sidecar', 'aad-browser');
}

// Returns the list of missing sidecar files (empty when complete).
function missingSidecarFiles(sidecarDir) {
  return SIDECAR_FILES
    .map((rel) => path.join(sidecarDir, rel))
    .filter((p) => !fs.existsSync(p));
}

// GitHub Copilot sidecar (bridge.mjs + @microsoft/copilot-sdk), next to the
// browser sign-in sidecar; AIDBQUERY_COPILOT_SIDECAR (path to bridge.mjs) wins.
const COPILOT_FILES = [
  'bridge.mjs',
  path.join('node_modules', '@microsoft', 'copilot-sdk', 'package.json'),
  path.join('node_modules', '@microsoft', 'copilot-sdk-win32-x64', 'prebuilds', 'win32-x64', 'runtime.node'),
];

function copilotDirFor(backendExe) {
  if (process.env.AIDBQUERY_COPILOT_SIDECAR) {
    return path.dirname(path.resolve(process.env.AIDBQUERY_COPILOT_SIDECAR));
  }
  return path.join(path.dirname(backendExe), 'sidecar', 'copilot');
}

function missingCopilotFiles(copilotDir) {
  return COPILOT_FILES
    .map((rel) => path.join(copilotDir, rel))
    .filter((p) => !fs.existsSync(p));
}

// The Copilot SDK requires Node ^20.19.0 || >=22.12.0.
function nodeSupportsCopilot(version) {
  const [major, minor] = String(version).replace(/^v/, '').split('.').map(Number);
  return (major === 20 && minor >= 19) || (major === 22 && minor >= 12) || major > 22;
}

function resolveRuntime() {
  // The backend override is enough to skip the runtime package: Electron then
  // falls back to the devDependency binary unless AIDB_ELECTRON is set.
  const hasComponentOverrides = Boolean(process.env.AIDB_BACKEND_EXE);
  const runtimeDir = findRuntimeDir(hasComponentOverrides);
  const backendExe = process.env.AIDB_BACKEND_EXE
    ? path.resolve(process.env.AIDB_BACKEND_EXE)
    : path.join(runtimeDir, 'backend', BACKEND_EXE_NAME);

  // Electron: explicit override > runtime package binary > devDependency.
  let electronExe = process.env.AIDB_ELECTRON
    || (runtimeDir ? path.join(runtimeDir, 'electron', 'electron.exe') : '');
  if (!electronExe || !fs.existsSync(electronExe)) {
    electronExe = devElectronPath() || electronExe; // keep original path for the error message
  }

  const missing = [];
  if (!backendExe || !fs.existsSync(backendExe)) missing.push(`backend: ${backendExe}`);
  if (!electronExe || !fs.existsSync(electronExe)) missing.push(`electron: ${electronExe || '(AIDB_ELECTRON / electron devDependency)'}`);
  if (missing.length) {
    throw new Error(
      '运行时不完整或未安装，缺少以下组件：\n  ' + missing.join('\n  ')
      + '\n请重新执行: npm install -g aidbquery'
    );
  }

  return { runtimeDir, backendExe, electronExe, sidecarDir: sidecarDirFor(backendExe), copilotDir: copilotDirFor(backendExe) };
}

module.exports = {
  SIDECAR_FILES,
  vendorDirs,
  findRuntimeDir,
  resolveRuntime,
  devElectronPath,
  sidecarDirFor,
  missingSidecarFiles,
  copilotDirFor,
  missingCopilotFiles,
  nodeSupportsCopilot,
};
