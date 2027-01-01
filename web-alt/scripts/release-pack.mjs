#!/usr/bin/env node
/**
 * Reproducible release builder & artifact contract gate for Minar UI.
 *
 * Pipeline:
 *   1. Enforce clean Git HEAD (unless `--allow-dirty` is explicitly passed for local dry-runs).
 *   2. Run `pnpm run lint`, `pnpm run typecheck`, `pnpm run test:unit`, and `pnpm run build`
 *      (unless `--skip-checks` is passed).
 *   3. Audit `dist/` against official Minar 1.0.2 static serving & strict CSP invariants:
 *      - build-info.json `web_commit` & index.html `<meta name="harness-build">` match HEAD
 *      - zero inline <script> tags, zero data: font URIs
 *      - zero .wasm / .ttf / .woff / .map files
 *      - true lazy splitting (modulepreload excludes settings, inspector, math, zh)
 *      - 100% `.gz` sibling parity for every `.js/.mjs/.css/.svg/.json` asset
 *      - strict initial-load & total-bundle byte budgets
 *   4. Stage a self-contained release folder with `dist/`, standalone `install.ps1`, `install.sh`,
 *      `release-manifest.json`, and `SHA256SUMS.txt`.
 *   5. Pack `release/minar-ui-v<ver>.zip` and `release/minar-ui-v<ver>.tar.gz` + top-level
 *      `release/SHA256SUMS.txt` and `release/release-manifest.json`.
 */
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { gunzipSync } from 'node:zlib'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const ROOT = path.resolve(__dirname, '..')
const DIST_DIR = path.join(ROOT, 'dist')
const RELEASE_DIR = path.join(ROOT, 'release')

const INITIAL_GZIP_BUDGET_BYTES = 235 * 1024 // 235 KiB hard ceiling for initial JS + CSS + theme-init
const TOTAL_DIST_BUDGET_BYTES = 2.5 * 1024 * 1024 // 2.5 MiB hard ceiling for uncompressed dist/
const FORBIDDEN_EXTS = new Set(['.wasm', '.ttf', '.woff', '.map'])
const COMPRESSIBLE_EXTS = new Set(['.js', '.mjs', '.css', '.svg', '.json'])
const LAZY_CHUNK_PREFIXES = ['SettingsView-', 'SettingsNav-', 'InspectorPanel-', 'math-', 'zh-']

function parseArgs(argv) {
  let allowDirty = false
  let skipChecks = false
  for (const arg of argv) {
    if (arg === '--allow-dirty') allowDirty = true
    else if (arg === '--skip-checks') skipChecks = true
    else throw new Error(`Unknown flag: ${arg}`)
  }
  return { allowDirty, skipChecks }
}

function runCmd(cmd, args, cwd = ROOT) {
  execFileSync(cmd, args, {
    cwd,
    stdio: 'inherit',
  })
}

function gitText(args) {
  return execFileSync('git', args, { cwd: ROOT, encoding: 'utf8' }).trim()
}

function sha256Buffer(buf) {
  return createHash('sha256').update(buf).digest('hex')
}

function collectRelativeFiles(dir, base = dir) {
  const out = []
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      out.push(...collectRelativeFiles(full, base))
    } else if (entry.isFile()) {
      out.push(path.relative(base, full).replace(/\\/g, '/'))
    }
  }
  return out.sort()
}

function formatKiB(bytes) {
  return `${(bytes / 1024).toFixed(2)} KiB`
}

function auditHtml(indexHtml, expectedCommit) {
  const metaMatch = /<meta\s+name="harness-build"\s+content="([^"]+)"\s*\/?>/i.exec(indexHtml)
  if (!metaMatch || metaMatch[1] !== expectedCommit) {
    throw new Error(
      `index.html harness-build mismatch: expected "${expectedCommit}", got "${metaMatch?.[1] ?? 'missing'}"`,
    )
  }

  const scriptTags = indexHtml.match(/<script\b[^>]*>/gi) ?? []
  for (const tag of scriptTags) {
    if (!/\bsrc="[^"]+"/i.test(tag)) {
      throw new Error(`CSP violation: inline <script> detected in index.html: ${tag}`)
    }
  }

  const preloads = [...indexHtml.matchAll(/<link\s+rel="modulepreload"[^>]*href="([^"]+)"/gi)].map(
    (m) => m[1],
  )
  for (const href of preloads) {
    const base = path.posix.basename(href)
    for (const forbidden of LAZY_CHUNK_PREFIXES) {
      if (base.startsWith(forbidden)) {
        throw new Error(`Lazy chunk "${base}" was eagerly preloaded in index.html!`)
      }
    }
  }

  const entryHrefs = [
    ...[...indexHtml.matchAll(/<script[^>]*src="([^"]+)"/gi)].map((m) => m[1]),
    ...preloads,
    ...[...indexHtml.matchAll(/<link\s+rel="stylesheet"[^>]*href="([^"]+)"/gi)].map((m) => m[1]),
  ]
  return { preloads, entryHrefs }
}

