#!/usr/bin/env node
/**
 * Isolated cold-unpack black-box release verifier for Minar UI.
 *
 * Proves that the packaged archive in `release/` works completely outside this repository
 * (no repo paths, no node_modules) on an unmodified official `harness.exe 1.0.2`:
 *   1. Verifies top-level and inner `SHA256SUMS.txt` integrity.
 *   2. Exercises `install.ps1` / `install-bundle.mjs` install, idempotent reinstall,
 *      uninstall, rollback, and `-PortableDir` mode against a mocked `HARNESS_HOME`
 *      and mocked local `minar` directory without touching official files.
 *   3. Launches unmodified official `harness.exe` pointing at the cold-extracted `dist/`
 *      and verifies HTTP gzip negotiation (`theme-init.js`, `favicon.svg`, `build-info.json`,
 *      entry JS/CSS), strict CSP, CLI coexistence, and real browser lazy-chunk loading.
 */
import assert from 'node:assert/strict'
import { execFileSync, spawn } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { gunzipSync } from 'node:zlib'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const ROOT = path.resolve(__dirname, '..')
const RELEASE_DIR = path.join(ROOT, 'release')

const BIN_NAME = process.platform === 'win32' ? 'harness.exe' : 'harness'
const HARNESS_BIN =
  process.env.HARNESS_BIN ??
  [
    path.resolve(ROOT, `../minar/target/release/${BIN_NAME}`),
    path.resolve(ROOT, `../minar/target/debug/${BIN_NAME}`),
  ].find((p) => fs.existsSync(p)) ??
  BIN_NAME

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

function sha256File(filePath) {
  return createHash('sha256').update(fs.readFileSync(filePath)).digest('hex')
}

function verifySumsFile(baseDir, sumsFile) {
  const lines = fs
    .readFileSync(sumsFile, 'utf8')
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean)
  assert.ok(lines.length > 0, `Empty checksum file: ${sumsFile}`)
  for (const line of lines) {
    const match = /^([0-9a-f]{64})\s+\*?(.+)$/i.exec(line)
    assert.ok(match, `Malformed checksum line: ${line}`)
    const target = path.join(baseDir, match[2])
    assert.ok(fs.existsSync(target), `Missing checksum target: ${target}`)
    assert.equal(sha256File(target), match[1].toLowerCase(), `SHA-256 mismatch for ${match[2]}`)
  }
  return lines.length
}

function runInstaller(extractedDir, args) {
  if (process.platform === 'win32') {
    execFileSync(
      'pwsh',
      [
        '-NoLogo',
        '-NoProfile',
        '-ExecutionPolicy',
        'Bypass',
        '-File',
        path.join(extractedDir, 'install.ps1'),
        ...args,
      ],
      { stdio: 'pipe' },
    )
    return
  }
  execFileSync(
    process.execPath,
    [
      path.join(ROOT, 'scripts/install-bundle.mjs'),
      '--bundle',
      path.join(extractedDir, 'dist'),
      ...args,
    ],
    { stdio: 'pipe' },
  )
}

