// Pure browser fixture using an in-memory controller. Never calls the real harness or account services.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import {fileURLToPath} from 'node:url'
import {createServer} from 'vite'
const SCREENSHOT_DIR=process.env.E2E_SCREENSHOT_DIR??path.join(os.tmpdir(),'minar-ui-mobile-timeline')
const sleep=ms=>new Promise(r=>setTimeout(r,ms))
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

async function waitForServerReady(child, port, stderrBuf) {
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

async function removeDirWithRetry(dir) {
  for (let i = 0; i < 6; i++) {
    try {
      fs.rmSync(dir, { recursive: true, force: true })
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




const server=await createServer({root:fileURLToPath(new URL('../..',import.meta.url)),server:{host:'127.0.0.1',port:0,watch:null,hmr:false}})
const browser=await launchBrowserCdp()
try{
 await server.listen()
 const {cdp}=browser
 await cdp.send('Page.enable');await cdp.send('Runtime.enable')
 const errors=[]
 cdp.on('Runtime.exceptionThrown',e=>errors.push(e.exceptionDetails?.exception?.description??e.exceptionDetails?.text))
 await cdp.setViewport(320,844,true)
 await cdp.send('Page.navigate',{url:`http://127.0.0.1:${server.httpServer.address().port}/src/tests/fixtures/timeline-mobile.html`})
 await cdp.waitFor('Boolean(window.mockTimelineCalls)',20000,'mock timeline mount')
 for(const width of [320,390,1366]){
  await cdp.setViewport(width,844,width<640); await sleep(250)
  assert.ok(await cdp.evalJs("document.querySelector('[data-testid=user-row-u]').innerText.includes('Normal user text MUST stay visible')"))
  assert.equal(await cdp.evalJs("document.querySelector('[data-testid=system-notice-toggle]').getAttribute('aria-expanded')"),'false')
  assert.ok(await cdp.evalJs("document.querySelector('[data-testid=system-notice]').getBoundingClientRect().height<65"))
  assert.ok(await cdp.evalJs("document.querySelector('[data-testid=system-notice-toggle]').innerText.includes('额度收尾')"))
  assert.ok(await cdp.evalJs("document.querySelector('[data-testid=user-row-u] [data-testid=message-pinned-mark]')"))
  assert.ok(await cdp.evalJs("document.querySelector('[data-testid=assistant-row-a] [data-testid=message-model-mismatch]')"))
  assert.ok(await cdp.evalJs("document.querySelector('[data-testid=assistant-row-a] [data-testid=message-outcome]').innerText.includes('Synthetic failure reason')"))
  assert.equal(await cdp.evalJs("document.querySelector('[data-testid=user-row-u] [data-testid=message-action-revert]').disabled"),true)
  assert.equal(await cdp.evalJs("document.querySelector('[data-testid=assistant-row-a] [data-testid=message-action-copy]').disabled"),true)
  const attachment=await cdp.evalJs("document.querySelector('[data-testid^=message-attachment]').getAttribute('href')")
  assert.equal(attachment,'/api/sessions/s/attachments/a%2Fmock')
  if(width<640){
   assert.equal(await cdp.evalJs("getComputedStyle(document.querySelector('.timeline-message-actions')).opacity"),'1')
   const table=await cdp.evalJs(`(() => {const e=document.querySelector('.timeline-table-scroll');return {client:e.clientWidth,scroll:e.scrollWidth,x:e.getBoundingClientRect().x,right:e.getBoundingClientRect().right,inner:innerWidth}})()`)
   assert.ok(table.scroll>table.client&&table.x>=0&&table.right<=width+1,JSON.stringify(table))
  }
  await cdp.clickSelector('[data-testid=system-notice-toggle]')
  await cdp.waitFor("document.querySelector('[data-testid=system-notice-toggle]').getAttribute('aria-expanded')==='true'",3000,'notice open')
  assert.ok(await cdp.evalJs("document.querySelector('[data-testid=system-notice]').innerText.includes('Synthetic automatic instruction')"))
  await cdp.clickSelector('[data-testid=system-notice-toggle]')
  console.log('timeline verified at',width)
 }
 await cdp.clickSelector('[data-testid=message-withdraw]')
 await cdp.waitFor("Boolean(document.querySelector('[data-testid=withdrawn-copy]'))",3000,'withdrawal ACK')
 assert.ok(await cdp.evalJs("window.mockTimelineCalls.some(c=>c[0]==='withdraw'&&c[1]==='i1')"))
 assert.ok(await cdp.evalJs("document.querySelector('[data-testid=user-row-u]').innerText.includes('已撤回')"))
 await cdp.evalJs('window.mockTimelineRunning(false)')
 assert.equal(await cdp.evalJs("document.querySelector('[data-testid=user-row-u] [data-testid=message-action-revert]').disabled"),false)
 await cdp.clickSelector('[data-testid=assistant-row-a] [data-testid=message-load-full]')
 await cdp.waitFor("document.querySelector('[data-testid=assistant-row-a]').innerText.includes('Full loaded message')",3000,'loaded text')
 assert.equal(await cdp.evalJs("document.querySelector('[data-testid=assistant-row-a] [data-testid=message-action-copy]').disabled"),false)
 await cdp.clickSelector('[data-testid=user-row-u] [data-testid=message-action-pin]')
 assert.ok(await cdp.evalJs("window.mockTimelineCalls.some(c=>c[0]==='pin'&&c[1]==='u'&&c[2]===false)"))
 assert.deepEqual(errors,[])
 console.log('PASS: only mocked timeline; no real service')
} finally{await browser.close();await server.close()}
