// Pure browser fixture using an in-memory controller. Never calls the real harness or account services.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { createServer } from 'vite'

const SCREENSHOT_DIR =
  process.env.E2E_SCREENSHOT_DIR ?? path.join(os.tmpdir(), 'minar-ui-mobile-settings')
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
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

async function removeDirWithRetry(dir) {
  const absolute = path.resolve(dir)
  if (
    path.dirname(absolute) !== path.resolve(os.tmpdir()) ||
    !path.basename(absolute).startsWith('minar-ui-cdp-profile-')
  ) {
    throw new Error('Refusing to remove a directory outside the temporary browser profile')
  }
  for (let i = 0; i < 6; i++) {
    try {
      fs.rmSync(absolute, { recursive: true, force: true })
      return
    } catch {
      await sleep(200)
    }
  }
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

async function waitForPageTargetWsUrl(debugPort) {
  const deadline = Date.now() + 20_000
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`http://127.0.0.1:${debugPort}/json/list`)
      if (res.ok) {
        const targets = await res.json()
        const page = targets.find((t) => t.type === 'page' && t.webSocketDebuggerUrl)
        if (page) return page.webSocketDebuggerUrl
      }
    } catch {
      // retry
    }
    await sleep(120)
  }
  throw new Error(`CDP target did not appear on port ${debugPort}`)
}

async function openCdpSession(wsUrl) {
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
      const entry = pending.get(msg.id)
      if (!entry) return
      pending.delete(msg.id)
      if (msg.error) entry.reject(new Error(`${entry.method}: ${msg.error.message}`))
      else entry.resolve(msg.result ?? {})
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
      const desc = res.exceptionDetails.exception?.description ?? res.exceptionDetails.text
      throw new Error(`Page eval failed: ${desc}`)
    }
    return res.result?.value
  }

  const waitFor = async (expression, timeoutMs = 20_000, label = 'condition') => {
    const deadline = Date.now() + timeoutMs
    while (Date.now() < deadline) {
      const val = await evalJs(expression)
      if (val) return val
      await sleep(120)
    }
    const diag = await evalJs(`(() => {
      const tl = document.querySelector('[data-testid="timeline-list"]');
      const ci = document.querySelector('[data-testid="composer-input"]');
      const sb = document.querySelector('[data-testid="composer-send-btn"]');
      return {
        title: document.title,
        text: (document.body?.textContent ?? "").slice(0, 400),
        composerVal: ci ? ci.value : null,
        sendDisabled: sb ? sb.disabled : null,
        timelineRect: tl ? tl.getBoundingClientRect() : null,
        timelineHtml: tl ? tl.innerHTML.slice(0, 300) : null,
      };
    })()`).catch(() => ({}))
    throw new Error(`Timed out waiting for ${label}. Page state: ${JSON.stringify(diag)}`)
  }

  const clickSelector = async (selector, timeoutMs = 15_000) => {
    const sel = JSON.stringify(selector)
    const rect = await waitFor(
      `(() => {
        const el = document.querySelector(${sel});
        if (!el || el.disabled) return null;
        el.scrollIntoView({ block: 'center', inline: 'center' });
        const r = el.getBoundingClientRect();
        return r.width > 0 && r.height > 0 ? { x: r.left + r.width / 2, y: r.top + r.height / 2 } : null;
      })()`,
      timeoutMs,
      `clickable ${selector}`,
    )
    await send('Input.dispatchMouseEvent', {
      type: 'mouseMoved',
      x: rect.x,
      y: rect.y,
    })
    await send('Input.dispatchMouseEvent', {
      type: 'mousePressed',
      x: rect.x,
      y: rect.y,
      button: 'left',
      clickCount: 1,
    })
    await send('Input.dispatchMouseEvent', {
      type: 'mouseReleased',
      x: rect.x,
      y: rect.y,
      button: 'left',
      clickCount: 1,
    })
  }

  const fillSelector = async (selector, text) => {
    await clickSelector(selector)
    const sel = JSON.stringify(selector)
    await evalJs(`(() => {
      const el = document.querySelector(${sel});
      if (!el) throw new Error('Missing input ' + ${sel});
      el.focus();
      const proto = el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
      const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
      if (setter) setter.call(el, '');
      el.dispatchEvent(new Event('input', { bubbles: true }));
    })()`)
    await send('Input.insertText', { text })
  }

  const setViewport = async (width, height, mobile = false) => {
    await send('Emulation.setDeviceMetricsOverride', {
      width,
      height,
      deviceScaleFactor: 2,
      mobile,
    })
  }

  const screenshot = async (filename) => {
    fs.mkdirSync(SCREENSHOT_DIR, { recursive: true })
    const outPath = path.join(SCREENSHOT_DIR, filename)
    const res = await send('Page.captureScreenshot', { format: 'png' })
    fs.writeFileSync(outPath, Buffer.from(res.data, 'base64'))
    console.log(`[e2e] Saved screenshot: ${outPath}`)
    return outPath
  }

  return {
    send,
    on,
    evalJs,
    waitFor,
    clickSelector,
    fillSelector,
    setViewport,
    screenshot,
    close: () => ws.close(),
  }
}

