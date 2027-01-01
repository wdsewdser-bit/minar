// Pure browser fixture using an in-memory controller. Never calls the real harness or account services.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import {fileURLToPath} from 'node:url'
import {createServer} from 'vite'
const SCREENSHOT_DIR=process.env.E2E_SCREENSHOT_DIR??path.join(os.tmpdir(),'minar-ui-mobile-composer')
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
try {
  await server.listen()
  const url=`http://127.0.0.1:${server.httpServer.address().port}/src/tests/fixtures/composer-mobile.html`
  const {cdp}=browser
  await cdp.send('Page.enable');await cdp.send('Runtime.enable')
  const errors=[]
  cdp.on('Runtime.exceptionThrown',e=>errors.push(e.exceptionDetails?.exception?.description ?? e.exceptionDetails?.text))
  await cdp.setViewport(390,844,true)
  await cdp.send('Page.navigate',{url})
  await cdp.waitFor('Boolean(window.mockRun)',20000,'mock mount')
  const sel=id=>`[data-testid="${id}"]`
  const box=async(selector)=>await cdp.evalJs(`(() => {const e=document.querySelector(${JSON.stringify(selector)});if(!e)return null;const r=e.getBoundingClientRect();return {x:r.x,y:r.y,w:r.width,h:r.height,right:r.right,bottom:r.bottom,disabled:!!e.disabled,text:e.innerText,visible:r.width>0&&r.height>0,windowWidth:innerWidth,windowHeight:innerHeight}})()`)
  const assertFits=async(selector,touch=false)=>{
    const r=await box(selector)
    assert.ok(r?.visible,`not visible: ${selector}: ${JSON.stringify(r)}`)
    assert.ok(r.x>=-1&&r.right<=r.windowWidth+1&&r.y>=-1&&r.bottom<=r.windowHeight+1,`clipped: ${selector}: ${JSON.stringify(r)}`)
    if(touch)assert.ok(r.h>=39,`touch target too short: ${selector}: ${JSON.stringify(r)}`)
    return r
  }
  async function dismiss() {await cdp.send('Input.dispatchKeyEvent',{type:'keyDown',key:'Escape',code:'Escape',windowsVirtualKeyCode:27});await cdp.send('Input.dispatchKeyEvent',{type:'keyUp',key:'Escape',code:'Escape',windowsVirtualKeyCode:27});await sleep(200)}
  for(const width of [320,360,390,430,1366]){
    const mobile=width<640
    await cdp.setViewport(width,844,mobile);await cdp.evalJs('window.mockConstraints(false)');await sleep(200)
    for(const id of ['composer-plus-btn','policy-picker','model-thinking-trigger','composer-send-btn'])
      await assertFits(sel(id),mobile)
    const model=await box(sel('model-thinking-trigger'))
    assert.ok(model.text.includes('Persistent'))
    if(mobile) {
      const longModel=await cdp.evalJs(`(() => {
        const b=document.querySelector('[data-testid=model-thinking-trigger]')
        const label=b.firstElementChild, effort=label.nextElementSibling, arrow=b.lastElementChild
        const action=document.querySelector('[data-testid=composer-send-btn]')
        const bounds=e=>{const r=e.getBoundingClientRect();return {left:r.left,right:r.right}}
        return {slot:bounds(b.closest('.composer-model-slot')),button:bounds(b),label:bounds(label),
          effort:bounds(effort),arrow:bounds(arrow),action:bounds(action),clipped:label.scrollWidth>label.clientWidth,
          clientWidth:b.clientWidth,scrollWidth:b.scrollWidth}
      })()`)
      assert.ok(longModel.button.right<=longModel.slot.right+1&&longModel.button.right<=longModel.action.left+1,JSON.stringify(longModel))
      assert.ok(longModel.label.right<=longModel.effort.left+1&&longModel.effort.right<=longModel.arrow.left+1&&longModel.arrow.right<=longModel.button.right+1,JSON.stringify(longModel))
      assert.ok(longModel.clipped,JSON.stringify(longModel))
    }
    if(mobile) {
      await assertFits(sel('mobile-ultra-inline'),true)
      const card=await assertFits(sel('composer-card'))
      const controls=await box('.composer-controls')
      assert.ok(card.h<=100&&controls.h<=41,JSON.stringify({card,controls}))
      if(width===390)await cdp.screenshot('composer-compact-idle-390.png')
    }
    await cdp.clickSelector(sel('composer-plus-btn'))
    await cdp.waitFor(`Boolean(document.querySelector('${sel('attach-btn')}'))`,3000,'plus menu')
    await sleep(250)
    await assertFits('.composer-plus-popover')
    await assertFits(sel('attach-btn'),mobile)
    await assertFits(sel('session-constraints-btn'),mobile)
    if(mobile)await assertFits(sel('mobile-delivery-steer'),true)
    await dismiss()
    await cdp.clickSelector(sel('policy-picker'))
    await cdp.waitFor("Boolean(document.querySelector('[data-testid=policy-option-default]'))",3000,'policy picker')
    await sleep(250)
    await assertFits(sel('policy-option-default'),mobile)
    await dismiss()
    await cdp.clickSelector(sel('model-thinking-trigger'))
    await cdp.waitFor(`Boolean(document.querySelector('${sel('thinking-level-persistent')}'))`,3000,'model menu')
    await sleep(250)
    await assertFits('.composer-model-popover')
    assert.equal((await box(sel('thinking-level-persistent'))).disabled,false)
    await dismiss()
    await cdp.evalJs('window.mockConstraints(true);window.mockRun(true)')
    if(mobile){
      await assertFits(sel('statusline-mobile'),true)
      const compact=await cdp.evalJs(`(() => {
        const row=document.querySelector('.composer-controls-left')
        return {height:row.getBoundingClientRect().height,width:row.clientWidth,scroll:row.scrollWidth,
          items:[...row.children].map(e=>({width:e.getBoundingClientRect().width,y:e.getBoundingClientRect().y}))}
      })()`)
      assert.ok(compact.height<=44&&compact.scroll<=compact.width+1,JSON.stringify(compact))
      await assertFits(sel('composer-active-rules-chip'),true)
      const hud=await cdp.evalJs(`(() => {
        const row=document.querySelector('[data-testid=statusline-mobile]')
        const button=document.querySelector('[data-testid=statusline-mobile-details]')
        const text=button.innerText.replace(/\s+/g,'')
        const children=Array.from(button.children).map(el=>{const r=el.getBoundingClientRect();return {x:r.x,right:r.right,mid:r.y+r.height/2}})
        return {text,rowClient:row.clientWidth,rowScroll:row.scrollWidth,buttonClient:button.clientWidth,
          buttonScroll:button.scrollWidth,children,buttonLeft:button.getBoundingClientRect().left,buttonRight:button.getBoundingClientRect().right}
      })()`)
      assert.ok(hud.text.includes('100%')&&hud.text.includes('95%')&&hud.text.includes('99%'),JSON.stringify(hud))
      assert.ok(hud.rowScroll<=hud.rowClient+1&&hud.buttonScroll<=hud.buttonClient+1,JSON.stringify(hud))
      assert.ok(Math.max(...hud.children.map(c=>c.mid))-Math.min(...hud.children.map(c=>c.mid))<=2,JSON.stringify(hud))
      assert.ok(hud.children.every(c=>c.x>=hud.buttonLeft-1&&c.right<=hud.buttonRight+1),JSON.stringify(hud))
      assert.equal(await cdp.evalJs("Boolean(document.querySelector('[data-testid=statusline-mobile-agents]'))"),false)
      await cdp.clickSelector(sel('statusline-mobile-details'))
      await cdp.waitFor("Boolean(document.querySelector('[data-testid=statusline-mobile-breakdown]'))",3000,'HUD breakdown')
      await sleep(250)
      await assertFits(sel('statusline-mobile-breakdown'))
      const breakdown=(await box(sel('statusline-mobile-breakdown'))).text
      assert.ok(breakdown.includes('95%')&&breakdown.includes('99%')&&breakdown.includes('100%'),breakdown)
      if(width===320)await cdp.screenshot('composer-mobile-hud-320.png')
      await cdp.clickSelector(sel('statusline-mobile-open-context'))
      await cdp.waitFor("window.mockCalls.some(c=>c[0]==='context')",3000,'context detail action')
    }
    await cdp.fillSelector(sel('composer-input'),'queued draft')
    await assertFits(sel('composer-stop-btn'),mobile)
    await assertFits(sel('composer-send-btn'),mobile)
    await assertFits(sel('delivery-toggle'),mobile)
    if(mobile) {
      const model=await assertFits(sel('model-thinking-trigger'),true)
      const stop=await box(sel('composer-stop-btn'))
      const send=await box(sel('composer-send-btn'))
      assert.ok(model.right<=Math.min(stop.x,send.x)+1,JSON.stringify({model,stop,send}))
      const parts=await cdp.evalJs(`(() => {
        const b=document.querySelector('[data-testid=model-thinking-trigger]')
        const [label,effort,arrow]=b.children
        return {nameWidth:label.clientWidth,effortWidth:effort.clientWidth,arrowWidth:arrow.getBoundingClientRect().width,
          arrowRight:arrow.getBoundingClientRect().right,buttonRight:b.getBoundingClientRect().right}
      })()`)
      assert.ok(parts.effortWidth>0&&parts.arrowWidth>0&&parts.arrowRight<=parts.buttonRight+1,JSON.stringify(parts))
    }
    await cdp.clickSelector(sel('model-thinking-trigger'))
    await cdp.waitFor(`Boolean(document.querySelector('${sel('model-picker-running-note')}'))`,3000,'running picker')
    assert.equal((await box(sel('thinking-level-persistent'))).disabled,true)
    await dismiss()
    await cdp.clickSelector(sel('delivery-toggle'))
    await cdp.clickSelector(sel('composer-send-btn'))
    await cdp.waitFor("window.mockCalls.some(c=>c[0]==='send'&&c[1]==='queued draft')",3000,'mock queued/steer send')
    await assertFits(sel('composer-stop-btn'),mobile)
    await cdp.clickSelector(sel('composer-stop-btn'))
    await cdp.waitFor("!document.querySelector('[data-testid=composer-stop-btn]')",3000,'mock stop')
    await cdp.fillSelector(sel('composer-input'),'')
    if(width===390)await cdp.screenshot('composer-mobile-390.png')
    console.log('composer controls verified at',width)
  }
  // Server usage can still say running after the terminal event. Check idle
  // and archived states, and ensure persistent counters are not in the HUD.
  await cdp.evalJs("window.mockArchive(true)")
  await cdp.waitFor("!document.querySelector('[data-testid=statusline-running-pill]')",3000,'archived HUD not running')
  assert.equal(await cdp.evalJs("Boolean(document.querySelector('[data-testid=statusline-tokens-btn], [data-testid=statusline-lifetime-usage], [data-testid=statusline-agents-btn], [data-testid^=statusline-subagent-]'))"),false)
  await cdp.evalJs("window.mockArchive(false); window.mockRun(true)")
  await cdp.waitFor("Boolean(document.querySelector('[data-testid=statusline-running-pill]'))",3000,'active HUD running')
  await cdp.evalJs("window.mockRun(false)")
  await cdp.waitFor("!document.querySelector('[data-testid=statusline-running-pill]')",3000,'completed HUD not running')
  await cdp.evalJs("window.mockThinking('medium');window.mockDecision('effort')")
  await cdp.clickSelector(sel('model-thinking-trigger'))
  await cdp.clickSelector(sel('thinking-auto-chip'))
  await cdp.waitFor("Boolean(document.querySelector('[data-testid=auto-baseline-effort-high]'))",3000,'auto baseline')
  await sleep(300)
  await cdp.clickSelector(sel('auto-baseline-effort-high'))
  await sleep(300)
  const calls=await cdp.evalJs('window.mockCalls')
  assert.ok(calls.some(call=>call[2]?.auto_tier_selection?.baseline_effort==='high'),JSON.stringify(calls))
  await cdp.clickSelector(sel('model-thinking-trigger'))
  await cdp.evalJs("window.mockRelay(true)")
  await cdp.clickSelector(sel('model-thinking-trigger'))
  await cdp.waitFor("Boolean(document.querySelector('[data-testid=thinking-level-persistent]'))",3000,'Responses Astra Persistent option')
  assert.equal((await box(sel('thinking-level-persistent'))).disabled,false)
  await cdp.clickSelector(sel('thinking-level-persistent'))
  await cdp.waitFor("window.mockCalls.some(c=>c[2]?.explicit_model==='relay/gpt-6.3-astra'&&c[2]?.thinking==='persistent'&&c[2]?.auto_tier_selection?.effort_auto===false)",3000,'Responses explicit Persistent update')
  await cdp.screenshot('responses-astra-persistent.png')
  assert.deepEqual(errors,[])
  console.log('PASS: mobile/desktop controls, popups, running and baseline behavior tested with in-memory only')
}finally{await browser.close();await server.close()}