function auditDistFiles(relFiles, fileSet) {
  let totalRawBytes = 0
  let gzCount = 0
  let woff2Count = 0

  for (const rel of relFiles) {
    const full = path.join(DIST_DIR, rel)
    const buf = fs.readFileSync(full)
    if (rel.endsWith('.gz')) {
      gzCount += 1
      continue
    }
    totalRawBytes += buf.length
    const ext = path.extname(rel).toLowerCase()
    if (FORBIDDEN_EXTS.has(ext)) {
      throw new Error(`Forbidden artifact in dist/: ${rel}`)
    }
    if (ext === '.woff2') woff2Count += 1
    if (ext === '.css' && /url\(\s*['"]?data:font\//i.test(buf.toString('utf8'))) {
      throw new Error(`CSP violation: data:font/ URI found in ${rel}`)
    }
    if (COMPRESSIBLE_EXTS.has(ext)) {
      const gzRel = `${rel}.gz`
      if (!fileSet.has(gzRel)) {
        throw new Error(`Missing precompressed gzip sibling: ${gzRel}`)
      }
      const inflated = gunzipSync(fs.readFileSync(path.join(DIST_DIR, gzRel)))
      if (!inflated.equals(buf)) {
        throw new Error(`Corrupt gzip sibling (inflated bytes differ): ${gzRel}`)
      }
    }
  }

  if (totalRawBytes > TOTAL_DIST_BUDGET_BYTES) {
    throw new Error(
      `Total dist/ budget exceeded: ${formatKiB(totalRawBytes)} > ${formatKiB(TOTAL_DIST_BUDGET_BYTES)}`,
    )
  }
  return { totalRawBytes, gzCount, woff2Count }
}

function auditDist(expectedCommit, allowDirty) {
  const relFiles = collectRelativeFiles(DIST_DIR)
  const fileSet = new Set(relFiles)
  if (!fileSet.has('index.html') || !fileSet.has('build-info.json')) {
    throw new Error('dist/ is missing index.html or build-info.json')
  }

  const buildInfo = JSON.parse(fs.readFileSync(path.join(DIST_DIR, 'build-info.json'), 'utf8'))
  if (buildInfo.web_commit !== expectedCommit) {
    throw new Error(
      `build-info.json web_commit mismatch: expected "${expectedCommit}", got "${buildInfo.web_commit}"`,
    )
  }
  if (!allowDirty && String(buildInfo.web_commit).endsWith('-dirty')) {
    throw new Error(`Refusing to release dirty build: ${buildInfo.web_commit}`)
  }

  const indexHtml = fs.readFileSync(path.join(DIST_DIR, 'index.html'), 'utf8')
  const { preloads, entryHrefs } = auditHtml(indexHtml, expectedCommit)
  const { totalRawBytes, gzCount, woff2Count } = auditDistFiles(relFiles, fileSet)

  let initialGzipBytes = 0
  const initialAssets = []
  for (const href of entryHrefs) {
    const rel = href.replace(/^\//, '')
    const gzFull = path.join(DIST_DIR, `${rel}.gz`)
    const rawFull = path.join(DIST_DIR, rel)
    if (!fs.existsSync(rawFull))
      throw new Error(`Entry asset referenced in index.html missing: ${rel}`)
    const gzBytes = fs.existsSync(gzFull) ? fs.statSync(gzFull).size : fs.statSync(rawFull).size
    initialGzipBytes += gzBytes
    initialAssets.push({ path: rel, gzipBytes: gzBytes })
  }

  if (initialGzipBytes > INITIAL_GZIP_BUDGET_BYTES) {
    throw new Error(
      `Initial gzip budget exceeded: ${formatKiB(initialGzipBytes)} > ${formatKiB(INITIAL_GZIP_BUDGET_BYTES)}`,
    )
  }

  return {
    relFiles,
    buildInfo,
    totalRawBytes,
    initialGzipBytes,
    initialAssets,
    preloads,
    gzCount,
    woff2Count,
  }
}

function buildInstallPs1() {
  return `<#
.SYNOPSIS
  Zero-dependency installer / upgrader / rollback utility for Minar UI WebUI bundles.
.EXAMPLE
  .\\install.ps1
  .\\install.ps1 -Uninstall
  .\\install.ps1 -Rollback
  .\\install.ps1 -PortableDir .\\path\\to\\minar-1.0.2-windows-x64
#>
[CmdletBinding()]
param(
  [string]$HarnessHome = $(if ($env:HARNESS_HOME) { $env:HARNESS_HOME } else { Join-Path $HOME '.harness' }),
  [string]$PortableDir = '',
  [switch]$Uninstall,
  [switch]$Rollback,
  [switch]$DryRun
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$DistDir = Join-Path $Root 'dist'
$SumsPath = Join-Path $Root 'SHA256SUMS.txt'
$ConfigPath = Join-Path $HarnessHome 'config.json'
$BackupPath = Join-Path $HarnessHome 'config.json.minar-ui.bak'

function Read-ConfigMap([string]$Path) {
  $map = [ordered]@{}
  if (-not (Test-Path -LiteralPath $Path)) { return $map }
  $raw = Get-Content -LiteralPath $Path -Raw -Encoding UTF8
  if ([string]::IsNullOrWhiteSpace($raw)) { return $map }
  $parsed = $raw | ConvertFrom-Json
  foreach ($prop in $parsed.PSObject.Properties) {
    $map[$prop.Name] = $prop.Value
  }
  return $map
}

function Write-ConfigAtomic([string]$Path, $Map, [string]$BakPath) {
  $json = ($Map | ConvertTo-Json -Depth 12) + "\`n"
  $null = $json | ConvertFrom-Json
  if ($DryRun) {
    Write-Host "[dry-run] Would write $Path"
    return
  }
  $parent = Split-Path -Parent $Path
  if (-not (Test-Path -LiteralPath $parent)) {
    New-Item -ItemType Directory -Path $parent -Force | Out-Null
  }
  if ($BakPath -and (Test-Path -LiteralPath $Path)) {
    Copy-Item -LiteralPath $Path -Destination $BakPath -Force
  }
  $tmp = "$Path.tmp.$PID"
  [System.IO.File]::WriteAllText($tmp, $json, [System.Text.UTF8Encoding]::new($false))
  Move-Item -LiteralPath $tmp -Destination $Path -Force
}

if ($Uninstall) {
  if (-not (Test-Path -LiteralPath $ConfigPath)) {
    Write-Host "No config.json found at $ConfigPath; official built-in WebUI is already active."
    exit 0
  }
  $cfg = Read-ConfigMap $ConfigPath
  if (-not $cfg.Contains('web_dist')) {
    Write-Host '"web_dist" is not set; nothing to change.'
    exit 0
  }
  $cfg.Remove('web_dist')
  Write-ConfigAtomic $ConfigPath $cfg $BackupPath
  Write-Host "Removed web_dist from $ConfigPath. Official built-in WebUI restored."
  exit 0
}

if ($Rollback) {
  if (-not (Test-Path -LiteralPath $BackupPath)) {
    throw "Backup file not found: $BackupPath"
  }
  $cfg = Read-ConfigMap $BackupPath
  Write-ConfigAtomic $ConfigPath $cfg ''
  Write-Host "Restored $ConfigPath from $BackupPath."
  exit 0
}

if (-not (Test-Path -LiteralPath (Join-Path $DistDir 'index.html'))) {
  throw "Missing dist/index.html inside bundle: $DistDir"
}

if (Test-Path -LiteralPath $SumsPath) {
  $checked = 0
  foreach ($line in (Get-Content -LiteralPath $SumsPath -Encoding UTF8)) {
    $trimmed = $line.Trim()
    if (-not $trimmed) { continue }
    if ($trimmed -match '^([0-9a-fA-F]{64})\\s+\\*?(.+)$') {
      $expected = $Matches[1].ToLowerInvariant()
      $rel = $Matches[2] -replace '/', [IO.Path]::DirectorySeparatorChar
      if (-not $rel.StartsWith("dist$([IO.Path]::DirectorySeparatorChar)")) { continue }
      $target = Join-Path $Root $rel
      if (-not (Test-Path -LiteralPath $target)) { throw "Missing file: $rel" }
      $actual = (Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash.ToLowerInvariant()
      if ($actual -ne $expected) { throw "SHA-256 mismatch for $rel" }
      $checked++
    }
  }
  Write-Host "Verified SHA-256 checksums for $checked bundle files."
}

$info = Get-Content -LiteralPath (Join-Path $DistDir 'build-info.json') -Raw -Encoding UTF8 | ConvertFrom-Json
$ver = if ($info.version) { $info.version } else { '1.0.2' }
$shortCommit = if ($info.web_commit -and $info.web_commit.Length -ge 8) { $info.web_commit.Substring(0, 8) } else { 'release' }

if ($PortableDir) {
  $resolvedPortable = [System.IO.Path]::GetFullPath($PortableDir)
  $targetDist = Join-Path $resolvedPortable 'web-minar-ui'
  if ($DryRun) {
    Write-Host "[dry-run] Would install portable bundle into $targetDist"
    exit 0
  }
  if (-not (Test-Path -LiteralPath $resolvedPortable)) {
    New-Item -ItemType Directory -Path $resolvedPortable -Force | Out-Null
  }
  $staging = "$targetDist.staging.$PID"
  if (Test-Path -LiteralPath $staging) { Remove-Item -LiteralPath $staging -Recurse -Force }
  Copy-Item -LiteralPath $DistDir -Destination $staging -Recurse -Force
  if (Test-Path -LiteralPath $targetDist) { Remove-Item -LiteralPath $targetDist -Recurse -Force }
  Move-Item -LiteralPath $staging -Destination $targetDist -Force

  $launcher = Join-Path $resolvedPortable 'start-minar-ui.ps1'
  $launcherBody = @(
    'param([Parameter(ValueFromRemainingArguments = $true)][string[]]$ExtraArgs)',
    '$ErrorActionPreference = "Stop"',
    '$Here = Split-Path -Parent $MyInvocation.MyCommand.Path',
    '$Harness = Join-Path $Here "harness.exe"',
    'if (-not (Test-Path -LiteralPath $Harness)) { $Harness = "harness" }',
    '$WebDist = Join-Path $Here "web-minar-ui"',
    '& $Harness serve --web-dist $WebDist @ExtraArgs'
  ) -join "\`n"
  [System.IO.File]::WriteAllText($launcher, $launcherBody + "\`n", [System.Text.UTF8Encoding]::new($false))
  Write-Host "Portable bundle installed to $targetDist"
  Write-Host "Run: $launcher"
  exit 0
}

$bundleDir = Join-Path (Join-Path $HarnessHome 'web-bundles') "minar-ui-v$ver-$shortCommit"
if ($DryRun) {
  Write-Host "[dry-run] Would copy $DistDir -> $bundleDir"
} else {
  $bundlesParent = Split-Path -Parent $bundleDir
  if (-not (Test-Path -LiteralPath $bundlesParent)) {
    New-Item -ItemType Directory -Path $bundlesParent -Force | Out-Null
  }
  $staging = "$bundleDir.staging.$PID"
  if (Test-Path -LiteralPath $staging) { Remove-Item -LiteralPath $staging -Recurse -Force }
  Copy-Item -LiteralPath $DistDir -Destination $staging -Recurse -Force
  if (Test-Path -LiteralPath $bundleDir) { Remove-Item -LiteralPath $bundleDir -Recurse -Force }
  Move-Item -LiteralPath $staging -Destination $bundleDir -Force
}

$cfg = Read-ConfigMap $ConfigPath
$cfg['web_dist'] = ($bundleDir -replace '\\\\', '/')
Write-ConfigAtomic $ConfigPath $cfg $BackupPath
Write-Host "Installed Minar UI v$ver ($shortCommit) -> $bundleDir"
Write-Host "Updated $ConfigPath (web_dist = $($cfg['web_dist']))"
Write-Host 'To restore official built-in WebUI: .\\install.ps1 -Uninstall'
`
}

function buildInstallSh() {
  return `#!/usr/bin/env sh
set -eu

ROOT="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
DIST_DIR="$ROOT/dist"
SUMS_PATH="$ROOT/SHA256SUMS.txt"
HARNESS_HOME="\${HARNESS_HOME:-$HOME/.harness}"
PORTABLE_DIR=""
ACTION="install"
DRY_RUN=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --harness-home) HARNESS_HOME="$2"; shift 2 ;;
    --portable-dir) PORTABLE_DIR="$2"; shift 2 ;;
    --uninstall) ACTION="uninstall"; shift ;;
    --rollback) ACTION="rollback"; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help)
      echo "Usage: ./install.sh [--harness-home DIR] [--portable-dir DIR] [--uninstall] [--rollback] [--dry-run]"
      exit 0
      ;;
    *) echo "Unknown option: $1" >&2; exit 1 ;;
  esac
done

CONFIG_PATH="$HARNESS_HOME/config.json"
BACKUP_PATH="$HARNESS_HOME/config.json.minar-ui.bak"

update_config_json() {
  mode="$1"
  value="$2"
  if [ "$DRY_RUN" -eq 1 ]; then
    echo "[dry-run] Would update $CONFIG_PATH ($mode)"
    return 0
  fi
  mkdir -p "$HARNESS_HOME"
  [ -f "$CONFIG_PATH" ] && cp "$CONFIG_PATH" "$BACKUP_PATH"
  if command -v python3 >/dev/null 2>&1; then
    python3 - "$CONFIG_PATH" "$mode" "$value" <<'PY'
import json, os, sys
cfg_path, mode, value = sys.argv[1], sys.argv[2], sys.argv[3]
data = {}
if os.path.exists(cfg_path):
    with open(cfg_path, "r", encoding="utf-8") as f:
        raw = f.read().strip()
        if raw:
            data = json.loads(raw)
if mode == "set":
    data["web_dist"] = value
elif mode == "unset":
    data.pop("web_dist", None)
tmp = f"{cfg_path}.tmp.{os.getpid()}"
with open(tmp, "w", encoding="utf-8") as f:
    json.dump(data, f, indent=2, ensure_ascii=False)
    f.write("\\n")
os.replace(tmp, cfg_path)
PY
  elif command -v node >/dev/null 2>&1; then
    node - "$CONFIG_PATH" "$mode" "$value" <<'JS'
const fs = require("node:fs");
const [cfgPath, mode, value] = process.argv.slice(2);
const data = fs.existsSync(cfgPath) ? JSON.parse(fs.readFileSync(cfgPath, "utf8") || "{}") : {};
if (mode === "set") data.web_dist = value;
else if (mode === "unset") delete data.web_dist;
const tmp = \`\${cfgPath}.tmp.\${process.pid}\`;
fs.writeFileSync(tmp, JSON.stringify(data, null, 2) + "\\n", "utf8");
fs.renameSync(tmp, cfgPath);
JS
  else
    echo "Neither python3 nor node is available to safely update $CONFIG_PATH." >&2
    exit 1
  fi
}

if [ "$ACTION" = "uninstall" ]; then
  update_config_json "unset" ""
  echo "Removed web_dist from $CONFIG_PATH. Official built-in WebUI restored."
  exit 0
fi

if [ "$ACTION" = "rollback" ]; then
  [ -f "$BACKUP_PATH" ] || { echo "Backup not found: $BACKUP_PATH" >&2; exit 1; }
  if [ "$DRY_RUN" -eq 1 ]; then
    echo "[dry-run] Would restore $CONFIG_PATH from $BACKUP_PATH"
  else
    cp "$BACKUP_PATH" "$CONFIG_PATH"
    echo "Restored $CONFIG_PATH from $BACKUP_PATH."
  fi
  exit 0
fi

[ -f "$DIST_DIR/index.html" ] || { echo "Missing $DIST_DIR/index.html" >&2; exit 1; }

if [ -f "$SUMS_PATH" ]; then
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$ROOT" && grep '  dist/' "$SUMS_PATH" | sha256sum -c - >/dev/null)
  elif command -v shasum >/dev/null 2>&1; then
    (cd "$ROOT" && grep '  dist/' "$SUMS_PATH" | shasum -a 256 -c - >/dev/null)
  fi
fi

if [ -n "$PORTABLE_DIR" ]; then
  TARGET="$PORTABLE_DIR/web-minar-ui"
  if [ "$DRY_RUN" -eq 1 ]; then
    echo "[dry-run] Would install portable bundle to $TARGET"
    exit 0
  fi
  mkdir -p "$PORTABLE_DIR"
  rm -rf "$TARGET"
  cp -R "$DIST_DIR" "$TARGET"
  cat > "$PORTABLE_DIR/start-minar-ui.sh" <<'EOF'
#!/usr/bin/env sh
set -eu
HERE="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
HARNESS="$HERE/harness"
[ -x "$HARNESS" ] || HARNESS="harness"
exec "$HARNESS" serve --web-dist "$HERE/web-minar-ui" "$@"
EOF
  chmod +x "$PORTABLE_DIR/start-minar-ui.sh"
  echo "Portable bundle installed to $TARGET"
  exit 0
fi

BUNDLE_DIR="$HARNESS_HOME/web-bundles/$(basename "$ROOT")"
if [ "$DRY_RUN" -eq 1 ]; then
  echo "[dry-run] Would copy $DIST_DIR -> $BUNDLE_DIR"
else
  mkdir -p "$HARNESS_HOME/web-bundles"
  rm -rf "$BUNDLE_DIR"
  cp -R "$DIST_DIR" "$BUNDLE_DIR"
fi

update_config_json "set" "$BUNDLE_DIR"
echo "Installed Minar UI -> $BUNDLE_DIR"
echo "Updated $CONFIG_PATH"
`
}

function createArchives(stagingRoot, bundleName, zipPath, tgzPath) {
  fs.rmSync(zipPath, { force: true })
  fs.rmSync(tgzPath, { force: true })
  // Create .tar.gz using system tar (available on Windows 11, macOS, and Linux)
  execFileSync('tar', ['-C', stagingRoot, '-czf', tgzPath, bundleName], { stdio: 'inherit' })
  // Create .zip using system bsdtar (`-a` auto-detects zip format on Windows) with zip fallback on POSIX
  if (process.platform === 'win32') {
    execFileSync('tar', ['-C', stagingRoot, '-a', '-cf', zipPath, bundleName], { stdio: 'inherit' })
  } else {
    execFileSync('zip', ['-qr', zipPath, bundleName], { cwd: stagingRoot, stdio: 'inherit' })
  }
}

function main() {
  const { allowDirty, skipChecks } = parseArgs(process.argv.slice(2))
  const pkg = JSON.parse(fs.readFileSync(path.join(ROOT, 'package.json'), 'utf8'))
  const head = gitText(['rev-parse', 'HEAD'])
  const dirtyFiles = gitText(['status', '--porcelain', '--untracked-files=no'])
  if (dirtyFiles && !allowDirty) {
    throw new Error(
      `Git working tree has uncommitted tracked changes; commit first or pass --allow-dirty:\n${dirtyFiles}`,
    )
  }
  const expectedCommit = dirtyFiles ? `${head}-dirty` : head

  if (!skipChecks) {
    console.log('[release] Running lint, typecheck, unit tests, and production build...')
    runCmd('pnpm', ['run', 'lint'])
    runCmd('pnpm', ['run', 'typecheck'])
    runCmd('pnpm', ['run', 'test:unit'])
    runCmd('pnpm', ['run', 'build'])
  }

  console.log('[release] Auditing dist/ against official harness 1.0.2 contract & budgets...')
  const audit = auditDist(expectedCommit, allowDirty)

  const bundleName = `minar-ui-v${pkg.version}`
  const stagingRoot = path.join(RELEASE_DIR, '.staging')
  const stageDir = path.join(stagingRoot, bundleName)
  fs.rmSync(stagingRoot, { recursive: true, force: true })
  fs.mkdirSync(stageDir, { recursive: true })
  fs.cpSync(DIST_DIR, path.join(stageDir, 'dist'), { recursive: true })

  fs.writeFileSync(path.join(stageDir, 'install.ps1'), buildInstallPs1(), 'utf8')
  fs.writeFileSync(path.join(stageDir, 'install.sh'), buildInstallSh(), {
    encoding: 'utf8',
    mode: 0o755,
  })

  const distEntries = audit.relFiles.map((rel) => {
    const buf = fs.readFileSync(path.join(DIST_DIR, rel))
    return { path: `dist/${rel}`, bytes: buf.length, sha256: sha256Buffer(buf) }
  })
  const scriptEntries = ['install.ps1', 'install.sh'].map((name) => {
    const buf = fs.readFileSync(path.join(stageDir, name))
    return { path: name, bytes: buf.length, sha256: sha256Buffer(buf) }
  })

  const manifest = {
    name: pkg.name,
    version: pkg.version,
    web_commit: expectedCommit,
    target_harness: audit.buildInfo.target_harness ?? '1.0.2',
    ui_stack: audit.buildInfo.ui_stack ?? 'solid-kobalte-tailwind4',
    summary: {
      dist_file_count: audit.relFiles.length,
      gzip_file_count: audit.gzCount,
      woff2_font_count: audit.woff2Count,
      dist_uncompressed_bytes: audit.totalRawBytes,
      initial_load_gzip_bytes: audit.initialGzipBytes,
      initial_load_budget_bytes: INITIAL_GZIP_BUDGET_BYTES,
      initial_assets: audit.initialAssets,
      eager_modulepreloads: audit.preloads,
    },
    files: [...distEntries, ...scriptEntries],
  }
  const manifestJson = `${JSON.stringify(manifest, null, 2)}\n`
  fs.writeFileSync(path.join(stageDir, 'release-manifest.json'), manifestJson, 'utf8')

  const innerSumsLines = [
    ...manifest.files.map((f) => `${f.sha256}  ${f.path}`),
    `${sha256Buffer(Buffer.from(manifestJson, 'utf8'))}  release-manifest.json`,
  ]
  fs.writeFileSync(path.join(stageDir, 'SHA256SUMS.txt'), `${innerSumsLines.join('\n')}\n`, 'utf8')

  const zipName = `${bundleName}.zip`
  const tgzName = `${bundleName}.tar.gz`
  const srcZipName = `${bundleName}-src.zip`
  const srcTgzName = `${bundleName}-src.tar.gz`
  const zipPath = path.join(RELEASE_DIR, zipName)
  const tgzPath = path.join(RELEASE_DIR, tgzName)
  const srcZipPath = path.join(RELEASE_DIR, srcZipName)
  const srcTgzPath = path.join(RELEASE_DIR, srcTgzName)
  createArchives(stagingRoot, bundleName, zipPath, tgzPath)

  // Clean reproducible source archives directly from Git HEAD (excludes .git, node_modules, dist, release)
  execFileSync(
    'git',
    ['archive', '--format=zip', `--prefix=${bundleName}-src/`, '-o', srcZipPath, 'HEAD'],
    { cwd: ROOT, stdio: 'inherit' },
  )
  execFileSync(
    'git',
    ['archive', '--format=tar.gz', `--prefix=${bundleName}-src/`, '-o', srcTgzPath, 'HEAD'],
    { cwd: ROOT, stdio: 'inherit' },
  )

  fs.writeFileSync(path.join(RELEASE_DIR, 'release-manifest.json'), manifestJson, 'utf8')
  const topSums = [zipName, tgzName, srcZipName, srcTgzName, 'release-manifest.json'].map(
    (name) => {
      const buf = fs.readFileSync(path.join(RELEASE_DIR, name))
      return `${sha256Buffer(buf)}  ${name}`
    },
  )
  fs.writeFileSync(path.join(RELEASE_DIR, 'SHA256SUMS.txt'), `${topSums.join('\n')}\n`, 'utf8')
  fs.rmSync(stagingRoot, { recursive: true, force: true })

  console.log('')
  console.log(`[release] Packed ${bundleName} (${expectedCommit.slice(0, 12)})`)
  console.log(
    `[release] Initial gzip: ${formatKiB(audit.initialGzipBytes)} / budget ${formatKiB(INITIAL_GZIP_BUDGET_BYTES)}`,
  )
  console.log(
    `[release] Total dist/:  ${formatKiB(audit.totalRawBytes)} (${audit.gzCount} .gz, ${audit.woff2Count} .woff2, 0 WASM)`,
  )
  console.log(`[release] ZIP archive:  ${zipPath} (${formatKiB(fs.statSync(zipPath).size)})`)
  console.log(`[release] TAR.GZ:       ${tgzPath} (${formatKiB(fs.statSync(tgzPath).size)})`)
  console.log(`[release] Source ZIP:   ${srcZipPath} (${formatKiB(fs.statSync(srcZipPath).size)})`)
  console.log(`[release] Source TGZ:   ${srcTgzPath} (${formatKiB(fs.statSync(srcTgzPath).size)})`)
  console.log(`[release] Checksums:    ${path.join(RELEASE_DIR, 'SHA256SUMS.txt')}`)
}

main()