async function launchBrowserCdp() {
  const debugPort = await freePort()
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'minar-ui-cdp-profile-'))
  const proc = spawn(
    findBrowserExecutable(),
    [
      '--headless=new',
      '--no-sandbox',
      '--disable-gpu',
      '--disable-extensions',
      '--no-first-run',
      '--no-default-browser-check',
      `--remote-debugging-port=${debugPort}`,
      `--user-data-dir=${profileDir}`,
      '--window-size=1366,880',
      'about:blank',
    ],
    { stdio: 'ignore' },
  )
  const wsUrl = await waitForPageTargetWsUrl(debugPort)
  const cdp = await openCdpSession(wsUrl)
  return {
    cdp,
    close: async () => {
      try {
        cdp.close()
      } catch {
        // ignore
      }
      await stopChild(proc)
      await removeDirWithRetry(profileDir)
    },
  }
}

const server = await createServer({
  root: fileURLToPath(new URL('../..', import.meta.url)),
  server: { host: '127.0.0.1', port: 0, watch: null, hmr: false },
})
const browser = await launchBrowserCdp()
try {
  await server.listen()
  const url = `http://127.0.0.1:${server.httpServer.address().port}/src/tests/fixtures/settings-mobile.html`
  const { cdp } = browser
  await cdp.send('Page.enable')
  await cdp.send('Runtime.enable')
  await cdp.setViewport(390, 844, true)
  await cdp.send('Page.navigate', { url })
  await cdp.waitFor('Boolean(window.mockSection)', 20000, 'mock mount')
  const audit = async (w, label) => {
    const report = await cdp.evalJs(
      `(() => {const width=innerWidth;const root=document.querySelector('.settings-scroll');const bad=Array.from(document.querySelectorAll('.settings-inner button,.settings-inner input,.settings-inner textarea,.settings-inner select,.settings-inner [role=switch],.settings-inner .settings-card,.settings-inner .row,.settings-inner .alt-native-appearance section,.alt-stock-portal .popover,.alt-stock-portal button,.alt-stock-portal input,.settings-savebar,.settings-savebar button,.dialog,.dialog button')).filter(e=>{const r=e.getBoundingClientRect();return r.width>0&&r.height>0&& (r.left < -1 || r.right>width+1)}).map(e=>({cl:e.className,tag:e.tagName,width:Math.round(e.getBoundingClientRect().width),right:Math.round(e.getBoundingClientRect().right),text:e.textContent?.slice(0,30)}));return {scroll:root.scrollWidth,client:root.clientWidth,bad:bad.slice(0,10)}})()`,
    )
    console.log(w, label, JSON.stringify(report))
    assert.ok(
      report.scroll <= report.client + 1 && report.bad.length === 0,
      `${w}px ${label} has horizontal overflow: ${JSON.stringify(report)}`,
    )
  }
  const section = async (sec) => {
    await cdp.evalJs(`window.mockSection('${sec}')`)
    await sleep(250)
  }
  if (process.argv.includes('--locale-only')) {
    const reason = 'The quota of the subscription is not known yet; it is read after a Claude turn'
    const assertCopy = async (language, expected) => {
      assert.equal(await cdp.evalJs('window.mockLocale'), language)
      await section('appearance')
      await cdp.waitFor(
        `document.querySelector('[data-testid="settings-card-custom-theme"]').textContent.includes(${JSON.stringify(expected.theme)})`,
        5000,
        'native theme locale',
      )
      assert.ok(
        await cdp.evalJs(
          `Array.from(document.querySelectorAll('.settings-card-title')).some(e=>e.textContent===${JSON.stringify(expected.language)})`,
        ),
        'shared language control localized',
      )
      assert.equal(
        await cdp.evalJs(
          `document.querySelector('[data-testid="settings-nav-appearance"]').textContent.trim()`,
        ),
        expected.nav,
      )
      await cdp.evalJs('window.mockSidebar(true)')
      await cdp.waitFor(
        `Boolean(document.querySelector('[data-testid="session-origin-auto"]'))`,
        5000,
        'automatic origin marker',
      )
      assert.equal(
        await cdp.evalJs(
          `document.querySelector('[data-testid="session-origin-auto"]').textContent.trim()`,
        ),
        expected.automatic,
      )
      assert.equal(
        await cdp.evalJs(
          `document.querySelector('[data-testid="session-origin-makefun"]').textContent.trim()`,
        ),
        expected.automatic,
      )
      assert.equal(
        await cdp.evalJs(
          `Boolean(document.querySelector('[data-testid="session-origin-manual"]'))`,
        ),
        false,
      )
      await cdp.clickSelector('[data-testid="sidebar-quota-trigger"]')
      await cdp.waitFor(
        `document.body.textContent.includes(${JSON.stringify(expected.quota)})`,
        5000,
        'quota message locale',
      )
      if (language === 'zh')
        assert.equal(
          await cdp.evalJs(`document.body.textContent.includes(${JSON.stringify(reason)})`),
          false,
        )
      await cdp.screenshot(`sidebar-${language}-mobile.png`)
      await cdp.evalJs('window.mockSidebar(false)')
      await section('appearance')
    }
    const changeLanguage = async (code) => {
      // The existing shared Settings draft and global Save bar own the persistence.
      const label = code === 'en' ? 'English' : '中文'
      await cdp.evalJs(
        `Array.from(document.querySelectorAll('button[role=radio]')).find(e=>e.textContent.trim()===${JSON.stringify(label)}).click()`,
      )
      await cdp.clickSelector('.settings-savebar .btn-primary')
      await cdp.waitFor(
        `window.mockLocale===${JSON.stringify(code)}`,
        12000,
        'locale reloaded after save',
      )
      assert.equal(await cdp.evalJs('localStorage.getItem("minar.language")'), code)
    }
    await assertCopy('zh', {
      theme: '自定义主题色调',
      language: '语言',
      nav: '外观与通用',
      automatic: '自动',
      quota: '尚未取得订阅额度',
    })
    await changeLanguage('en')
    await assertCopy('en', {
      theme: 'Custom theme colors',
      language: 'Language',
      nav: 'Appearance and general',
      automatic: 'Automatic',
      quota: reason,
    })
    await changeLanguage('zh')
    await assertCopy('zh', {
      theme: '自定义主题色调',
      language: '语言',
      nav: '外观与通用',
      automatic: '自动',
      quota: '尚未取得订阅额度',
    })
    assert.equal(await cdp.evalJs('window.mockCalls.length'), 0)
    console.log(
      'PASS: fresh Chinese locale, English save/reload, Chinese round trip; localized native/shared settings, automatic markers for both origins and unknown quota on mobile.',
    )
  } else {
    // Native appearance's expanded editor and wallpaper controls use only synthetic local image bytes.
    await cdp.evalJs(
      `(async()=>{window.mockTheme.setCustomThemeEnabled(true);const c=document.createElement('canvas');c.width=320;c.height=180;c.getContext('2d').fillRect(0,0,320,180);const blob=await new Promise(r=>c.toBlob(r,'image/png'));await window.mockTheme.setWallpaperFile(new File([blob],'test.png',{type:'image/png'}))})()`,
    )
    for (const w of [320, 360, 390, 430]) {
      await cdp.setViewport(w, 844, true)
      for (const sec of [
        'features',
        'tiers',
        'providers',
        'devices',
        'appearance',
        'advanced',
        'decision',
        'mcp',
      ]) {
        await section(sec)
        await audit(w, sec)
        if (w === 320 || w === 390) await cdp.screenshot(`${w}-${sec}.png`)
      }
      await section('tiers')
      await cdp.clickSelector('.pool-trigger')
      await cdp.waitFor(
        'Boolean(document.querySelector(".pool-popover .pool-item"))',
        5000,
        'model pool',
      )
      await audit(w, 'model pool open')
      await cdp.screenshot(`${w}-model-pool.png`)
      await cdp.evalJs(`document.querySelector('.pool-trigger').click()`)
      await section('providers')
      await cdp.clickSelector('.provider-card [aria-expanded="false"]')
      await cdp.waitFor('Boolean(document.querySelector(".provider-form"))', 5000, 'provider edit')
      await audit(w, 'provider edit')
      await cdp.screenshot(`${w}-provider-edit.png`)
      await cdp.clickSelector('.provider-card [aria-expanded="true"]')
      await section('mcp')
      await cdp.evalJs(`document.querySelector('[data-mcp-server] details').open=true`)
      await audit(w, 'MCP expanded')
      await cdp.screenshot(`${w}-mcp-expanded.png`)
      await section('decision')
      await cdp.clickSelector('.settings-head-actions .btn-primary')
      await audit(w, 'automation new task')
      await cdp.screenshot(`${w}-automation-form.png`)
      await section('advanced')
      await cdp.clickSelector('.settings-card button[role="switch"]')
      await audit(w, 'dirty save bar')
      await cdp.screenshot(`${w}-savebar.png`)
      await cdp.clickSelector('.settings-savebar .btn-secondary')
      await section('devices')
      await cdp.clickSelector('.settings-card .btn-danger-ghost')
      await cdp.waitFor('Boolean(document.querySelector(".dialog"))', 5000, 'logout confirm')
      await audit(w, 'logout confirmation')
      await cdp.screenshot(`${w}-dialog.png`)
      await cdp.clickSelector('.dialog .btn-secondary')
    }
    assert.equal(
      await cdp.evalJs('window.mockCalls.length'),
      0,
      'read-only layout tests and discarded drafts did not mutate settings',
    )
    console.log(
      'PASS: 56 layout checks across four mobile viewports; fully mocked controller, no external service.',
    )
  }
} finally {
  await browser.close()
  await server.close()
}
