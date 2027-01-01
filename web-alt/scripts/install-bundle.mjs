#!/usr/bin/env node
/**
 * Idempotent, atomic installer / upgrader / rollback utility for Minar UI web bundles.
 *
 * Default mode (non-invasive):
 *   1. Verifies SHA-256 checksums when SHA256SUMS.txt is present alongside `dist/`.
 *   2. Copies the bundle into an immutable directory under `<HARNESS_HOME>/web-bundles/`.
 *   3. Backs up `<HARNESS_HOME>/config.json` and atomically updates only its `"web_dist"` key,
 *      preserving every other user setting and never modifying official `harness.exe` files.
 *
 * Portable mode (`--portable-dir <minarDir>`):
 *   Does not touch `<HARNESS_HOME>/config.json`. Copies the bundle to `<minarDir>/web-minar-ui/`
 *   and writes a sibling launcher script (`start-minar-ui.ps1` + `start-minar-ui.sh`).
 */
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const __dirname = path.dirname(fileURLToPath(import.meta.url))

const VALUE_FLAGS = {
  '--bundle': 'bundle',
  '--harness-home': 'harnessHome',
  '--portable-dir': 'portableDir',
}

const BOOL_FLAGS = {
  '--uninstall': 'uninstall',
  '--rollback': 'rollback',
  '--dry-run': 'dryRun',
  '-h': 'help',
  '--help': 'help',
}

function parseArgs(argv) {
  const opts = {
    bundle: '',
    harnessHome: process.env.HARNESS_HOME || path.join(os.homedir(), '.harness'),
    portableDir: '',
    uninstall: false,
    rollback: false,
    dryRun: false,
    help: false,
  }
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i]
    const valueKey = VALUE_FLAGS[arg]
    if (valueKey) {
      const next = argv[++i]
      if (!next) throw new Error(`Missing value for ${arg}`)
      opts[valueKey] = next
      continue
    }
    const boolKey = BOOL_FLAGS[arg]
    if (boolKey) {
      opts[boolKey] = true
      continue
    }
    throw new Error(`Unknown argument: ${arg}`)
  }
  return opts
}

function printHelp() {
  console.log(`Minar UI Bundle Installer

Usage:
  node scripts/install-bundle.mjs [options]

Options:
  --bundle <dir>         Source dist/ directory (default: ./dist)
  --harness-home <dir>   Harness config directory (default: $HARNESS_HOME or ~/.harness)
  --portable-dir <dir>   Portable mode: copy into <dir>/web-minar-ui without editing ~/.harness/config.json
  --rollback             Restore ~/.harness/config.json from the previous backup
  --uninstall            Remove "web_dist" from ~/.harness/config.json to restore official built-in WebUI
  --dry-run              Preview planned changes without writing files
  -h, --help             Show this help`)
}

function sha256File(filePath) {
  return createHash('sha256').update(fs.readFileSync(filePath)).digest('hex')
}

function toForwardPath(p) {
  return path.resolve(p).replace(/\\/g, '/')
}

function readJsonObject(filePath) {
  if (!fs.existsSync(filePath)) return {}
  const raw = fs.readFileSync(filePath, 'utf8').trim()
  if (!raw) return {}
  const parsed = JSON.parse(raw)
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
    throw new Error(`Expected JSON object in ${filePath}`)
  }
  return parsed
}

function writeJsonAtomic(filePath, obj, backupPath, dryRun) {
  const content = `${JSON.stringify(obj, null, 2)}\n`
  JSON.parse(content)
  if (dryRun) {
    console.log(`[dry-run] Would write ${filePath}`)
    return
  }
  fs.mkdirSync(path.dirname(filePath), { recursive: true })
  if (backupPath && fs.existsSync(filePath)) {
    fs.copyFileSync(filePath, backupPath)
  }
  const tmpPath = `${filePath}.tmp.${process.pid}`
  fs.writeFileSync(tmpPath, content, 'utf8')
  fs.renameSync(tmpPath, filePath)
}

function verifySiblingChecksums(distDir) {
  const parentDir = path.dirname(distDir)
  const sumsFile = path.join(parentDir, 'SHA256SUMS.txt')
  if (!fs.existsSync(sumsFile)) return 0
  const lines = fs
    .readFileSync(sumsFile, 'utf8')
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean)
  let checked = 0
  for (const line of lines) {
    const match = /^([0-9a-f]{64})\s+\*?(.+)$/i.exec(line)
    if (!match) continue
    const expected = match[1].toLowerCase()
    const rel = match[2].replace(/\\/g, '/')
    if (!rel.startsWith('dist/')) continue
    const target = path.join(parentDir, rel)
    if (!fs.existsSync(target)) {
      throw new Error(`Checksum target missing: ${rel}`)
    }
    const actual = sha256File(target)
    if (actual !== expected) {
      throw new Error(`SHA-256 mismatch for ${rel}: expected ${expected}, got ${actual}`)
    }
    checked += 1
  }
  return checked
}

function copyDirAtomic(srcDir, destDir, dryRun) {
  if (dryRun) {
    console.log(`[dry-run] Would copy ${srcDir} -> ${destDir}`)
    return
  }
  fs.mkdirSync(path.dirname(destDir), { recursive: true })
  const staging = `${destDir}.staging.${process.pid}`
  fs.rmSync(staging, { recursive: true, force: true })
  fs.cpSync(srcDir, staging, { recursive: true })
  fs.rmSync(destDir, { recursive: true, force: true })
  fs.renameSync(staging, destDir)
}

