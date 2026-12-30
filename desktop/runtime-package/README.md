# aidbquery-runtime-win32-x64

Windows x64 runtime for the [`aidbquery`](https://www.npmjs.com/package/aidbquery)
desktop app (`adq`). Installed automatically as an optional dependency; do not
install it on its own.

Contents:

- `runtime/backend/aidbquery-backend.exe` - Rust backend (HTTP API on 127.0.0.1)
- `runtime/backend/sidecar/aad-browser/` - GenAI Hub browser sign-in sidecar
  (Node script + `playwright-core`; drives the system Edge, no browser download)
- `runtime/backend/sidecar/copilot/` - GitHub Copilot sidecar (Node script +
  `@microsoft/copilot-sdk` with its Windows runtime; needs Node.js 20.19 / 22.12+)
- `runtime/electron/` - Electron runtime for the app window

No Python is bundled or required.

---

`aidbquery` 桌面版（`adq` 命令）的 Windows x64 运行时，作为可选依赖自动安装，
无需单独安装。

内容：

- `runtime/backend/aidbquery-backend.exe` — Rust 后端（仅监听 127.0.0.1）
- `runtime/backend/sidecar/aad-browser/` — GenAI Hub 浏览器自动登录 sidecar
  （Node 脚本 + `playwright-core`，驱动系统 Edge，不下载浏览器）
- `runtime/backend/sidecar/copilot/` — GitHub Copilot sidecar（Node 脚本 +
  `@microsoft/copilot-sdk` 及其 Windows 运行时，需要 Node.js 20.19 / 22.12 及以上）
- `runtime/electron/` — 应用窗口所用的 Electron 运行时

不包含也不需要 Python。
