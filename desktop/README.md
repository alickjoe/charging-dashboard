# aidbquery — npm 桌面版

[English](README.en.md) | 中文

`npm install -g aidbquery` 后通过 `adq` 命令启动的桌面版：Electron 独立窗口 +
内置 Rust 后端（`aidbquery-backend.exe`），无需系统安装 Python 或任何编译工具。

> **Rust 后端预览版**：Rust 后端版本以预发布版本号（如 `0.2.0-rust.1`）发布到
> npm 的 `next` 标签，安装方式：
>
> ```bash
> npm i -g aidbquery@next
> ```
>
> `npm i -g aidbquery`（`latest` 标签）仍安装最新稳定版。

本目录是 **npm 包的源码**；`vendor/`（前端 dist 副本）与
`runtime-build/`（Windows 运行时组包产物）为构建产物，不入库。

## 目录结构

```
desktop/
├── package.json            # npm 包 aidbquery（bin: adq）
├── bin/adq.js              # 命令入口
├── launcher/
│   ├── cli.js              # adq start/--check/doctor/stop
│   ├── electron-main.js    # Electron 主进程（后端生命周期 + 窗口）
│   ├── preload.js          # 注入 __ELECTRON__ / __AIDB_API_BASE__
│   ├── backend.js          # 后端进程管理（端口、环境变量、健康检查、停止）
│   ├── runtime.js          # 运行时组件定位（后端 exe / sidecar / Electron）
│   ├── logs.js             # 日志（append + 5MB 轮转）
│   └── env.js              # 用户级路径与常量
├── runtime-package/
│   └── README.md           # 运行时包 aidbquery-runtime-win32-x64 的 README
└── scripts/pack.js         # 组 vendor/ + npm pack 主包
```

配套文件（仓库其他位置）：

- `backend-rs/` — Rust 后端源码（cargo 包 `aidbquery-backend`）及浏览器登录
  sidecar（`backend-rs/sidecar/aad-browser/`）
- `scripts/build-runtime.ps1` — 组 `aidbquery-runtime-win32-x64` 包
  （`cargo build --release` + sidecar `npm ci --omit=dev` + Electron，Electron 经 SHA-256 校验）
- `scripts/install-aidbquery.ps1` — 无 Node 用户的引导安装脚本
- `.github/workflows/npm-release.yml` — tag `npm-v*` 触发构建/冒烟/发布

运行时包结构：

```
runtime/
├── backend/
│   ├── aidbquery-backend.exe
│   └── sidecar/aad-browser/    # package.json + login.mjs + totp.mjs + node_modules/（playwright-core）
└── electron/                   # electron.exe 等
```

## 后端进程

启动器以 `<runtime>/backend/aidbquery-backend.exe --host 127.0.0.1 --port <port>`
启动后端（端口优先 8000，被占用时在 8001–8099 中顺延），并传入：

| 变量 | 值 |
|------|----|
| `DATA_DIR` | `%APPDATA%\aidbquery\data`（或 `AIDB_DATA_DIR\data`） |
| `CORS_ORIGINS` | `http://localhost:5173,http://127.0.0.1:5173` |
| `RUST_LOG` | 继承环境变量，未设置时为 `info` |
| `AIDBQUERY_NODE` | 运行浏览器登录 sidecar 的 Node：`adq` 自身的 `node.exe`（见下） |
| 其余环境变量 | 原样继承（如 `AIDBQUERY_KEY_FILE`、`AIDBQUERY_AAD_SIDECAR`、`AIDBQUERY_PLAYWRIGHT_CHANNEL`） |

`AIDBQUERY_NODE` 的取值：环境中已设置则沿用；`adq --check` 下为当前 `node.exe`；
在 Electron 主进程中使用启动它的 `adq` 传入的 `node.exe`（`AIDB_LAUNCHER_NODE`），
仅当该路径不可用时才回退为 `electron.exe` 并只在后端进程环境中设置
`ELECTRON_RUN_AS_NODE=1`。

`adq --check` 与 `adq doctor` 会校验后端 exe 及 sidecar 文件（`package.json`、
`login.mjs`、`totp.mjs`、`node_modules/playwright-core`）。

## 本地开发（Windows 或 macOS/Linux）

不装运行时包也能开发，用环境变量把各组件指到本地：

```bash
cd frontend && npm ci && npm run build          # 前端（VITE_ELECTRON_BUILD 可不设）

cd desktop && npm install                        # 拉 devDependency: electron

# 后端组件
cargo build --release --manifest-path ../backend-rs/Cargo.toml
(cd ../backend-rs/sidecar/aad-browser && npm ci --omit=dev)
export AIDB_BACKEND_EXE=$(pwd)/../backend-rs/target/release/aidbquery-backend   # Windows: ...\aidbquery-backend.exe
export AIDBQUERY_AAD_SIDECAR=$(pwd)/../backend-rs/sidecar/aad-browser/login.mjs
export AIDB_FRONTEND_DIST=$(pwd)/../frontend/dist

node bin/adq.js doctor                           # 自检
node bin/adq.js                                  # 启动窗口
node bin/adq.js --check                          # 无窗口冒烟
```

`AIDB_ELECTRON` 可指定 Electron 可执行文件（默认使用 devDependency 中的 electron）；
`AIDB_RUNTIME` 可指向一个已解包的 `runtime/` 目录。
数据目录默认 `%APPDATA%\aidbquery`（可用 `AIDB_DATA_DIR` 覆盖）。

## 本地组包

```bash
node desktop/scripts/pack.js                     # 前端构建 + vendor 组装 + npm pack
powershell -File scripts/build-runtime.ps1       # Windows 上组运行时包（需 cargo + npm）

# 无 Rust 工具链时，用现成的后端 exe 组包（隐含 -SkipCargoBuild）
powershell -File scripts/build-runtime.ps1 -BackendExe C:\path\to\aidbquery-backend.exe
```

## 发布

```bash
git tag npm-v1.2.3 && git push origin npm-v1.2.3          # 正式版 -> npm latest
git tag npm-v0.2.0-rust.1 && git push origin npm-v0.2.0-rust.1   # 预发布 -> npm next
```

CI 自动：构建（cargo + 运行时包）→ 后端 exe 直接启动并检查 `GET /health`
→ 全局安装冒烟（`adq --check` + `adq doctor`）→ `npm publish`（版本号含 `-`
时使用 `--tag next`）→ GitHub Release 附 tarball（预发布版本标记为 prerelease）。
前置条件：repo secrets 配置 `NPM_TOKEN`。
