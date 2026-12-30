<#
.SYNOPSIS
  Builds the aidbquery-runtime-win32-x64 npm package: the Rust backend
  (aidbquery-backend.exe), its GenAI Hub browser sign-in sidecar
  (login.mjs + playwright-core) and the Electron runtime. No Python.
  Electron is pinned by SHA-256 so CI builds are reproducible.

.DESCRIPTION
  Run on Windows (CI or a local Windows box) from the repo root:
    powershell -ExecutionPolicy Bypass -File scripts/build-runtime.ps1 [-RuntimePkgVersion 1.2.3]

  Requires: cargo (stable, x86_64-pc-windows-msvc) unless -SkipCargoBuild /
  -BackendExe is used, and Node.js/npm (sidecar install + npm pack).

  Testing without a Rust toolchain:
    ... build-runtime.ps1 -BackendExe C:\path\to\aidbquery-backend.exe
  (-BackendExe implies -SkipCargoBuild; the file is copied in as
  backend\aidbquery-backend.exe.)

  Package layout (inside the tarball):
    runtime/backend/aidbquery-backend.exe
    runtime/backend/sidecar/aad-browser/{package.json,login.mjs,totp.mjs,node_modules/}
    runtime/backend/sidecar/copilot/{package.json,bridge.mjs,node_modules/}
    runtime/electron/electron.exe ...

  Output: desktop/runtime-build/package/aidbquery-runtime-win32-x64-<version>.tgz