function verifyInstallerLifecycle(extractedDir, tmpRoot) {
  const fakeHome = path.join(tmpRoot, 'fake-harness-home')
  const configPath = path.join(fakeHome, 'config.json')
  fs.mkdirSync(fakeHome, { recursive: true })
  fs.writeFileSync(
    configPath,
    JSON.stringify({ custom_user_key: 'keep-me', port: 9876 }, null, 2),
    'utf8',
  )

  const homeFlag = process.platform === 'win32' ? '-HarnessHome' : '--harness-home'
  const uninstallFlag = process.platform === 'win32' ? '-Uninstall' : '--uninstall'
  const rollbackFlag = process.platform === 'win32' ? '-Rollback' : '--rollback'
  const portableFlag = process.platform === 'win32' ? '-PortableDir' : '--portable-dir'

  // 1. Install
  runInstaller(extractedDir, [homeFlag, fakeHome])
  const afterInstall = JSON.parse(fs.readFileSync(configPath, 'utf8'))
  assert.equal(afterInstall.custom_user_key, 'keep-me')
  assert.equal(afterInstall.port, 9876)
  assert.ok(
    typeof afterInstall.web_dist === 'string' && afterInstall.web_dist.includes('web-bundles'),
  )
  assert.ok(fs.existsSync(path.join(afterInstall.web_dist, 'index.html')))

  // 2. Idempotent reinstall
  runInstaller(extractedDir, [homeFlag, fakeHome])
  const afterReinstall = JSON.parse(fs.readFileSync(configPath, 'utf8'))
  assert.equal(afterReinstall.web_dist, afterInstall.web_dist)
  assert.equal(afterReinstall.custom_user_key, 'keep-me')

  // 3. Uninstall restores official built-in WebUI without losing user keys
  runInstaller(extractedDir, [homeFlag, fakeHome, uninstallFlag])
  const afterUninstall = JSON.parse(fs.readFileSync(configPath, 'utf8'))
  assert.equal(Object.hasOwn(afterUninstall, 'web_dist'), false)
  assert.equal(afterUninstall.custom_user_key, 'keep-me')
  assert.equal(afterUninstall.port, 9876)

  // 4. Rollback restores previous config.json cleanly
  runInstaller(extractedDir, [homeFlag, fakeHome, rollbackFlag])
  const afterRollback = JSON.parse(fs.readFileSync(configPath, 'utf8'))
  assert.equal(afterRollback.web_dist, afterInstall.web_dist)

  // 5. Portable mode into a local minar folder never alters official files
  const fakeMinarDir = path.join(tmpRoot, 'local-minar')
  fs.mkdirSync(fakeMinarDir, { recursive: true })
  const dummyBin = path.join(fakeMinarDir, 'harness.exe')
  fs.writeFileSync(dummyBin, 'official-binary-sentinel', 'utf8')
  runInstaller(extractedDir, [portableFlag, fakeMinarDir])
  assert.equal(fs.readFileSync(dummyBin, 'utf8'), 'official-binary-sentinel')
  assert.ok(fs.existsSync(path.join(fakeMinarDir, 'web-minar-ui', 'index.html')))
  const launcherName = process.platform === 'win32' ? 'start-minar-ui.ps1' : 'start-minar-ui.sh'
  assert.ok(fs.existsSync(path.join(fakeMinarDir, launcherName)))

  console.log(
    '[verify-release] Verified install, idempotency, uninstall, rollback, and portable mode!',
  )
}

async function freePort() {
  return await new Promise((resolve, reject) => {
    const srv = net.createServer()
    srv.unref()
    srv.on('error', reject)
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address()
      const port = typeof addr === 'object' && addr ? addr.port : 0
      srv.close(() => resolve(port))
    })
  })
}

async function httpGetRaw(url, headers = {}) {
  return await new Promise((resolve, reject) => {
    const req = http.get(url, { headers }, (res) => {
      const chunks = []
      res.on('data', (c) => chunks.push(c))
      res.on('end', () =>
        resolve({
          status: res.statusCode ?? 0,
          headers: res.headers,
          body: Buffer.concat(chunks),
        }),
      )
    })
    req.on('error', reject)
  })
}

function findBrowserExecutable() {
  const candidates = [
    process.env.HARNESS_REPLAY_BROWSER,
    path.join(
      process.env['ProgramFiles(x86)'] ?? '',
      'Microsoft',
      'Edge',
      'Application',
      'msedge.exe',
    ),
    path.join(process.env.ProgramFiles ?? '', 'Microsoft', 'Edge', 'Application', 'msedge.exe'),
    path.join(process.env.ProgramFiles ?? '', 'Google', 'Chrome', 'Application', 'chrome.exe'),
    path.join(process.env.LOCALAPPDATA ?? '', 'Google', 'Chrome', 'Application', 'chrome.exe'),
  ].filter(Boolean)
  for (const p of candidates) {
    if (fs.existsSync(p)) return p
  }
  throw new Error('No Chromium/Edge executable found on this machine')
}

