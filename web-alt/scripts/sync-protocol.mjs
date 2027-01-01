/**
 * Syncs the pure-TypeScript Minar wire/state/protocol closure from an upstream
 * Minar checkout into `src/protocol/`, so `minar-ui` stays 100% decoupled from
 * the upstream Rust repository while retaining Node-runnable unit tests.
 *
 * Usage:
 *   node scripts/sync-protocol.mjs <path-to-minar-repo>
 */
import { execFileSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const REPO_ROOT = path.resolve(__dirname, '..')
const args = process.argv.slice(2)
const minarPath = path.resolve(
  args.find((a) => !a.startsWith('--')) ?? path.resolve(REPO_ROOT, '../minar'),
)

const webSrcRoot = path.join(minarPath, 'web', 'src')
const targetSrc = path.join(REPO_ROOT, 'src')
const targetProtocol = path.join(targetSrc, 'protocol')
const targetFixtures = path.join(targetSrc, 'tests', 'fixtures')

if (!fs.existsSync(webSrcRoot)) {
  console.error(`Upstream web/src not found at: ${webSrcRoot}`)
  process.exit(1)
}

const IMPORT_RE = /(?:import|export)\s+(?:type\s+)?(?:[^"']*?\s+from\s+)?["']([^"']+)["']/g

function walkCode(dir) {
  const out = []
  if (!fs.existsSync(dir)) return out
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === 'dist' || entry.name === 'node_modules') continue
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) out.push(...walkCode(full))
    else if (/\.(ts|tsx|mjs)$/.test(entry.name)) out.push(full)
  }
  return out
}

// 1. Discover exact protocol entrypoints referenced by src/ (excluding src/protocol/)
const roots = new Set()
const protocolPrefix = `${targetProtocol}${path.sep}`
for (const file of walkCode(targetSrc)) {
  if (file.startsWith(protocolPrefix)) continue
  const content = fs.readFileSync(file, 'utf8')
  for (const match of content.matchAll(IMPORT_RE)) {
    const spec = match[1]
    if (!spec.includes('/protocol/')) continue
    const idx = spec.indexOf('/protocol/')
    const relInWeb = spec.slice(idx + '/protocol/'.length)
    let abs = path.join(webSrcRoot, relInWeb)
    if (!fs.existsSync(abs) && fs.existsSync(`${abs}.ts`)) abs = `${abs}.ts`
    if (fs.existsSync(abs)) roots.add(abs)
  }
}

// 2. Walk transitive pure-TS closure inside upstream web/src/
const closure = new Set(roots)
const queue = [...roots]
while (queue.length > 0) {
  const cur = queue.shift()
  const content = fs.readFileSync(cur, 'utf8')
  for (const match of content.matchAll(IMPORT_RE)) {
    const spec = match[1]
    if (!spec.startsWith('.')) continue
    let abs = path.resolve(path.dirname(cur), spec)
    if (!fs.existsSync(abs) && fs.existsSync(`${abs}.ts`)) abs = `${abs}.ts`
    if (!fs.existsSync(abs) && fs.existsSync(`${abs}.tsx`)) abs = `${abs}.tsx`
    if (abs.startsWith(webSrcRoot) && fs.existsSync(abs) && !closure.has(abs)) {
      closure.add(abs)
      queue.push(abs)
    }
  }
}

const SOLID_SHIM = `type Accessor<T> = () => T;
function createSignal<T>(initial: T): [Accessor<T>, (next: T | ((prev: T) => T)) => T] {
  let current = initial;
  return [
    () => current,
    (next) => {
      current = typeof next === "function" ? (next as (prev: T) => T)(current) : next;
      return current;
    },
  ];
}
`

// 3. Write vendored src/protocol/ cleanly (keeping protocol tests runnable in plain Node)
fs.rmSync(targetProtocol, { recursive: true, force: true })
const sortedFiles = [...closure].map((p) => path.relative(webSrcRoot, p).replace(/\\/g, '/')).sort()
for (const rel of sortedFiles) {
  const srcFile = path.join(webSrcRoot, rel)
  const dstFile = path.join(targetProtocol, rel)
  fs.mkdirSync(path.dirname(dstFile), { recursive: true })
  let text = fs.readFileSync(srcFile, 'utf8')
  if (text.includes('from "solid-js"')) {
    text = text.replace(/^import\s+\{[^}]*\}\s+from\s+"solid-js";\r?\n/m, SOLID_SHIM)
  }
  fs.writeFileSync(dstFile, text, 'utf8')
}

// 4. Copy the 2 pure replay test fixtures into src/tests/fixtures/
fs.mkdirSync(targetFixtures, { recursive: true })
const fix1 = path.join(minarPath, 'web', 'test', 'fixtures', 'streaming-reasoning-run-33.json')
const fix2 = path.join(minarPath, 'web', 'test', 'helpers', 'longSession.ts')
if (fs.existsSync(fix1)) {
  fs.copyFileSync(fix1, path.join(targetFixtures, 'streaming-reasoning-run-33.json'))
}
if (fs.existsSync(fix2)) {
  const rawLong = fs.readFileSync(fix2, 'utf8').replaceAll('../../src/', '../../protocol/')
  fs.writeFileSync(path.join(targetFixtures, 'longSession.ts'), rawLong, 'utf8')
}

let upstreamCommit = 'unknown'
try {
  upstreamCommit = execFileSync('git', ['-C', minarPath, 'rev-parse', '--short', 'HEAD'], {
    encoding: 'utf8',
  }).trim()
} catch {
  // Ignore when syncing from an extracted release archive
}

const metaJson = JSON.stringify(
  {
    upstreamCommit,
    syncedAt: new Date().toISOString(),
    fileCount: sortedFiles.length,
  },
  null,
  2,
)
fs.writeFileSync(path.join(targetProtocol, '.upstream-rev.json'), `${metaJson}\n`, 'utf8')

console.log(
  `Synced ${sortedFiles.length} pure-TS protocol files from ${minarPath} (${upstreamCommit}) into src/protocol/`,
)
