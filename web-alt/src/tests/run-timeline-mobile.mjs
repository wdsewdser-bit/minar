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
 // Real virtualized timeline + real reducer: token-only, repeated snapshots,
 // incremental durable commits, expanded reading, user scroll, and finalization.
 for(const width of [390,1366]){
  await cdp.setViewport(width,844,width<640)
  await cdp.send('Page.navigate',{url:`http://127.0.0.1:${server.httpServer.address().port}/src/tests/fixtures/stream-timeline.html`})
  await cdp.waitFor('Boolean(window.streamMock)',20000,'streaming fixture')
  await sleep(300)
  const fold='[data-fold-key="thinking:a-live"]'
  await cdp.evalJs("window.streamMock.snapshot('',12)")
  await cdp.waitFor(`Boolean(document.querySelector('${fold}'))`,4000,'token-only thinking fold')
  await sleep(150)
  const start=await cdp.evalJs(`(() => {
   window.firstFold=document.querySelector('${fold}');
   const list=document.querySelector('[data-testid=timeline-list]');
   return {height:window.firstFold.getBoundingClientRect().height, gap:list.scrollHeight-list.clientHeight-list.scrollTop};
  })()`)
  assert.ok(Math.abs(start.height-26)<=2,JSON.stringify(start))
  assert.ok(Math.abs(start.gap)<5,JSON.stringify(start))
  for(let i=0;i<12;i++){
   const part='Detail '+i+'. '
   await cdp.evalJs(`window.streamMock.snapshot(${JSON.stringify(part)},${20+i})`)
   await sleep(45)
   await cdp.evalJs(`window.streamMock.commit(${JSON.stringify(part)})`)
   await sleep(85)
   const frame=await cdp.evalJs(`(() => {
    const nodes=document.querySelectorAll('${fold}'),list=document.querySelector('[data-testid=timeline-list]');
    return {count:nodes.length,same:nodes[0]===window.firstFold,height:nodes[0]?.getBoundingClientRect().height,gap:list.scrollHeight-list.clientHeight-list.scrollTop}
   })()`)
   assert.equal(frame.count,1,JSON.stringify(frame))
   assert.equal(frame.same,true,'Thinking fold remounted during incremental commit: '+JSON.stringify(frame))
   assert.ok(Math.abs(frame.height-start.height)<=2,JSON.stringify(frame))
   assert.ok(Math.abs(frame.gap)<5,JSON.stringify(frame))
  }
  // A user opens a fold while following the latest message. Its header
  // must stay where they clicked while the disclosure grows, not jump up
  // as the bottom-following or virtualizer correction moves the viewport.
  const beforeFold=await cdp.evalJs(`document.querySelector('${fold} button').getBoundingClientRect().top`)
  await cdp.evalJs(`document.querySelector('${fold} button').click()`)
  await sleep(150)
  const afterFold=await cdp.evalJs(`document.querySelector('${fold} button').getBoundingClientRect().top`)
  assert.ok(Math.abs(afterFold-beforeFold)<=3,'disclosure moved clicked header '+JSON.stringify({width,beforeFold,afterFold}))
  assert.ok(await cdp.evalJs(`document.querySelector('${fold} button').getAttribute('aria-expanded')==='true'`))
  await cdp.evalJs("window.streamMock.snapshot('Final thought.',99)")
  await sleep(100)
  await cdp.evalJs("window.streamMock.commit('Final thought.')")
  await sleep(100)
  const opened=await cdp.evalJs(`(() => {const el=document.querySelector('${fold}');return {same:el===window.firstFold,text:el?.innerText,open:el?.querySelector('button')?.getAttribute('aria-expanded'),html:el?.outerHTML.slice(0,2000)}})()`)
  assert.ok(opened.same && opened.text?.includes('Final thought.'),JSON.stringify(opened))
  await cdp.evalJs("window.streamMock.tool()")
  await cdp.evalJs("window.streamMock.snapshot('Second thought.',99)")
  await cdp.waitFor("Boolean(document.querySelector('[data-fold-key=\"thinking:a-live:step:1\"]'))",4000,'second live thought')
  await cdp.evalJs("window.secondFold=document.querySelector('[data-fold-key=\"thinking:a-live:step:1\"]')")
  await cdp.evalJs("window.streamMock.commit('Second thought.')")
  await sleep(150)
  assert.ok(await cdp.evalJs("document.querySelector('[data-fold-key=\"thinking:a-live:step:1\"]')===window.secondFold"))
  await cdp.evalJs(`(() => {const el=document.querySelector('[data-testid=timeline-list]');el.dispatchEvent(new WheelEvent('wheel',{deltaY:-600,bubbles:true}));el.scrollTop-=600})()`)
  await sleep(300)
  const away=await cdp.evalJs(`document.querySelector('[data-testid=timeline-list]').scrollTop`)
  let cumulative=''
  for (const chunk of ['Done\n\n','$$x=1$$\n\n','Between\n\n','$$y=2$$\n\n','End of reply.']) {
   cumulative+=chunk
   await cdp.evalJs(`window.streamMock.snapshot('',undefined,${JSON.stringify(cumulative)})`)
   await sleep(45)
   await cdp.evalJs(`window.streamMock.commit(${JSON.stringify(chunk)},'text')`)
   await sleep(45)
  }
  await cdp.evalJs("window.streamMock.finish()")
  await sleep(250)
  const after=await cdp.evalJs(`(() => {const el=document.querySelector('[data-testid=timeline-list]');return {top:el.scrollTop,gap:el.scrollHeight-el.clientHeight-el.scrollTop}})()`)
  assert.ok(after.gap>150 && Math.abs(after.top-away)<60,JSON.stringify({away,after}))
  await cdp.evalJs("document.querySelector('[data-testid=jump-bottom-btn]').click()")
  await sleep(150)
  assert.ok(await cdp.evalJs(`document.querySelector('${fold}')?.innerText.includes('Final thought.') && document.querySelector('[data-testid=timeline-list]').innerText.includes('Done')`))
  await cdp.waitFor("document.querySelectorAll('[data-testid=math-block] .katex-display').length===2",5000,'two committed math blocks')
  const done=await cdp.evalJs("document.querySelector('[data-testid=turn-row-u-live]').innerText")
  assert.equal(done.split('End of reply.').length,2,'Final text duplicated or missing')
  const assertContiguousRows=async(label)=>{
   const geometry=await cdp.evalJs(`(() => {
    const rows=Array.from(document.querySelectorAll('[data-testid=timeline-list] [data-index]'));
    return rows.map(e=>{const r=e.getBoundingClientRect();return {index:Number(e.dataset.index),top:r.top,bottom:r.bottom}})
   })()`)
   assert.ok(geometry.length>1,label)
   for(let i=1;i<geometry.length;i++){
    const a=geometry[i-1],b=geometry[i]
    assert.equal(b.index,a.index+1,label+' indices')
    assert.ok(Math.abs(b.top-a.bottom)<=1,label+' gap/overlap '+JSON.stringify({a,b}))
   }
  }
  await assertContiguousRows('settled response')
  // Resize a visible row before the observer has a chance to report its new
  // height (e.g. streaming markdown, tool disclosures, or failure notices).
  const synchronousGap=await cdp.evalJs(`(() => {
   const rows=Array.from(document.querySelectorAll('[data-testid=timeline-list] [data-index]'));
   const row=rows.at(-2), next=rows.at(-1), old=row.style.minHeight;
   row.style.minHeight=(row.offsetHeight+340)+'px';
   const gap=next.getBoundingClientRect().top-row.getBoundingClientRect().bottom;
   row.style.minHeight=old;
   return gap;
  })()`)
  assert.ok(Math.abs(synchronousGap)<=1,'synchronous row growth overlapped following row: '+synchronousGap)

  for(const kind of ['placeholder','partial','committed']){
   await cdp.evalJs(`window.streamMock.failedTurn('${kind}')`)
   await assertContiguousRows('failure turn immediately '+kind)
   const reason='protocol error: Request blocked. (invalid_request_error) '+kind
   await cdp.waitFor(`document.querySelector('[data-testid=timeline-list]').innerText.includes(${JSON.stringify(reason)})`,4000,'failure outcome '+kind)
   const failure=await cdp.evalJs(`(() => {
    const matches=Array.from(document.querySelectorAll('[data-testid=message-outcome]')).filter(e=>e.innerText.includes(${JSON.stringify(reason)}));
    const text=document.querySelector('[data-testid=timeline-list]').innerText;
    return {outcomes:matches.length,occurrences:text.split(${JSON.stringify(reason)}).length-1,
      placeholder:text.includes('The last turn failed and is not finished.'),
      partial:text.includes('Preserved partial model reply'),
      userOutcome:!!document.querySelector('[data-testid=user-row-u-${kind}] [data-testid=message-outcome]')}
   })()`)
   await assertContiguousRows('failure turn settled '+kind)
   assert.equal(failure.outcomes,1,JSON.stringify(failure))
   assert.equal(failure.occurrences,1,JSON.stringify(failure))
   assert.equal(failure.placeholder,false,JSON.stringify(failure))
   assert.equal(failure.userOutcome,kind==='placeholder',JSON.stringify(failure))
   if(kind==='partial')assert.equal(failure.partial,true,JSON.stringify(failure))
  }
  await cdp.evalJs("window.streamMock.groupedTurn()")
  const groupButton='[data-testid=turn-row-u-group] button[aria-expanded]'
  await cdp.waitFor(`Boolean(document.querySelector('${groupButton}'))`,4000,'grouped tools')
  await cdp.evalJs(`document.querySelector('${groupButton}').click()`)
  await cdp.waitFor("Boolean(document.querySelector('[data-testid=tool-row-group-child]'))",4000,'expanded grouped tools')
  await cdp.evalJs(`(() => {
    window.groupReadBefore=document.querySelector('[data-testid=tool-row-group-read]');
    window.groupChildBefore=document.querySelector('[data-testid=tool-row-group-child]');
    window.groupChildBefore.querySelector('button').click();
    window.groupBodyBefore=window.groupChildBefore.querySelector('.ui-disclosure-in');
  })()`)
  await cdp.evalJs("window.streamMock.updateGroupedTool()")
  await sleep(180)
  const groupUpdate=await cdp.evalJs(`(() => {
    const first=document.querySelector('[data-testid=tool-row-group-read]');
    const child=document.querySelector('[data-testid=tool-row-group-child]');
    return {first: first===window.groupReadBefore, child: child===window.groupChildBefore,
      body: child?.querySelector('.ui-disclosure-in')===window.groupBodyBefore, output:child?.innerText};
  })()`)
  assert.ok(groupUpdate.first && groupUpdate.child && groupUpdate.body && groupUpdate.output?.includes('Child finished'),
    'Expanded tool group remounted on refresh: '+JSON.stringify(groupUpdate))
  console.log('streaming regression verified at',width)
 }
 assert.deepEqual(errors,[])
 console.log('PASS: only mocked timeline; no real service')
} finally{await browser.close();await server.close()}