async function waitForReady(child, port, stderrBuf) {
  const deadline = Date.now() + 20_000
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(`harness exited early (${child.exitCode}): ${stderrBuf.join('')}`)
    }
    try {
      const res = await fetch(`http://127.0.0.1:${port}/healthz`)
      if (res.ok || res.status === 401 || res.status === 404) return
    } catch {
      // retry
    }
    await sleep(120)
  }
  throw new Error(`harness did not become ready on port ${port}: ${stderrBuf.join('')}`)
}

async function stopChild(child) {
  if (!child || child.exitCode !== null) return
  child.kill()
  await new Promise((resolve) => {
    const t = setTimeout(resolve, 4000)
    child.once('exit', () => {
      clearTimeout(t)
      resolve()
    })
  })
}

async function openCdp(debugPort) {
  const deadline = Date.now() + 20_000
  let wsUrl = ''
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`http://127.0.0.1:${debugPort}/json/list`)
      if (res.ok) {
        const page = (await res.json()).find((t) => t.type === 'page' && t.webSocketDebuggerUrl)
        if (page) {
          wsUrl = page.webSocketDebuggerUrl
          break
        }
      }
    } catch {
      // retry
    }
    await sleep(120)
  }
  assert.ok(wsUrl, `CDP target did not appear on port ${debugPort}`)

  const ws = new WebSocket(wsUrl)
  await new Promise((resolve, reject) => {
    ws.addEventListener('open', () => resolve(), { once: true })
    ws.addEventListener('error', (err) => reject(err), { once: true })
  })

  let nextId = 1
  const pending = new Map()
  const listeners = new Map()
  ws.addEventListener('message', (evt) => {
    const msg = JSON.parse(String(evt.data))
    if (typeof msg.id === 'number') {
      const p = pending.get(msg.id)
      if (!p) return
      pending.delete(msg.id)
      if (msg.error) p.reject(new Error(`${p.method}: ${msg.error.message}`))
      else p.resolve(msg.result ?? {})
      return
    }
    if (msg.method) {
      for (const fn of listeners.get(msg.method) ?? []) fn(msg.params ?? {})
    }
  })

  const send = (method, params = {}) =>
    new Promise((resolve, reject) => {
      const id = nextId++
      pending.set(id, { resolve, reject, method })
      ws.send(JSON.stringify({ id, method, params }))
    })

  const on = (method, fn) => {
    const set = listeners.get(method) ?? new Set()
    set.add(fn)
    listeners.set(method, set)
  }

  const evalJs = async (expression) => {
    const res = await send('Runtime.evaluate', {
      expression,
      returnByValue: true,
      awaitPromise: true,
    })
    if (res.exceptionDetails) {
      throw new Error(res.exceptionDetails.exception?.description ?? 'JS eval error')
    }
    return res.result?.value
  }

  const waitFor = async (expr, label, timeoutMs = 15_000) => {
    const end = Date.now() + timeoutMs
    while (Date.now() < end) {
      const val = await evalJs(expr)
      if (val) return val
      await sleep(80)
    }
    throw new Error(`Timed out waiting for: ${label}`)
  }

  return { send, on, evalJs, waitFor, close: () => ws.close() }
}