#>
param(
  [string]$ElectronVersion = "34.5.8",
  # sha256 of electron-v34.5.8-win32-x64.zip (from the official SHASUMS256.txt)
  [string]$ElectronSha256 = "ac880c62339b91c6833b3edaabbb62d9148b27f01b410a3b2100cb4ce92b7b11",
  [string]$RuntimePkgVersion = "",
  [string]$OutDir = "",
  # Skip `cargo build --release`; use the existing binary at -BackendExe
  # (default: backend-rs/target/release/aidbquery-backend.exe).
  [switch]$SkipCargoBuild,
  # Pre-built backend binary to package. Implies -SkipCargoBuild.
  [string]$BackendExe = "",
  # Sidecar source directory (package.json + package-lock.json + *.mjs).
  [string]$SidecarSrc = "",
  # GitHub Copilot sidecar source directory (package.json + package-lock.json + bridge.mjs).
  [string]$CopilotSidecarSrc = ""
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'   # Invoke-WebRequest is ~10x slower with the progress bar

$repoRoot = Split-Path -Parent $PSScriptRoot
if (-not $RuntimePkgVersion) {
  $pkg = Get-Content (Join-Path $repoRoot 'desktop\package.json') -Raw | ConvertFrom-Json
  $RuntimePkgVersion = $pkg.version
}
if (-not $OutDir) { $OutDir = Join-Path $repoRoot 'desktop\runtime-build' }
$cargoManifest = Join-Path $repoRoot 'backend-rs\Cargo.toml'
if ($BackendExe) {
  $SkipCargoBuild = $true
} else {
  $BackendExe = Join-Path $repoRoot 'backend-rs\target\release\aidbquery-backend.exe'
}
if (-not $SidecarSrc) { $SidecarSrc = Join-Path $repoRoot 'backend-rs\sidecar\aad-browser' }
if (-not $CopilotSidecarSrc) { $CopilotSidecarSrc = Join-Path $repoRoot 'backend-rs\sidecar\copilot' }

function Write-Step($msg) { Write-Host "`n=== $msg ===" -ForegroundColor Cyan }
function Assert-Sha256($file, $expected) {
  $actual = (Get-FileHash -Path $file -Algorithm SHA256).Hash.ToLower()
  if ($actual -ne $expected.ToLower()) {
    throw "SHA-256 mismatch for $file`n  expected: $expected`n  actual:   $actual"
  }
  Write-Host "  sha256 OK: $(Split-Path -Leaf $file)"
}

$fullOut = [System.IO.Path]::GetFullPath($OutDir)
$protected = @(
  $repoRoot,
  (Join-Path $repoRoot 'desktop'),
  (Join-Path $repoRoot 'desktop\vendor'),
  (Join-Path $repoRoot 'scripts'),
  (Join-Path $repoRoot 'backend'),
  (Join-Path $repoRoot 'backend-rs'),
  (Join-Path $repoRoot 'frontend')
) | ForEach-Object { [System.IO.Path]::GetFullPath($_) }
if ($protected -contains $fullOut.TrimEnd('\')) {
  throw "Refusing to use protected directory as OutDir: $fullOut"
}
if (Test-Path $fullOut) { Remove-Item -Recurse -Force $fullOut }
New-Item -ItemType Directory -Force -Path $fullOut | Out-Null
$OutDir = $fullOut
$downloads = Join-Path $OutDir '_downloads'
New-Item -ItemType Directory -Force -Path $downloads | Out-Null
$runtimeDir = Join-Path $OutDir 'runtime'
$backendDir = Join-Path $runtimeDir 'backend'
New-Item -ItemType Directory -Force -Path $backendDir | Out-Null

# ---------------------------------------------------------------------------
Write-Step "1/4 Rust backend (aidbquery-backend.exe)"
# ---------------------------------------------------------------------------
if ($SkipCargoBuild) {
  Write-Host "  cargo build skipped; using $BackendExe"
} else {
  cargo build --release --manifest-path $cargoManifest
  if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
}
if (-not (Test-Path $BackendExe -PathType Leaf)) { throw "backend binary not found: $BackendExe" }
Copy-Item $BackendExe (Join-Path $backendDir 'aidbquery-backend.exe')
$exeMb = [math]::Round((Get-Item $BackendExe).Length / 1MB, 1)
Write-Host "  backend OK ($exeMb MB)"

# ---------------------------------------------------------------------------
Write-Step "2/4 Browser sign-in sidecar (login.mjs + playwright-core)"
# ---------------------------------------------------------------------------
# Installed into a staging copy so the source tree is never touched.
# playwright-core drives the system Edge; no browser is downloaded.
$sidecarDir = Join-Path $backendDir 'sidecar\aad-browser'
New-Item -ItemType Directory -Force -Path $sidecarDir | Out-Null
foreach ($f in 'package.json', 'package-lock.json', 'login.mjs', 'totp.mjs') {
  $src = Join-Path $SidecarSrc $f
  if (-not (Test-Path $src -PathType Leaf)) { throw "sidecar source file missing: $src" }
  Copy-Item $src (Join-Path $sidecarDir $f)
}
Push-Location $sidecarDir
try {
  npm ci --omit=dev --no-audit --no-fund
  if ($LASTEXITCODE -ne 0) { throw "sidecar npm ci failed" }
} finally {
  Pop-Location
}
# Only package.json / *.mjs / node_modules ship; the lock file did its job.
Remove-Item -Force (Join-Path $sidecarDir 'package-lock.json')
if (-not (Test-Path (Join-Path $sidecarDir 'node_modules\playwright-core\package.json'))) {
  throw "sidecar sanity check failed: playwright-core missing"
}
Write-Host "  sidecar OK"

# ---------------------------------------------------------------------------
Write-Step "2b/4 GitHub Copilot sidecar (bridge.mjs + @microsoft/copilot-sdk)"
# ---------------------------------------------------------------------------
# npm installs only the win32-x64 runtime of the SDK's per-platform optional
# dependencies. Install scripts are skipped: koffi ships its prebuilt binaries.
$copilotDir = Join-Path $backendDir 'sidecar\copilot'
New-Item -ItemType Directory -Force -Path $copilotDir | Out-Null
foreach ($f in 'package.json', 'package-lock.json', 'bridge.mjs') {
  $src = Join-Path $CopilotSidecarSrc $f
  if (-not (Test-Path $src -PathType Leaf)) { throw "copilot sidecar source file missing: $src" }
  Copy-Item $src (Join-Path $copilotDir $f)
}
Push-Location $copilotDir
try {
  npm ci --omit=dev --ignore-scripts --no-audit --no-fund
  if ($LASTEXITCODE -ne 0) { throw "copilot sidecar npm ci failed" }
} finally {
  Pop-Location
}
Remove-Item -Force (Join-Path $copilotDir 'package-lock.json')
foreach ($must in 'node_modules\@microsoft\copilot-sdk\package.json', 'node_modules\@microsoft\copilot-sdk-win32-x64\prebuilds\win32-x64\runtime.node') {
  if (-not (Test-Path (Join-Path $copilotDir $must))) { throw "copilot sidecar sanity check failed: $must missing" }
}
$copilotMb = [math]::Round(((Get-ChildItem $copilotDir -Recurse -File | Measure-Object Length -Sum).Sum) / 1MB, 1)
Write-Host "  copilot sidecar OK ($copilotMb MB)"

# ---------------------------------------------------------------------------
Write-Step "3/4 Download + verify + extract Electron"
# ---------------------------------------------------------------------------
$electronUrl = "https://github.com/electron/electron/releases/download/v$ElectronVersion/electron-v$ElectronVersion-win32-x64.zip"
$electronZip = Join-Path $downloads "electron-v$ElectronVersion-win32-x64.zip"
Invoke-WebRequest -Uri $electronUrl -OutFile $electronZip -UseBasicParsing
Assert-Sha256 $electronZip $ElectronSha256
$electronDir = Join-Path $runtimeDir 'electron'
Expand-Archive -Path $electronZip -DestinationPath $electronDir -Force
if (-not (Test-Path (Join-Path $electronDir 'electron.exe'))) { throw "electron.exe missing after extract" }

# ---------------------------------------------------------------------------
Write-Step "4/4 Assemble + pack npm package"
# ---------------------------------------------------------------------------
$pkgDir = Join-Path $OutDir 'package'
New-Item -ItemType Directory -Force -Path $pkgDir | Out-Null
$pkgJson = @"
{
  "name": "aidbquery-runtime-win32-x64",
  "version": "$RuntimePkgVersion",
  "description": "Runtime (Rust backend + browser sign-in sidecar + Electron) for the aidbquery desktop app on Windows x64",
  "license": "UNLICENSED",
  "repository": {
    "type": "git",
    "url": "git+https://github.com/alickjoe/charging-dashboard.git",
    "directory": "desktop"
  },
  "os": ["win32"],
  "cpu": ["x64"],
  "files": ["runtime"],
  "publishConfig": { "access": "public" }
}
"@
Set-Content -Path (Join-Path $pkgDir 'package.json') -Value $pkgJson -Encoding ASCII
# The runtime package README (bilingual) is kept as a file in the repo.
Copy-Item (Join-Path $repoRoot 'desktop\runtime-package\README.md') (Join-Path $pkgDir 'README.md')
Move-Item $runtimeDir (Join-Path $pkgDir 'runtime')

Push-Location $pkgDir
try {
  npm pack --no-audit --no-fund
  if ($LASTEXITCODE -ne 0) { throw "npm pack failed" }
} finally {
  Pop-Location
}

$tgz = Join-Path $pkgDir "aidbquery-runtime-win32-x64-$RuntimePkgVersion.tgz"
if (-not (Test-Path $tgz)) { throw "expected tarball not found: $tgz" }

# Tarball sanity: npm's packlist rules must not have dropped anything we need
# (e.g. the sidecar's nested node_modules), and no Python may sneak in.
$entries = tar -tzf $tgz
if ($LASTEXITCODE -ne 0) { throw "cannot list $tgz" }
foreach ($must in @(
    'package/runtime/backend/aidbquery-backend.exe',
    'package/runtime/backend/sidecar/aad-browser/package.json',
    'package/runtime/backend/sidecar/aad-browser/login.mjs',
    'package/runtime/backend/sidecar/aad-browser/totp.mjs',
    'package/runtime/backend/sidecar/aad-browser/node_modules/playwright-core/package.json',
    'package/runtime/backend/sidecar/copilot/package.json',
    'package/runtime/backend/sidecar/copilot/bridge.mjs',
    'package/runtime/backend/sidecar/copilot/node_modules/@microsoft/copilot-sdk/package.json',
    'package/runtime/backend/sidecar/copilot/node_modules/@microsoft/copilot-sdk-win32-x64/prebuilds/win32-x64/runtime.node',
    'package/runtime/electron/electron.exe'
  )) {
  if ($entries -notcontains $must) { throw "tarball sanity check failed: $must missing" }
}
$py = $entries | Where-Object { $_ -match '(?i)(^|/)(python[^/]*\.exe|site-packages)(/|$)' }
if ($py) { throw "tarball must not contain Python: $($py | Select-Object -First 3)" }
Write-Host "  tarball contents OK"

$sizeMb = [math]::Round((Get-Item $tgz).Length / 1MB, 1)
Write-Host "`n=== DONE: $tgz ($sizeMb MB) ===" -ForegroundColor Green
