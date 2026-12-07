# aidbquery — npm desktop edition

English | [中文](README.md)

The desktop edition installed with `npm install -g aidbquery` and started with
the `adq` command: a standalone Electron window plus a built-in Rust backend
(`aidbquery-backend.exe`). No system Python or build tools are needed.

> **Rust backend preview**: builds with the Rust backend are published with a
> prerelease version (e.g. `0.2.0-rust.1`) under the npm dist-tag `next`.
> Install them with:
>
> ```bash
> npm i -g aidbquery@next
> ```
>
> `npm i -g aidbquery` (dist-tag `latest`) still installs the latest stable release.

This directory holds the **source of the npm package**. `vendor/` (copy of the
frontend dist) and `runtime-build/` (Windows runtime package output) are build
artifacts and are not committed.

## Layout

```
desktop/
├── package.json            # npm package aidbquery (bin: adq)
├── bin/adq.js              # command entry point
├── launcher/
│   ├── cli.js              # adq start/--check/doctor/stop
│   ├── electron-main.js    # Electron main process (backend lifecycle + window)
│   ├── preload.js          # injects __ELECTRON__ / __AIDB_API_BASE__
│   ├── backend.js          # backend process management (port, env, health check, stop)
│   ├── runtime.js          # locates runtime pieces (backend exe / sidecar / Electron)
│   ├── logs.js             # logging (append + 5 MB rotation)
│   └── env.js              # per-user paths and constants
├── runtime-package/
│   └── README.md           # README of the aidbquery-runtime-win32-x64 package
└── scripts/pack.js         # assembles vendor/ + npm pack of the main package
```

Related files elsewhere in the repo:

- `backend-rs/` — Rust backend source (cargo package `aidbquery-backend`) and the
  browser sign-in sidecar (`backend-rs/sidecar/aad-browser/`)
- `scripts/build-runtime.ps1` — builds the `aidbquery-runtime-win32-x64` package
  (`cargo build --release` + sidecar `npm ci --omit=dev` + Electron, SHA-256 verified)
- `scripts/install-aidbquery.ps1` — bootstrap installer for users without Node
- `.github/workflows/npm-release.yml` — build / smoke test / publish on tags `npm-v*`

Runtime package layout:

```
runtime/
├── backend/
│   ├── aidbquery-backend.exe
│   └── sidecar/aad-browser/    # package.json + login.mjs + totp.mjs + node_modules/ (playwright-core)
└── electron/                   # electron.exe etc.
```

## Backend process

The launcher starts `<runtime>/backend/aidbquery-backend.exe --host 127.0.0.1 --port <port>`
(port 8000 preferred, otherwise the first free port in 8001–8099) with:

| Variable | Value |
|----------|-------|
| `DATA_DIR` | `%APPDATA%\aidbquery\data` (or `AIDB_DATA_DIR\data`) |
| `CORS_ORIGINS` | `http://localhost:5173,http://127.0.0.1:5173` |
| `RUST_LOG` | inherited; `info` when unset |
| `AIDBQUERY_NODE` | Node used to run the browser sign-in sidecar: the `node.exe` running `adq` (see below) |
| everything else | inherited unchanged (e.g. `AIDBQUERY_KEY_FILE`, `AIDBQUERY_AAD_SIDECAR`, `AIDBQUERY_PLAYWRIGHT_CHANNEL`) |

`AIDBQUERY_NODE` resolution: an `AIDBQUERY_NODE` already in the environment
wins; under `adq --check` it is the current `node.exe`; in the Electron main
process it is the `node.exe` of the `adq` CLI that launched Electron
(`AIDB_LAUNCHER_NODE`). Only if that is unavailable does it fall back to
`electron.exe`, with `ELECTRON_RUN_AS_NODE=1` set on the backend's environment only.

`adq --check` and `adq doctor` verify the backend exe and the sidecar files
(`package.json`, `login.mjs`, `totp.mjs`, `node_modules/playwright-core`).

## Local development (Windows or macOS/Linux)

You can develop without the runtime package by pointing the components to
local builds via environment variables:

```bash
cd frontend && npm ci && npm run build          # frontend (VITE_ELECTRON_BUILD optional)

cd desktop && npm install                        # devDependency: electron

# backend components
cargo build --release --manifest-path ../backend-rs/Cargo.toml
(cd ../backend-rs/sidecar/aad-browser && npm ci --omit=dev)
export AIDB_BACKEND_EXE=$(pwd)/../backend-rs/target/release/aidbquery-backend   # Windows: ...\aidbquery-backend.exe
export AIDBQUERY_AAD_SIDECAR=$(pwd)/../backend-rs/sidecar/aad-browser/login.mjs
export AIDB_FRONTEND_DIST=$(pwd)/../frontend/dist

node bin/adq.js doctor                           # self-check
node bin/adq.js                                  # open the window
node bin/adq.js --check                          # headless smoke test
```

`AIDB_ELECTRON` selects the Electron executable (default: the electron
devDependency); `AIDB_RUNTIME` may point to an unpacked `runtime/` directory.
The data directory defaults to `%APPDATA%\aidbquery` (override with `AIDB_DATA_DIR`).

## Local packaging

```bash
node desktop/scripts/pack.js                     # frontend build + vendor + npm pack
powershell -File scripts/build-runtime.ps1       # runtime package on Windows (needs cargo + npm)

# Without a Rust toolchain, package an existing backend exe (implies -SkipCargoBuild)
powershell -File scripts/build-runtime.ps1 -BackendExe C:\path\to\aidbquery-backend.exe
```

## Release

```bash
git tag npm-v1.2.3 && git push origin npm-v1.2.3                 # stable -> npm latest
git tag npm-v0.2.0-rust.1 && git push origin npm-v0.2.0-rust.1   # prerelease -> npm next
```

CI then: builds (cargo + runtime package) → starts the backend exe directly and
checks `GET /health` → clean global install smoke test (`adq --check` +
`adq doctor`) → `npm publish` (with `--tag next` when the version contains `-`)
→ GitHub Release with the tarballs (marked as prerelease for prerelease versions).
Prerequisite: the `NPM_TOKEN` repo secret.