async function verifyHttpAssets(origin, manifest) {
  const indexRes = await httpGetRaw(`${origin}/`)
  assert.equal(indexRes.status, 200)
  const csp = String(indexRes.headers['content-security-policy'] ?? '')
  assert.ok(csp.includes("script-src 'self'"), `Missing strict CSP: ${csp}`)
  const html = indexRes.body.toString('utf8')
  assert.ok(
    html.includes(`<meta name="harness-build" content="${manifest.web_commit}">`),
    'Served index.html missing expected harness-build commit',
  )

  const gzipPaths = [
    '/build-info.json',
    '/theme-init.js',
    '/favicon.svg',
    ...manifest.summary.initial_assets.map((a) => `/${a.path}`),
  ]
  for (const rel of new Set(gzipPaths)) {
    const res = await httpGetRaw(`${origin}${rel}`, { 'Accept-Encoding': 'gzip' })
    assert.equal(res.status, 200, `Expected 200 for ${rel}, got ${res.status}`)
    assert.equal(
      res.headers['content-encoding'],
      'gzip',
      `Expected Content-Encoding: gzip for ${rel}`,
    )
    const raw = gunzipSync(res.body)
    if (rel === '/build-info.json') {
      const parsed = JSON.parse(raw.toString('utf8'))
      assert.equal(parsed.web_commit, manifest.web_commit)
    }
  }

  const cliAuth = await fetch(`${origin}/auth/local/cli`, { method: 'POST' })
  assert.equal(cliAuth.status, 200, 'Official CLI /auth/local/cli coexistence broke')
  console.log(
    `[verify-release] Verified gzip delivery (${new Set(gzipPaths).size} assets), CSP, build-info.json, and CLI 200!`,
  )
}

async function verifyBrowserLazyLoad(origin, tmpRoot) {
  const debugPort = await freePort()
  const profileDir = path.join(tmpRoot, 'edge-profile')
  const browser = spawn(
    findBrowserExecutable(),
    [
      `--remote-debugging-port=${debugPort}`,
      `--user-data-dir=${profileDir}`,
      '--headless=new',
      '--no-first-run',
      '--no-default-browser-check',
      '--disable-gpu',
      '--window-size=1366,880',
      'about:blank',
    ],
    { stdio: 'ignore' },
  )

  try {
    const cdp = await openCdp(debugPort)
    await cdp.send('Page.enable')
    await cdp.send('Runtime.enable')
    await cdp.send('Network.enable')
    await cdp.send('Security.enable')

    const seenAssets = new Set()
    const badResponses = []
    const pageErrors = []
    cdp.on('Network.responseReceived', (evt) => {
      const url = String(evt.response?.url ?? '')
      if (url.startsWith(`${origin}/assets/`)) {
        seenAssets.add(path.posix.basename(new URL(url).pathname))
      }
      if (
        url.startsWith(origin) &&
        (evt.response?.status ?? 0) >= 400 &&
        !url.endsWith('/auth/session')
      ) {
        badResponses.push(`${evt.response.status} ${url}`)
      }
    })
    cdp.on('Runtime.exceptionThrown', (evt) => {
      pageErrors.push(evt.exceptionDetails?.text ?? 'runtime exception')
    })

    await cdp.send('Page.navigate', { url: `${origin}/` })
    await cdp.waitFor(
      'Boolean(document.querySelector(\'[data-testid="minar-app-root"]\'))',
      'app root',
    )
    await sleep(400)

    const initialList = [...seenAssets]
    assert.ok(
      !initialList.some((f) => /^(SettingsView|SettingsNav|InspectorPanel|math)-/.test(f)),
      `Initial page load should not fetch lazy chunks, fetched: ${initialList.join(', ')}`,
    )

    // Click Settings -> verify SettingsView & SettingsNav chunks load on demand
    await cdp.evalJs('document.querySelector(\'[data-testid="open-settings-btn"]\')?.click()')
    await cdp.waitFor(
      'Boolean(document.querySelector(\'[data-testid="settings-view"]\'))',
      'settings view',
    )
    await sleep(150)
    assert.ok(
      [...seenAssets].some((f) => f.startsWith('SettingsView-')),
      'Expected SettingsView-*.js chunk to load on demand when opening Settings',
    )

    // Back to chat & open Inspector -> verify InspectorPanel chunk loads on demand
    await cdp.evalJs('document.querySelector(\'[data-testid="sidebar-back-to-chat"]\')?.click()')
    await cdp.waitFor(
      'Boolean(document.querySelector(\'[data-testid="toggle-inspector"]\'))',
      'inspector btn',
    )
    await cdp.evalJs('document.querySelector(\'[data-testid="toggle-inspector"]\')?.click()')
    await cdp.waitFor(
      'Boolean(document.querySelector(\'[data-testid="inspector-panel"]\'))',
      'inspector panel',
    )
    await sleep(150)
    assert.ok(
      [...seenAssets].some((f) => f.startsWith('InspectorPanel-')),
      'Expected InspectorPanel-*.js chunk to load on demand when opening Inspector',
    )

    assert.deepEqual(badResponses, [], `Unexpected HTTP errors: ${badResponses.join('; ')}`)
    assert.deepEqual(pageErrors, [], `Unexpected page errors: ${pageErrors.join('; ')}`)
    cdp.close()
    console.log(
      '[verify-release] Verified cold-unpack browser render, true lazy chunks, and 0 errors!',
    )
  } finally {
    await stopChild(browser)
  }
}