function readBuildInfo(distDir) {
  const indexHtml = path.join(distDir, 'index.html')
  if (!fs.existsSync(indexHtml)) {
    throw new Error(`Source bundle missing index.html: ${distDir}`)
  }
  const infoPath = path.join(distDir, 'build-info.json')
  if (!fs.existsSync(infoPath)) {
    return { version: '0.0.0', web_commit: 'unknown' }
  }
  const info = JSON.parse(fs.readFileSync(infoPath, 'utf8'))
  return {
    version: typeof info.version === 'string' && info.version ? info.version : '0.0.0',
    web_commit:
      typeof info.web_commit === 'string' && info.web_commit ? info.web_commit : 'unknown',
  }
}

function handleUninstall(harnessHome, dryRun) {
  const configPath = path.join(harnessHome, 'config.json')
  const backupPath = path.join(harnessHome, 'config.json.minar-ui.bak')
  if (!fs.existsSync(configPath)) {
    console.log(`No config.json found at ${configPath}; official WebUI is already active.`)
    return
  }
  const cfg = readJsonObject(configPath)
  if (!Object.hasOwn(cfg, 'web_dist')) {
    console.log(`"web_dist" is not set in ${configPath}; nothing to remove.`)
    return
  }
  delete cfg.web_dist
  writeJsonAtomic(configPath, cfg, backupPath, dryRun)
  console.log(`Removed "web_dist" from ${configPath}. Official built-in WebUI restored.`)
}

function handleRollback(harnessHome, dryRun) {
  const configPath = path.join(harnessHome, 'config.json')
  const backupPath = path.join(harnessHome, 'config.json.minar-ui.bak')
  if (!fs.existsSync(backupPath)) {
    throw new Error(`Backup not found: ${backupPath}`)
  }
  const backupObj = readJsonObject(backupPath)
  writeJsonAtomic(configPath, backupObj, null, dryRun)
  console.log(`Restored ${configPath} from ${backupPath}.`)
}

function handlePortableInstall(srcDist, portableDir, dryRun) {
  const targetDist = path.join(path.resolve(portableDir), 'web-minar-ui')
  copyDirAtomic(srcDist, targetDist, dryRun)
  const psLauncher = path.join(path.resolve(portableDir), 'start-minar-ui.ps1')
  const shLauncher = path.join(path.resolve(portableDir), 'start-minar-ui.sh')
  const psScript = [
    'param([Parameter(ValueFromRemainingArguments = $true)][string[]]$ExtraArgs)',
    '$ErrorActionPreference = "Stop"',
    '$Here = Split-Path -Parent $MyInvocation.MyCommand.Path',
    '$Harness = Join-Path $Here "harness.exe"',
    'if (-not (Test-Path $Harness)) { $Harness = "harness" }',
    '$WebDist = Join-Path $Here "web-minar-ui"',
    '& $Harness serve --web-dist $WebDist @ExtraArgs',
    '',
  ].join('\n')
  const shScript = [
    '#!/usr/bin/env sh',
    'set -eu',
    'HERE="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"',
    'HARNESS="$HERE/harness"',
    '[ -x "$HARNESS" ] || HARNESS="harness"',
    'exec "$HARNESS" serve --web-dist "$HERE/web-minar-ui" "$@"',
    '',
  ].join('\n')
  if (dryRun) {
    console.log(`[dry-run] Would write ${psLauncher} and ${shLauncher}`)
    return
  }
  fs.writeFileSync(psLauncher, psScript, 'utf8')
  fs.writeFileSync(shLauncher, shScript, { encoding: 'utf8', mode: 0o755 })
  console.log(`Portable bundle installed at ${targetDist}`)
  console.log(`Launch without touching ~/.harness/config.json: ${psLauncher}`)
}

function main() {
  const opts = parseArgs(process.argv.slice(2))
  if (opts.help) {
    printHelp()
    return
  }

  const harnessHome = path.resolve(opts.harnessHome)
  if (opts.uninstall) {
    handleUninstall(harnessHome, opts.dryRun)
    return
  }
  if (opts.rollback) {
    handleRollback(harnessHome, opts.dryRun)
    return
  }

  const defaultDist = fs.existsSync(path.join(process.cwd(), 'dist', 'index.html'))
    ? path.join(process.cwd(), 'dist')
    : path.resolve(__dirname, '../dist')
  const srcDist = path.resolve(opts.bundle || defaultDist)
  const info = readBuildInfo(srcDist)
  const verifiedCount = verifySiblingChecksums(srcDist)
  if (verifiedCount > 0) {
    console.log(`Verified SHA-256 for ${verifiedCount} bundle files.`)
  }

  if (opts.portableDir) {
    handlePortableInstall(srcDist, opts.portableDir, opts.dryRun)
    return
  }

  const shortCommit = info.web_commit.slice(0, 8)
  const bundleName = `minar-ui-v${info.version}-${shortCommit}`
  const destDist = path.join(harnessHome, 'web-bundles', bundleName)
  copyDirAtomic(srcDist, destDist, opts.dryRun)

  const configPath = path.join(harnessHome, 'config.json')
  const backupPath = path.join(harnessHome, 'config.json.minar-ui.bak')
  const cfg = readJsonObject(configPath)
  cfg.web_dist = toForwardPath(destDist)
  writeJsonAtomic(configPath, cfg, backupPath, opts.dryRun)

  console.log(`Installed Minar UI v${info.version} (${shortCommit}) -> ${destDist}`)
  console.log(`Updated ${configPath} ("web_dist": "${cfg.web_dist}")`)
  console.log('To restore official built-in WebUI: node scripts/install-bundle.mjs --uninstall')
}

main()