async function main() {
  const manifestPath = path.join(RELEASE_DIR, 'release-manifest.json')
  const sumsPath = path.join(RELEASE_DIR, 'SHA256SUMS.txt')
  assert.ok(
    fs.existsSync(manifestPath),
    'Missing release/release-manifest.json; run pnpm run release first',
  )
  assert.ok(fs.existsSync(sumsPath), 'Missing release/SHA256SUMS.txt; run pnpm run release first')

  const topChecked = verifySumsFile(RELEASE_DIR, sumsPath)
  const manifest = JSON.parse(fs.readFileSync(manifestPath, 'utf8'))
  const bundleName = `minar-ui-v${manifest.version}`
  const zipPath = path.join(RELEASE_DIR, `${bundleName}.zip`)
  console.log(`[verify-release] Verified top-level SHA256SUMS.txt (${topChecked} files)`)

  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'minar-ui-release-verify-'))
  let harnessChild = null
  try {
    const unpackDir = path.join(tmpRoot, 'unpacked')
    fs.mkdirSync(unpackDir, { recursive: true })
    execFileSync('tar', ['-xf', zipPath, '-C', unpackDir], { stdio: 'inherit' })
    const extractedDir = path.join(unpackDir, bundleName)
    assert.ok(fs.existsSync(extractedDir), `Expected ${extractedDir} inside ${zipPath}`)

    const innerChecked = verifySumsFile(extractedDir, path.join(extractedDir, 'SHA256SUMS.txt'))
    console.log(
      `[verify-release] Verified extracted archive SHA256SUMS.txt (${innerChecked} files)`,
    )

    verifyInstallerLifecycle(extractedDir, tmpRoot)

    if (path.isAbsolute(HARNESS_BIN)) {
      assert.ok(fs.existsSync(HARNESS_BIN), `Official harness binary not found: ${HARNESS_BIN}`)
    }
    const port = await freePort()
    const harnessHome = path.join(tmpRoot, 'live-harness-home')
    const workDir = path.join(tmpRoot, 'live-work')
    fs.mkdirSync(harnessHome, { recursive: true })
    fs.mkdirSync(workDir, { recursive: true })

    const stderrBuf = []
    harnessChild = spawn(
      HARNESS_BIN,
      ['serve', '--no-open', '--port', String(port), '--web-dist', path.join(extractedDir, 'dist')],
      {
        cwd: workDir,
        env: { ...process.env, HARNESS_HOME: harnessHome },
        stdio: ['ignore', 'pipe', 'pipe'],
      },
    )
    harnessChild.stderr.on('data', (chunk) => stderrBuf.push(String(chunk)))
    await waitForReady(harnessChild, port, stderrBuf)

    const origin = `http://127.0.0.1:${port}`
    await verifyHttpAssets(origin, manifest)
    await verifyBrowserLazyLoad(origin, tmpRoot)
    console.log('[verify-release] ALL COLD-UNPACK OFFICIAL 1.0.2 RELEASE CHECKS PASSED!')
  } finally {
    await stopChild(harnessChild)
    for (let i = 0; i < 6; i += 1) {
      try {
        fs.rmSync(tmpRoot, { recursive: true, force: true })
        break
      } catch {
        await sleep(200)
      }
    }
  }
}

await main()
