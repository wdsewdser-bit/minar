/**
 * Black-box live E2E test against an untouched official Minar `harness.exe` release.
 *
 * Verifies:
 * 1. Zero-WASM bundle & precompressed `.gz` assets in `dist/`.
 * 2. Official `harness.exe serve --web-dist dist/` serves `200` with strict `script-src 'self'`
 *    (no `'wasm-unsafe-eval'`, no `'unsafe-inline'`), zero CSP violations, and CLI `/auth/local/cli` coexistence.
 * 3. Real headless Chromium/Edge via native CDP: auto-login, session creation, streaming Markdown +
 *    unlabeled CLI syntax highlighting, tool approval + diff viewer, 1-click inspector tabs (no duplicate
 *    inner headings), HTTP `/api/turn/interrupt -> 200` with upstream SSE abort, theme switching, Settings,
 *    and narrow-viewport mobile drawer.
 * 4. Persistent `config.json` `"web_dist"` mounting without `--web-dist` CLI flag.
 */
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const REPO_ROOT = path.resolve(__dirname, '../..')
const WEB_DIST_DIR = path.join(REPO_ROOT, 'dist')
const SCREENSHOT_DIR =
  process.env.E2E_SCREENSHOT_DIR ?? path.join(os.tmpdir(), 'minar-ui-e2e-screenshots')

const BIN_NAME = process.platform === 'win32' ? 'harness.exe' : 'harness'
const HARNESS_BIN =
  process.env.HARNESS_BIN ??
  [
    path.resolve(REPO_ROOT, `../minar/target/release/${BIN_NAME}`),
    path.resolve(REPO_ROOT, `../minar/target/debug/${BIN_NAME}`),
  ].find((p) => fs.existsSync(p)) ??
  BIN_NAME

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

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

function verifyDistBundle() {
  const indexHtmlPath = path.join(WEB_DIST_DIR, 'index.html')
  assert.ok(fs.existsSync(indexHtmlPath), `Missing ${indexHtmlPath}; run pnpm run build first`)
  assert.ok(
    fs.existsSync(path.join(WEB_DIST_DIR, 'theme-init.js')),
    'Missing dist/theme-init.js external theme initializer',
  )
  const html = fs.readFileSync(indexHtmlPath, 'utf8')
  assert.ok(html.includes('src="/theme-init.js"'), 'index.html must load /theme-init.js')
  assert.ok(!/<script(?![^>]*\bsrc=)[^>]*>[\s\S]+?<\/script>/i.test(html), 'No inline <script>')

  const walk = (dir) => {
    const files = []
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name)
      if (entry.isDirectory()) files.push(...walk(full))
      else files.push(full)
    }
    return files
  }
  const allFiles = walk(WEB_DIST_DIR)
  const wasmFiles = allFiles.filter((f) => f.endsWith('.wasm'))
  assert.deepEqual(wasmFiles, [], `Bundle must contain zero WASM files, found: ${wasmFiles}`)
  const legacyFonts = allFiles.filter((f) => f.endsWith('.ttf') || f.endsWith('.woff'))
  assert.deepEqual(
    legacyFonts,
    [],
    `KaTeX bundle must ship WOFF2 only (zero legacy .ttf/.woff), found: ${legacyFonts.length}`,
  )
  const woff2Fonts = allFiles.filter((f) => f.endsWith('.woff2'))
  assert.ok(
    woff2Fonts.length >= 10,
    `Expected WOFF2 math fonts in dist/, found ${woff2Fonts.length}`,
  )
  const mathChunks = allFiles.filter((f) => /assets[\\/]math-.*\.js$/.test(f))
  assert.equal(mathChunks.length, 1, 'Expected dedicated lazy math-*.js chunk')
  const gzFiles = allFiles.filter((f) => f.endsWith('.gz'))
  assert.ok(
    gzFiles.length >= 2,
    `Expected precompressed .gz assets in dist/, found ${gzFiles.length}`,
  )
  console.log(
    `[e2e] Verified dist/ bundle: 0 WASM, 0 legacy .ttf/.woff, ${woff2Fonts.length} WOFF2 fonts, 1 lazy math chunk, ${gzFiles.length} .gz assets`,
  )
}

// ── Native Zero-Dependency CDP Client (Node 22+ built-in WebSocket) ──────────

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
        timelineScroll: tl ? { top: tl.scrollTop, height: tl.scrollHeight, client:tl.clientHeight, tail:tl.innerText.slice(-650) } : null,
        mathCount: document.querySelectorAll('[data-testid="math-block"] .katex-display').length,
        inlineMathCount: document.querySelectorAll('[data-testid="math-inline"] .katex').length,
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

// ── Mock OpenAI-compatible SSE Provider ──────────────────────────────────────

function sseEvent(payload) {
  return `data: ${JSON.stringify(payload)}\n\n`
}

function writeToolCallStream(res, toolCalls) {
  for (let i = 0; i < toolCalls.length; i++) {
    const tc = toolCalls[i]
    res.write(
      sseEvent({
        id: 'chatcmpl_e2e',
        choices: [
          {
            index: 0,
            delta: {
              role: 'assistant',
              tool_calls: [
                {
                  index: i,
                  id: tc.id,
                  type: 'function',
                  function: { name: tc.name, arguments: tc.arguments },
                },
              ],
            },
            finish_reason: null,
          },
        ],
      }),
    )
  }
  res.write(
    sseEvent({
      id: 'chatcmpl_e2e',
      choices: [{ index: 0, delta: {}, finish_reason: 'tool_calls' }],
    }),
  )
  res.write(
    sseEvent({
      id: 'chatcmpl_e2e',
      choices: [],
      usage: { prompt_tokens: 180, completion_tokens: 24 },
    }),
  )
  res.write('data: [DONE]\n\n')
  res.end()
}

function writeChunkedTextStream(res, spec, onAbort) {
  const chunks = spec.chunks ?? ['ok']
  const reasoningChunks = spec.reasoningChunks ?? []
  const delayMs = spec.delayMs ?? 0
  let rIdx = 0
  let idx = 0
  let finished = false
  let timer = null

  res.on('close', () => {
    if (!finished) {
      onAbort()
      if (timer) clearTimeout(timer)
    }
  })

  const pump = () => {
    if (res.writableEnded || res.destroyed) return
    if (rIdx < reasoningChunks.length) {
      res.write(
        sseEvent({
          id: 'chatcmpl_e2e',
          choices: [
            { index: 0, delta: { reasoning_content: reasoningChunks[rIdx] }, finish_reason: null },
          ],
        }),
      )
      rIdx += 1
      if (delayMs > 0) timer = setTimeout(pump, delayMs)
      else pump()
      return
    }
    if (idx < chunks.length) {
      res.write(
        sseEvent({
          id: 'chatcmpl_e2e',
          choices: [{ index: 0, delta: { content: chunks[idx] }, finish_reason: null }],
        }),
      )
      idx += 1
      if (delayMs > 0) timer = setTimeout(pump, delayMs)
      else pump()
      return
    }
    finished = true
    res.write(
      sseEvent({
        id: 'chatcmpl_e2e',
        choices: [{ index: 0, delta: {}, finish_reason: 'stop' }],
      }),
    )
    res.write(
      sseEvent({
        id: 'chatcmpl_e2e',
        choices: [],
        usage: spec.usage ?? { prompt_tokens: 420, completion_tokens: chunks.length * 8 },
      }),
    )
    res.write('data: [DONE]\n\n')
    res.end()
  }
  pump()
}

async function startStreamingMockProvider(handler) {
  let abortedStreams = 0
  const server = http.createServer((req, res) => {
    if (req.method === 'GET' && req.url?.startsWith('/v1/models')) {
      res.writeHead(200, {'Content-Type':'application/json'})
      res.end(JSON.stringify({object:'list',data:['mock-model','mock-model-opus-long-preview'].map(id=>({id,object:'model',created:1,owned_by:'mock'}))}))
      return
    }
    if (req.method !== 'POST' || !req.url?.startsWith('/v1/chat/completions')) {
      res.writeHead(404)
      res.end()
      return
    }
    const raw = []
    req.on('data', (c) => raw.push(c))
    req.on('end', () => {
      let body = {}
      try {
        body = JSON.parse(Buffer.concat(raw).toString('utf8'))
      } catch {
        // ignore
      }
      const spec = handler(body)
      res.writeHead(200, {
        'Content-Type': 'text/event-stream; charset=utf-8',
        'Cache-Control': 'no-cache',
        Connection: 'keep-alive',
      })
      if (spec.toolCalls?.length) {
        writeToolCallStream(res, spec.toolCalls)
        return
      }
      writeChunkedTextStream(res, spec, () => {
        abortedStreams += 1
      })
    })
  })

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const addr = server.address()
  return {
    url: `http://127.0.0.1:${addr.port}/v1`,
    getAbortedStreams: () => abortedStreams,
    close: () => new Promise((resolve) => server.close(() => resolve())),
  }
}

const STATIC_MOCK_REPLIES = [
  {
    match: 'hello stream',
    spec: {
      chunks: [
        "已直连未改动官方 **Minar 1.0.2**（严格 CSP `script-src 'self'`）。\n\n",
        '你可以用下面这条命令直接挂载独立主题包：\n\n',
        '```\n',
        'cd C:\\Dev\\temp\\minar-1.0.2-windows-x64\n',
        '.\\harness.exe serve --port 9000 --web-dist C:\\Dev\\personal\\minar-ui\\dist\n',
        '```\n\n',
        '全部资产零 WASM，首次加载与流式输出均正常！',
      ],
      delayMs: 30,
    },
  },
  {
    match: 'reasoning zero cls',
    spec: {
      reasoningChunks: [
        '**分析用户问题**\n',
        '用户希望验证长段思考在流式输出与落盘切换期间不产生垂直高度跳变。\n\n',
        '**检查流式布局稳定性**\n',
        '第一段思考内容会持续追加多行推理文字，确保折叠态高度始终恒定在 26px。\n',
        '第二段思考内容继续补充细节与边界条件校验，不会撑开页面再突然塌缩。\n\n',
        '**准备最终回答**\n',
        '所有验证点清晰，现在输出简洁结论。',
      ],
      chunks: ['思考流式输出全程保持单行折叠，', '落盘后零高度跳变！'],
      delayMs: 75,
    },
  },
  {
    match: 'math showcase',
    spec: {
      chunks: [
        '### 常见公式\n\n行内质能方程：$E = mc^2$，预算从 $5 到 $10 不受影响。\n\n',
        '欧拉恒等式：\n\n$$e^{i\\pi} + 1 = 0$$\n\n',
        '二次方程求根公式：\n\n$$x = \\frac{-b \\pm \\sqrt{b^2 - 4ac}}{2a}$$\n\n',
        '求和与积分：\n\n$$\\sum_{k=1}^{n} k = \\frac{n(n+1)}{2}, \\qquad \\int_{0}^{\\infty} e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}$$\n\n',
        '矩阵：\n\n$$A = \\begin{pmatrix} a_{11} & a_{12} \\\\ a_{21} & a_{22} \\end{pmatrix}, \\qquad \\det A = a_{11}a_{22} - a_{12}a_{21}$$\n\n',
        '高斯正态分布：\n\n$$f(x) = \\frac{1}{\\sigma\\sqrt{2\\pi}} \\exp\\!\\left(-\\frac{(x-\\mu)^2}{2\\sigma^2}\\right)$$\n\n',
        '多行对齐：\n\n$$\\begin{aligned} (a+b)^2 &= a^2 + 2ab + b^2 \\\\ (a-b)^2 &= a^2 - 2ab + b^2 \\end{aligned}$$\n\n',
        '```markdown\n行内：$E = mc^2$\n$$e^{i\\pi} + 1 = 0$$\n```\n',
      ],
      delayMs: 25,
    },
  },
  {
    match: 'directory background finish test',
    spec: {
      chunks: Array.from({ length: 30 }, (_, i) => `background-chunk-${i + 1} `),
      delayMs: 350,
    },
  },
  {
    match: 'slow interrupt test',
    spec: {
      chunks: Array.from({ length: 80 }, (_, i) => `chunk-${i + 1} `),
      delayMs: 220,
    },
  },
]

function buildMockHandler() {
  let approvalToolCalled = false
  return (body) => {
    const bodyStr = JSON.stringify(body)
    if (bodyStr.includes('prefetch-classifier')) {
      return { chunks: [JSON.stringify({ action: 'pass' })] }
    }
    const msgs = Array.isArray(body.messages) ? body.messages : []
    const lastUser = [...msgs].reverse().find((m) => m.role === 'user')
    const lastUserText =
      typeof lastUser?.content === 'string'
        ? lastUser.content
        : JSON.stringify(lastUser?.content ?? '')

    const staticHit = STATIC_MOCK_REPLIES.find((entry) => lastUserText.includes(entry.match))
    if (staticHit) return staticHit.spec

    if (lastUserText.includes('run approval write')) {
      const hasApprovalResult = msgs.some(
        (m) => m.role === 'tool' && m.tool_call_id === 'call_solid_e2e_write',
      )
      if (!hasApprovalResult && !approvalToolCalled) {
        approvalToolCalled = true
        return {
          toolCalls: [
            {
              id: 'call_solid_e2e_write',
              name: 'write',
              arguments: JSON.stringify({
                path: 'e2e_approved.txt',
                content: 'solidjs-kobalte-tailwind4-verified\n',
                rationale: 'Write e2e_approved.txt to verify approval and diff flow',
              }),
            },
          ],
        }
      }
      return {
        chunks: ['Write approved ', 'and completed!'],
        delayMs: 25,
        usage: {
          prompt_tokens: 13_200,
          completion_tokens: 168,
          prompt_tokens_details: { cached_tokens: 12_804 },
        },
      }
    }
    return { chunks: ['Default mock response.'] }
  }
}

// ── Server & HTTP Invariant Checks ───────────────────────────────────────────

function makeHarnessConfig(providerUrl, webDist) {
  return {
    schema_version: 17,
    ...(webDist ? { web_dist: webDist } : {}),
    providers: [
      {
        id: 'mock-openai',
        kind: 'chat_completions',
        base_url: providerUrl,
        api_key_env: 'HARNESS_E2E_MOCK_KEY',
        models: ['mock-model', 'mock-model-opus-long-preview'],
      },
    ],
    tiers: {
      low: {
        primary: { provider_id: 'mock-openai', model_id: 'mock-model', default_thinking: 'off' },
      },
      med: {
        primary: {
          provider_id: 'mock-openai',
          model_id: 'mock-model-opus-long-preview',
          default_thinking: 'medium',
        },
      },
      high: {
        primary: { provider_id: 'mock-openai', model_id: 'mock-model', default_thinking: 'high' },
      },
      xhigh: {
        primary: {
          provider_id: 'mock-openai',
          model_id: 'mock-model-opus-long-preview',
          default_thinking: 'xhigh',
        },
      },
    },
  }
}

async function verifyStrictCspAndCliCoexistence(origin) {
  const indexRes = await fetch(`${origin}/`, { headers: { Accept: 'text/html' } })
  assert.equal(indexRes.status, 200, 'GET / must return 200')
  const csp = indexRes.headers.get('content-security-policy') ?? ''
  assert.ok(csp.includes("script-src 'self'"), `Expected strict script-src 'self', got: ${csp}`)
  assert.ok(!csp.includes('wasm-unsafe-eval'), `Official 1.0.2 CSP should not need wasm: ${csp}`)
  assert.ok(!csp.includes("script-src 'self' 'unsafe-inline'"), `CSP must stay strict: ${csp}`)
  const html = await indexRes.text()
  assert.ok(html.includes('/theme-init.js'), 'Official server must serve our SolidJS index.html')

  const markerRes = await fetch(`${origin}/build-info.json`)
  assert.equal(markerRes.status, 200, 'GET /build-info.json must return 200')
  const marker = await markerRes.json()
  assert.equal(marker.ui_stack, 'solid-kobalte-tailwind4', 'Serving the actual alternate build')
  assert.equal(
    marker.web_commit,
    JSON.parse(fs.readFileSync(path.join(WEB_DIST_DIR, 'build-info.json'), 'utf8')).web_commit,
  )
  const initRes = await fetch(`${origin}/theme-init.js`)
  assert.equal(initRes.status, 200, 'GET /theme-init.js must return 200')

  // Same-machine CLI coexistence: POST /auth/local/cli must still succeed with 200
  const cliRes = await fetch(`${origin}/auth/local/cli`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ label: 'e2e-cli-coexistence' }),
  })
  assert.equal(cliRes.status, 200, 'Same-machine POST /auth/local/cli must still return 200')
  const cliBody = await cliRes.json()
  assert.ok(
    typeof cliBody.token === 'string' && cliBody.token.length > 8,
    'CLI token must be issued',
  )
  console.log(`[e2e] Verified official strict CSP (${csp}) and CLI coexistence (200)`)
}

async function verifyConfigWebDistMount(providerUrl, tmpRoot) {
  const port = await freePort()
  const origin = `http://127.0.0.1:${port}`
  const cfgDir = path.join(tmpRoot, 'cfg-mount')
  const dataDir = path.join(cfgDir, 'data')
  const authDir = path.join(cfgDir, 'auth')
  const cfgPath = path.join(cfgDir, 'config.json')
  fs.mkdirSync(dataDir, { recursive: true })
  fs.mkdirSync(authDir, { recursive: true })
  fs.writeFileSync(
    cfgPath,
    `${JSON.stringify(makeHarnessConfig(providerUrl, WEB_DIST_DIR), null, 2)}\n`,
  )

  const stderrBuf = []
  const child = spawn(
    HARNESS_BIN,
    [
      'serve',
      '--no-open',
      '--port',
      String(port),
      '--data-dir',
      dataDir,
      '--auth-dir',
      authDir,
      '--config',
      cfgPath,
    ],
    {
      cwd: cfgDir,
      env: {
        ...process.env,
        HARNESS_HOME: cfgDir,
        HARNESS_E2E_MOCK_KEY: 'e2e-mock-secret',
        HARNESS_AGY_BIN: 'no-agy.exe',
      },
      stdio: ['ignore', 'pipe', 'pipe'],
    },
  )
  child.stderr?.on('data', (c) => stderrBuf.push(String(c)))
  try {
    await waitForServerReady(child, port, stderrBuf)
    const res = await fetch(`${origin}/`, { headers: { Accept: 'text/html' } })
    assert.equal(res.status, 200, 'config.json web_dist GET / must return 200')
    const html = await res.text()
    assert.ok(html.includes('/theme-init.js'), 'config.json web_dist must serve minar-ui dist/')
    console.log('[e2e] Verified persistent config.json "web_dist" mount without CLI flag!')
  } finally {
    await stopChild(child)
  }
}

// ── Browser User-Journey E2E ─────────────────────────────────────────────────

async function exerciseConversationAndInspector(cdp, workspaceDir, interruptStatuses) {
  // 1. Create a fresh session in our temp workspace
  await cdp.clickSelector('[data-testid="new-session-btn"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="create-session-dialog"]\'))',
    10_000,
    'create-session-dialog',
  )
  await cdp.fillSelector('[data-testid="new-session-title"]', 'SolidJS 1.0.2 直连验证')
  await cdp.clickSelector('[data-testid="create-session-ws-mode-custom"]')
  await cdp.fillSelector('[data-testid="create-session-workspace-path"]', workspaceDir)
  await cdp.clickSelector('[data-testid="create-session-submit"]')
  await cdp.waitFor(
    '(document.body?.textContent ?? "").includes("SolidJS 1.0.2 直连验证") && !document.querySelector(\'[data-testid="create-session-dialog"]\')',
    15_000,
    'new session created',
  )

  // 2. Streaming Markdown + Unlabeled Windows CLI Syntax Highlighting
  await cdp.fillSelector('[data-testid="composer-input"]', 'hello stream')
  await cdp.clickSelector('[data-testid="composer-send-btn"]')
  await cdp.waitFor(
    '(document.body?.textContent ?? "").includes("首次加载与流式输出均正常")',
    20_000,
    'streamed markdown reply',
  )

  const highlightStats = await cdp.evalJs(`(() => {
    const block = document.querySelector('[data-testid="code-block"]');
    if (!block) return null;
    const spans = Array.from(block.querySelectorAll('code span'));
    const colors = new Set(spans.map((s) => getComputedStyle(s).color));
    return { spanCount: spans.length, distinctColors: colors.size };
  })()`)
  assert.ok(
    highlightStats && highlightStats.distinctColors >= 3,
    `Expected CLI syntax coloring (>=3 colors), got ${JSON.stringify(highlightStats)}`,
  )
  console.log(
    `[e2e] Verified streaming Markdown & zero-WASM CLI syntax highlighting (${JSON.stringify(highlightStats)})`,
  )

  // 2b. Zero-CLS Streaming Reasoning verification (height stays single-row 26px across stream -> commit)
  await cdp.fillSelector('[data-testid="composer-input"]', 'reasoning zero cls')
  await cdp.clickSelector('[data-testid="composer-send-btn"]')
  const streamingFold = await cdp.waitFor(
    `(() => {
      const folds = Array.from(document.querySelectorAll('[data-testid="thinking-fold"]'));
      const live = folds.find((el) => el.dataset.streaming === 'true');
      if (!live) return null;
      const r = live.getBoundingClientRect();
      return { count: folds.length, height: r.height, foldKey: live.dataset.foldKey };
    })()`,
    15_000,
    'streaming thinking fold mounted',
  )
  assert.ok(
    streamingFold.height >= 24 && streamingFold.height <= 34,
    `Streaming collapsed ThinkingFold must stay single-row (~26px), got ${streamingFold.height}px`,
  )
  await cdp.waitFor(
    '(document.body?.textContent ?? "").includes("落盘后零高度跳变")',
    20_000,
    'reasoning turn settled',
  )
  const settledFold = await cdp.evalJs(`(() => {
    const folds = Array.from(document.querySelectorAll('[data-testid="thinking-fold"]'));
    const last = folds[folds.length - 1];
    if (!last) return null;
    const r = last.getBoundingClientRect();
    return { count: folds.length, height: r.height, foldKey: last.dataset.foldKey, streaming: last.dataset.streaming };
  })()`)
  assert.ok(settledFold, 'Settled ThinkingFold must remain mounted')
  assert.equal(settledFold.count, streamingFold.count, 'Must not spawn duplicate thinking blocks')
  assert.ok(
    Math.abs(settledFold.height - streamingFold.height) <= 2,
    `Zero-CLS violation: streaming height ${streamingFold.height}px vs settled ${settledFold.height}px`,
  )
  console.log(
    `[e2e] Verified Zero-CLS streaming reasoning (streaming=${Math.round(streamingFold.height)}px -> settled=${Math.round(settledFold.height)}px, folds=${settledFold.count}, key=${settledFold.foldKey})!`,
  )

  // 3. Tool Approval Flow + Inspector Diff
  await cdp.fillSelector('[data-testid="composer-input"]', 'run approval write')
  await cdp.clickSelector('[data-testid="composer-send-btn"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="approval-banner"]\'))',
    15_000,
    'approval banner',
  )
  await cdp.clickSelector('[data-testid="approval-once"]')
  await cdp.waitFor(
    '(document.body?.textContent ?? "").includes("Write approved and completed!")',
    20_000,
    'approved write completion',
  )
  assert.ok(
    fs.existsSync(path.join(workspaceDir, 'e2e_approved.txt')),
    'Approved write tool must have created e2e_approved.txt',
  )
  console.log('[e2e] Verified tool approval flow & file write!')

  // 4. Inspector 1-Click Adaptive Icon-Pill Bar & Deduplicated Titles
  const inspectorOpen = await cdp.evalJs(
    'Boolean(document.querySelector(\'[data-testid="inspector-panel"]\'))',
  )
  if (!inspectorOpen) await cdp.clickSelector('[data-testid="toggle-inspector"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="inspector-panel"]\'))',
    10_000,
    'inspector panel',
  )

  await cdp.clickSelector('[data-testid="inspector-tab-agents"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="agents-empty"]\') || document.querySelector(\'[data-testid^="subagent-row-"]\'))',
    10_000,
    'agents tab body',
  )
  const agentsTitleCount = await cdp.evalJs(`(() => {
    const panel = document.querySelector('[data-testid="inspector-panel"]');
    const text = panel?.textContent ?? '';
    return (text.match(/子代理/g) ?? []).length;
  })()`)
  // "子代理" in active pill + "暂无子代理" empty note = at most 2 occurrences, never a duplicate standalone section heading
  const standaloneHeadingCount = await cdp.evalJs(`(() => {
    const panel = document.querySelector('[data-testid="inspector-panel"]');
    if (!panel) return -1;
    const nodes = Array.from(panel.querySelectorAll('span, div, h1, h2, h3'));
    return nodes.filter((el) => el.childElementCount === 0 && el.textContent?.trim() === '子代理').length;
  })()`)
  assert.equal(
    standaloneHeadingCount,
    1,
    `Expected standalone "子代理" label exactly once in inspector (1-click pill only), got ${standaloneHeadingCount} (total mentions=${agentsTitleCount})`,
  )

  await cdp.clickSelector('[data-testid="inspector-tab-context"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="context-window-card"]\'))',
    10_000,
    'context card',
  )
  await cdp.clickSelector('[data-testid="inspector-tab-ledger"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="ledger-add-toggle"]\') || document.querySelector(\'[data-testid="ledger-empty"]\') || document.querySelector(\'[data-testid="ledger-tower-card"]\'))',
    10_000,
    'ledger tab',
  )
  await cdp.clickSelector('[data-testid="inspector-tab-auto"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="auto-new-toggle"]\') || document.querySelector(\'[data-testid="auto-empty"]\') || document.querySelector(\'[data-testid^="auto-item-"]\'))',
    10_000,
    'auto tab',
  )
  await cdp.clickSelector('[data-testid="inspector-tab-diff"]')
  await cdp.waitFor(
    '(document.querySelector(\'[data-testid="inspector-panel"]\')?.textContent ?? "").includes("e2e_approved.txt")',
    10_000,
    'diff viewer shows e2e_approved.txt',
  )
  console.log(
    '[e2e] Verified 1-click adaptive inspector tabs, deduplicated titles, and diff viewer!',
  )

  // 5. Stop / Interrupt (`POST /api/turn/interrupt -> 200`)
  await cdp.fillSelector('[data-testid="composer-input"]', 'slow interrupt test')
  await cdp.clickSelector('[data-testid="composer-send-btn"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="composer-stop-btn"]\'))',
    15_000,
    'stop button visible',
  )
  await sleep(300)
  await cdp.clickSelector('[data-testid="composer-stop-btn"]')
  await cdp.waitFor(
    '!document.querySelector(\'[data-testid="composer-stop-btn"]\')',
    15_000,
    'stop button hidden',
  )
  assert.ok(
    interruptStatuses.includes(200),
    `Expected HTTP 200 from /api/turn/interrupt, got ${JSON.stringify(interruptStatuses)}`,
  )
  console.log(
    `[e2e] Verified Stop interrupt via POST /api/turn/interrupt (status=${interruptStatuses.join(',')})`,
  )

  // Leave a running conversation, then verify its sidebar badge clears on
  // completion while another conversation remains selected.
  const originalRow = await cdp.evalJs("document.querySelector('[data-testid^=session-row-][aria-current=page]').dataset.testid")
  const originalSelector = `[data-testid="${originalRow}"]`
  await cdp.fillSelector('[data-testid="composer-input"]', 'directory background finish test')
  await cdp.clickSelector('[data-testid="composer-send-btn"]')
  await cdp.waitFor(`document.querySelector('${originalSelector}')?.dataset.running==='true'`,15000,'original row running')
  await cdp.evalJs(`window.backgroundRowBefore=document.querySelector('${originalSelector}')`)
  await cdp.clickSelector('[data-testid="new-session-btn"]')
  await cdp.waitFor(`Boolean(document.querySelector('[data-testid="create-session-dialog"]'))`,10000,'second session dialog')
  await cdp.fillSelector('[data-testid="new-session-title"]', 'Background directory regression')
  await cdp.clickSelector('[data-testid="create-session-ws-mode-custom"]')
  await cdp.fillSelector('[data-testid="create-session-workspace-path"]',workspaceDir)
  await cdp.clickSelector('[data-testid="create-session-submit"]')
  const otherRow=await cdp.waitFor(`(() => {const r=document.querySelector('[data-testid^=session-row-][aria-current=page]');return r&&r.dataset.testid!==${JSON.stringify(originalRow)}?r.dataset.testid:null})()`,8000,'second session selected')
  assert.equal(await cdp.evalJs(`document.querySelector('${originalSelector}')?.dataset.running`),'true','leave the first session while it is still running')
  await cdp.waitFor(`document.querySelector('${originalSelector}')?.dataset.running==='false'`,20000,'background completion refreshes sidebar without opening the session')
  assert.equal(await cdp.evalJs("document.querySelector('[data-testid^=session-row-][aria-current=page]').dataset.testid"),otherRow)
  assert.equal(await cdp.evalJs(`document.querySelector('${originalSelector}')===window.backgroundRowBefore`),true,'unchanged sidebar row must not remount during refresh/reordering')
  await cdp.clickSelector(originalSelector)
  console.log('[e2e] Verified closed-view session status follows background completion without selection')
}

async function verifyStatuslineRingsAndTypography(cdp) {
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="statusline-hud"]\'))',
    10_000,
    'statusline HUD mounted',
  )
  const hudCheck = await cdp.evalJs(`(() => {
    const hud = document.querySelector('[data-testid="statusline-hud"]');
    const ring = document.querySelector('[data-testid="statusline-context-ring"]');
    const circles = ring ? Array.from(ring.querySelectorAll('circle')) : [];
    const progressCircle = circles[1];
    const bodyFont = getComputedStyle(document.body).fontFamily;
    const proseEl = document.querySelector('.minar-prose');
    const proseFont = proseEl ? getComputedStyle(proseEl).fontFamily : '';
    return {
      hudText: hud?.textContent ?? '',
      ringTag: ring?.tagName.toLowerCase() ?? null,
      circleCount: circles.length,
      dashArray: progressCircle?.getAttribute('stroke-dasharray') ?? null,
      dashOffset: progressCircle?.getAttribute('stroke-dashoffset') ?? null,
      bodyFont,
      proseFont,
    };
  })()`)
  const epochLabel = await cdp.waitFor(`document.querySelector('[data-testid="statusline-window-number"]')?.textContent ?? ''`,6000,'current window number')
  assert.match(epochLabel, /^(?:W|第)\d+(?:窗)?$/)
  assert.equal(hudCheck.ringTag, 'svg', 'Statusline context indicator must be a genuine <svg> ring')
  assert.equal(hudCheck.circleCount, 2, 'ProgressRing SVG must contain track + arc <circle> nodes')
  assert.ok(
    Number.parseFloat(hudCheck.dashArray ?? '0') > 0,
    `ProgressRing must define stroke-dasharray, got ${hudCheck.dashArray}`,
  )
  assert.ok(
    !hudCheck.hudText.includes('↑') && !hudCheck.hudText.includes('↓'),
    `Persistent statusline must not show token counters, got "${hudCheck.hudText}"`,
  )
  assert.equal(await cdp.evalJs(`Boolean(document.querySelector('[data-testid="statusline-lifetime-usage"], [data-testid^="statusline-subagent-"], [data-testid="statusline-running-pill"]'))`), false)

  assert.ok(
    !hudCheck.hudText.includes('·') &&
      !hudCheck.hudText.includes('(') &&
      !hudCheck.hudText.includes(')'),
    `Statusline L0 must avoid middle-dot and parenthesis clutter, got "${hudCheck.hudText}"`,
  )
  assert.ok(
    hudCheck.bodyFont.includes('Inter') && hudCheck.bodyFont.includes('Noto Sans SC'),
    `Body font stack must pair Inter + Noto Sans SC, got ${hudCheck.bodyFont}`,
  )
  assert.ok(
    hudCheck.proseFont.includes('Noto Serif') && hudCheck.proseFont.includes('Noto Serif SC'),
    `Claude prose font stack must pair Noto Serif + Noto Serif SC, got ${hudCheck.proseFont}`,
  )

  // Verify L1 structured Context HoverCard opens with mature Chinese telemetry terms
  const ctxRect = await cdp.evalJs(`(() => {
    const el = document.querySelector('[data-testid="statusline-context-btn"]');
    if (!el) return null;
    const r = el.getBoundingClientRect();
    return { x: r.left + r.width / 2, y: r.top + r.height / 2 };
  })()`)
  assert.ok(ctxRect, 'statusline-context-btn must have non-zero bounding rect')
  await cdp.send('Input.dispatchMouseEvent', {
    type: 'mouseMoved',
    x: ctxRect.x,
    y: ctxRect.y,
  })
  const hoverCardText = await cdp.waitFor(
    `document.querySelector('[data-testid="statusline-context-card"]')?.textContent ?? ''`,
    6000,
    'structured L1 context HoverCard',
  )
  for (const required of ['上下文容量', '当前占用', '统计口径', '换窗提醒', '自动换窗']) {
    assert.ok(
      hoverCardText.includes(required),
      `L1 context HoverCard missing "${required}", got "${hoverCardText}"`,
    )
  }
  assert.ok(
    !hoverCardText.includes('模型实报') && !hoverCardText.includes('交接'),
    `L1 context HoverCard must not leak internal jargon, got "${hoverCardText}"`,
  )
  await cdp.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: 8, y: 8 })
  await sleep(180)

  // The omitted counters remain available via the real context inspector.
  await cdp.clickSelector('[data-testid="statusline-context-btn"]')
  const totalsText = await cdp.waitFor(`(() => {
    const text = document.querySelector('[data-testid="context-lifetime-usage-card"]')?.textContent ?? '';
    return text.includes('估算费用') && text.includes('总消耗') ? text : null;
  })()`, 10000, 'lifetime usage in context inspector')
  assert.ok(totalsText.includes('缓存读取') && totalsText.includes('缓存写入') && totalsText.includes('输出'))

  // Verify hiding Statusline falls back to real SVG ring inside ComposerDock
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.clickSelector('[data-testid="statusline-toggle"]')
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.waitFor(
    '!document.querySelector(\'[data-testid="statusline-hud"]\') && document.querySelector(\'[data-testid="composer-context-ring"]\')?.tagName.toLowerCase() === "svg"',
    8000,
    'composer SVG ring fallback when statusline hidden',
  )
  // Restore Statusline via quick toggle for visual inspection
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.clickSelector('[data-testid="statusline-toggle"]')
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="statusline-hud"]\'))',
    8000,
    'statusline restored to full',
  )
  console.log(
    `[e2e] Verified genuine SVG ProgressRing, real Statusline telemetry ("${hudCheck.hudText.trim()}"), and matched font stacks!`,
  )
}

function assertUniformColumnRects(rects, label) {
  assert.equal(rects.length, 4, `Expected 4 ${label} controls, got ${rects.length}`)
  const base = rects[0]
  for (let i = 1; i < rects.length; i++) {
    const r = rects[i]
    assert.ok(
      Math.abs(r.width - base.width) <= 1,
      `${label}[${i}] width ${r.width} != base ${base.width}`,
    )
    assert.ok(
      Math.abs(r.left - base.left) <= 1,
      `${label}[${i}] left ${r.left} != base ${base.left}`,
    )
    assert.ok(
      Math.abs(r.right - base.right) <= 1,
      `${label}[${i}] right ${r.right} != base ${base.right}`,
    )
    assert.ok(
      Math.abs(r.height - base.height) <= 1,
      `${label}[${i}] height ${r.height} != base ${base.height}`,
    )
  }
}

async function verifySettingsTiersAlignment(cdp) {
  await cdp.clickSelector('[data-testid="settings-nav-tiers"]')
  await cdp.waitFor(
    'document.querySelectorAll(\'.settings-tier-card .tier-row:nth-child(2) .mc-model\').length === 4',
    10_000,
    '4 tier model selects rendered',
  )
  const layout = await cdp.evalJs(`(() => {
    const pick = (sel) => Array.from(document.querySelectorAll(sel)).map((el) => {
      const r = el.getBoundingClientRect();
      return { left: r.left, right: r.right, width: r.width, height: r.height };
    });
    return {
      models: pick('.settings-tier-card .tier-row:nth-child(2) .mc-model'),
      thinkings: pick('.settings-tier-card .tier-row:nth-child(2) .mc-thinking'),
    };
  })()`)
  assertUniformColumnRects(layout.models, 'tier-model')
  assertUniformColumnRects(layout.thinkings, 'tier-thinking')
  await cdp.clickSelector('.pool-trigger')
  await cdp.waitFor('Boolean(document.querySelector(".alt-stock-portal .pool-popover .pool-list .pool-item"))', 10000, 'portaled model pool loaded')
  const styled = await cdp.evalJs(`(() => {const e=document.querySelector('.pool-popover');return getComputedStyle(e).position === 'fixed' && Number(getComputedStyle(e).zIndex)>10 && getComputedStyle(e).backgroundColor !== 'rgba(0, 0, 0, 0)' && getComputedStyle(e).getPropertyValue('--ac').trim().length>0})()`)
  assert.equal(styled,true,'model pool scoped styles')
  await cdp.screenshot('settings-folded-model-pool.png')
  await cdp.evalJs(`document.querySelector('.pool-trigger').click()`)
  console.log(
    `[e2e] Verified pixel-aligned Settings control grammar (model=${Math.round(layout.models[0].width)}x${Math.round(layout.models[0].height)}px, thinking=${Math.round(layout.thinkings[0].width)}x${Math.round(layout.thinkings[0].height)}px, variance <= 1px)!`,
  )
}

async function verifyAppearanceCustomization(cdp, parkMouse) {
  await cdp.clickSelector('[data-testid="settings-nav-appearance"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="settings-card-custom-theme"]\'))',
    8000,
    'appearance settings cards mounted',
  )

  // 1. Apply curated multi-layer custom theme + customize paper layer directly
  await cdp.clickSelector('[data-testid="custom-starter-nordic-slate"]')
  await cdp.waitFor(
    'document.documentElement.dataset.customTheme === "on"',
    5000,
    'custom theme activated',
  )
  const customCheck = await cdp.evalJs(`(() => {
    const s = document.documentElement.style;
    return {
      paper: s.getPropertyValue('--ui-paper').trim(),
      hoverPaper: s.getPropertyValue('--ui-hover-paper').trim(),
      onSolid: s.getPropertyValue('--ui-on-solid').trim(),
    };
  })()`)
  assert.ok(
    customCheck.paper.startsWith('#'),
    `Expected inline --ui-paper hex, got "${customCheck.paper}"`,
  )
  assert.ok(customCheck.hoverPaper.startsWith('#'), 'Expected derived --ui-hover-paper')
  assert.ok(customCheck.onSolid.startsWith('#'), 'Expected derived --ui-on-solid')

  // 2. Upload a real synthetic gradient PNG wallpaper via file input (IndexedDB + blob: URL under strict CSP)
  const uploadResult = await cdp.evalJs(`(async () => {
    const canvas = document.createElement('canvas');
    canvas.width = 960;
    canvas.height = 540;
    const ctx = canvas.getContext('2d');
    const grad = ctx.createLinearGradient(0, 0, 960, 540);
    grad.addColorStop(0, '#1e3a5f');
    grad.addColorStop(0.5, '#3b6e8c');
    grad.addColorStop(1, '#1d4d4f');
    ctx.fillStyle = grad;
    ctx.fillRect(0, 0, 960, 540);
    ctx.fillStyle = 'rgba(255, 255, 255, 0.18)';
    ctx.beginPath();
    ctx.arc(720, 180, 160, 0, Math.PI * 2);
    ctx.fill();
    const blob = await new Promise((resolve) => canvas.toBlob(resolve, 'image/png'));
    const file = new File([blob], 'nordic-gradient.png', { type: 'image/png' });
    const dt = new DataTransfer();
    dt.items.add(file);
    const input = document.querySelector('[data-testid="wallpaper-file-input"]');
    input.files = dt.files;
    input.dispatchEvent(new Event('change', { bubbles: true }));
    return blob.size;
  })()`)
  assert.ok(uploadResult > 500, `Expected synthetic PNG blob > 500B, got ${uploadResult}`)

  await cdp.waitFor(
    'document.documentElement.dataset.wallpaper === "on" && Boolean(document.querySelector(\'[data-testid="wallpaper-image"]\')?.style.backgroundImage.includes("blob:"))',
    8000,
    'wallpaper rendered via blob: URL',
  )

  // Verify localStorage stays tiny (wallpaper blob lives in IndexedDB, never localStorage)
  const lsBytes = await cdp.evalJs(`(() => {
    let total = 0;
    for (let i = 0; i < localStorage.length; i++) {
      const k = localStorage.key(i);
      total += k.length + (localStorage.getItem(k)?.length ?? 0);
    }
    return total;
  })()`)
  assert.ok(lsBytes < 8192, `localStorage must not hold wallpaper bytes, got ${lsBytes} chars`)

  await parkMouse()
  await cdp.screenshot('settings-appearance-1366x880.png')

  // Return to chat and capture live custom theme + wallpaper readability stack
  await cdp.clickSelector('[data-testid="sidebar-back-to-chat"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="composer-input"]\'))',
    8000,
    'back to chat with wallpaper',
  )
  await parkMouse()
  await cdp.screenshot('custom-theme-wallpaper-chat-1366x880.png')

  // Reload page to verify custom theme + IndexedDB wallpaper hydration survive refresh under CSP
  await cdp.send('Page.reload', { ignoreCache: false })
  await cdp.waitFor(
    'document.documentElement.dataset.customTheme === "on" && document.documentElement.dataset.wallpaper === "on" && Boolean(document.querySelector(\'[data-testid="wallpaper-image"]\')?.style.backgroundImage.includes("blob:"))',
    12_000,
    'custom theme and IndexedDB wallpaper hydrated after reload',
  )

  // Re-open Settings -> Appearance to test clear wallpaper, reset custom theme, and Statusline toggle
  await cdp.clickSelector('[data-testid="open-settings-btn"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="settings-view"]\'))',
    8000,
    'settings reopened after reload',
  )
  await cdp.clickSelector('[data-testid="settings-nav-appearance"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="wallpaper-clear-btn"]\'))',
    8000,
    'wallpaper clear button visible',
  )
  await cdp.clickSelector('[data-testid="wallpaper-clear-btn"]')
  await cdp.waitFor(
    'document.documentElement.dataset.wallpaper === "off" && !document.querySelector(\'[data-testid="wallpaper-layer"]\')',
    8000,
    'wallpaper cleared cleanly',
  )
  await cdp.clickSelector('[data-testid="custom-theme-reset"]')
  await cdp.waitFor(
    'document.documentElement.dataset.customTheme === "off" && document.documentElement.style.getPropertyValue("--ui-paper") === ""',
    8000,
    'custom theme reset cleanly',
  )

  // Disable Statusline from Settings and verify chat hides HUD + falls back to composer SVG ring
  await cdp.clickSelector('[data-testid="settings-statusline-toggle"]')
  await cdp.clickSelector('[data-testid="sidebar-back-to-chat"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="composer-input"]\')) && !document.querySelector(\'[data-testid="statusline-hud"]\')',
    8000,
    'statusline disabled from settings',
  )
  await parkMouse()
  await cdp.screenshot('statusline-off-1366x880.png')

  // Re-enable Statusline via quick menu before mobile screenshots
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.clickSelector('[data-testid="statusline-toggle"]')
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="statusline-hud"]\'))',
    8000,
    'statusline re-enabled',
  )
  console.log(
    `[e2e] Verified multi-layer custom theme, IndexedDB blob: wallpaper (localStorage=${lsBytes} chars), reload persistence, and Statusline toggle!`,
  )
}

async function exerciseThemesSettingsAndScreenshots(cdp) {
  const parkMouse = async () => {
    await cdp.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: 8, y: 8 })
    await sleep(220)
  }

  await cdp.setViewport(1366, 880, false)
  await verifyStatuslineRingsAndTypography(cdp)

  // Explicitly capture Claude Light regardless of host OS dark/light preference
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.clickSelector('[data-testid="palette-claude"]')
  await cdp.clickSelector('[data-testid="mode-light"]')
  await cdp.waitFor(
    'document.documentElement.dataset.appearance === "light" && document.documentElement.dataset.palette === "claude"',
    5000,
    'claude light appearance',
  )
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await parkMouse()
  await cdp.screenshot('claude-light-1366x880.png')

  // Switch to Claude Dark via Appearance popover
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.clickSelector('[data-testid="mode-dark"]')
  await cdp.waitFor(
    'document.documentElement.dataset.appearance === "dark"',
    5000,
    'dark appearance',
  )
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await parkMouse()
  await cdp.screenshot('claude-dark-1366x880.png')

  // Capture L1 structured Context HoverCard in Claude Dark
  const hoverRect = await cdp.evalJs(`(() => {
    const el = document.querySelector('[data-testid="statusline-context-btn"]');
    if (!el) return null;
    const r = el.getBoundingClientRect();
    return { x: r.left + r.width / 2, y: r.top + r.height / 2 };
  })()`)
  if (hoverRect) {
    await cdp.send('Input.dispatchMouseEvent', {
      type: 'mouseMoved',
      x: hoverRect.x,
      y: hoverRect.y,
    })
    await cdp.waitFor(
      `Boolean(document.querySelector('[data-testid="statusline-context-card"]'))`,
      5000,
      'dark context HoverCard open for screenshot',
    )
    await sleep(200)
    await cdp.screenshot('statusline-hovercard-dark-1366x880.png')
    await parkMouse()
    await sleep(160)
  }

  // Switch to ChatGPT Dark
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.clickSelector('[data-testid="palette-chatgpt"]')
  await cdp.waitFor(
    'document.documentElement.dataset.palette === "chatgpt"',
    5000,
    'chatgpt palette',
  )
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await parkMouse()
  await cdp.screenshot('chatgpt-dark-1366x880.png')

  // Open Settings view, verify pixel-aligned Tiers controls, and capture Tiers screenshot
  await cdp.clickSelector('[data-testid="open-settings-btn"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="settings-view"]\'))',
    10_000,
    'settings view',
  )
  await verifySettingsTiersAlignment(cdp)
  await cdp.clickSelector('[data-testid="settings-nav-advanced"]')
  await cdp.waitFor('document.querySelectorAll(".settings-stack button[role=switch]").length >= 20', 10000, 'advanced capability switches restored')
  await cdp.screenshot('settings-advanced-restored.png')
  const target = '.settings-stack button[role=switch]:not(:disabled)'
  const original = await cdp.evalJs(`document.querySelector('${target}').getAttribute('aria-checked')`)
  await cdp.clickSelector(target)
  await cdp.waitFor('Boolean(document.querySelector(".settings-savebar .btn-primary"))',5000,'unsaved advanced draft')
  await cdp.clickSelector(process.env.E2E_SKIP_OS_ACCOUNTS ? '[data-testid="settings-nav-tiers"]' : '[data-testid="settings-nav-providers"]')
  await cdp.waitFor('Boolean(document.querySelector(".settings-savebar .btn-secondary"))',5000,'draft retained after navigation')
  // Account providers may enumerate OS-backed real accounts even with a scratch harness data dir.
  // Assert only the presence of controls; do not read/screenshot account names or mutate accounts.
  if (!process.env.E2E_SKIP_OS_ACCOUNTS) {
    let accountControls = false
    for (let i=0;i<40&&!accountControls;i++) {
      accountControls=await cdp.evalJs(`(() => { const cards=Array.from(document.querySelectorAll('.settings-card[aria-label]')); const accountCards=cards.filter(c=>c.querySelector('input[type=checkbox]')); return accountCards.length >= 2 })()`)
      if (!accountControls) await sleep(250)
    }
    assert.equal(accountControls, true, 'ChatGPT and AGY account rotation controls rendered')
    console.log('[e2e] Restored both account-management cards and rotation controls (read-only presence; no private screenshot)')
  }
  await cdp.clickSelector('.settings-savebar .btn-secondary')
  await cdp.clickSelector('[data-testid="settings-nav-advanced"]')
  await cdp.waitFor(`Boolean(document.querySelector('${target}'))`,5000,'advanced section restored after discard')
  assert.equal(await cdp.evalJs(`document.querySelector('${target}').getAttribute('aria-checked')`),original,'discard restores prior flag')
  // Search both shared advanced settings and the native-only appearance controls from an advanced page.
  const searchInput='[data-testid="settings-search-input"]'
  const searchFor=async value=>{await cdp.waitFor(`Boolean(document.querySelector('${searchInput}'))`,5000,'settings search ready');await cdp.evalJs(`(() => {const input=document.querySelector('${searchInput}');input.value=${JSON.stringify(value)};input.dispatchEvent(new Event('input',{bubbles:true}))})()`)}
  for(const [term,id] of [['wallpaper','wallpaper-bg'],['custom theme','custom-theme'],['palette','theme-palette'],['prose font','prose-font'],['statusline','statusline-toggle']]){
    await searchFor(term)
    await cdp.waitFor(`Boolean(document.querySelector('[data-testid="settings-jump-${id}"]'))`,5000,`${term} native search hit from advanced page`)
  }
  await searchFor('wallpaper')
  await cdp.clickSelector('[data-testid="settings-jump-wallpaper-bg"]')
  await cdp.waitFor(`Boolean(document.querySelector('[data-testid="settings-card-custom-theme"]'))`,5000,'cross-section native appearance search navigation')
  await cdp.clickSelector('[data-testid="settings-nav-advanced"]')
  await searchFor('enable_in_turn_handoff')
  await cdp.waitFor(`Boolean(document.querySelector('[data-testid^="settings-jump-stock-"]'))`,5000,'shared advanced setting search hit')
  await cdp.clickSelector('[data-testid="settings-search-clear"]')
  console.log('[e2e] Native-only appearance search and shared feature search work across sections')
  await cdp.clickSelector('[data-testid="settings-nav-tiers"]')
  await parkMouse()
  await cdp.screenshot('settings-tiers-dark-1366x880.png')
  await verifyAppearanceCustomization(cdp, parkMouse)

  // Switch back to Claude Light & verify streamed LaTeX math rendering (desktop + dark + mobile)
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.clickSelector('[data-testid="palette-claude"]')
  await cdp.clickSelector('[data-testid="mode-light"]')
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.waitFor(
    'document.documentElement.dataset.appearance === "light" && document.documentElement.dataset.palette === "claude"',
    5000,
    'claude light before math showcase',
  )

  // Close inspector so math showcase gets clean editorial width
  const inspectorOpenBeforeMath = await cdp.evalJs(
    'Boolean(document.querySelector(\'[data-testid="inspector-panel"]\'))',
  )
  if (inspectorOpenBeforeMath) await cdp.clickSelector('[data-testid="toggle-inspector"]')

  await cdp.fillSelector('[data-testid="composer-input"]', 'math showcase')
  await cdp.clickSelector('[data-testid="composer-send-btn"]')
  await cdp.waitFor(
    'document.querySelectorAll(\'[data-testid="math-block"] .katex-display\').length >= 6 && document.querySelectorAll(\'[data-testid="math-inline"] .katex\').length >= 1',
    20_000,
    'lazy KaTeX math blocks & inline rendered',
  )
  const mathStats = await cdp.evalJs(`(() => {
    const blocks = document.querySelectorAll('[data-testid="math-block"] .katex-display').length;
    const inlines = document.querySelectorAll('[data-testid="math-inline"] .katex').length;
    const errors = document.querySelectorAll('.katex-error').length;
    const bodyText = document.body?.textContent ?? '';
    const overflow = document.documentElement.scrollWidth > window.innerWidth + 1;
    return { blocks, inlines, errors, hasCurrency: bodyText.includes('$5 到 $10'), overflow };
  })()`)
  assert.ok(mathStats.blocks >= 6, `Expected >= 6 rendered math blocks, got ${mathStats.blocks}`)
  assert.ok(mathStats.inlines >= 1, `Expected >= 1 rendered inline math, got ${mathStats.inlines}`)
  assert.equal(mathStats.errors, 0, `Expected 0 KaTeX errors, got ${mathStats.errors}`)
  assert.equal(mathStats.hasCurrency, true, 'Currency "$5 到 $10" must remain plain text')
  assert.equal(mathStats.overflow, false, 'Wide math formulas must not overflow desktop viewport')
  const scrollMathIntoView = async () => {
    await cdp.evalJs(`(() => {
      const scroller = document.querySelector('[data-testid="timeline-scroller"]');
      if (scroller) scroller.scrollTop = scroller.scrollHeight;
      const firstMath = document.querySelector('[data-testid="math-block"]');
      if (firstMath) firstMath.scrollIntoView({ block: 'center' });
    })()`)
    await sleep(220)
  }
  await scrollMathIntoView()
  await parkMouse()
  await cdp.screenshot('math-render-light-1366x880.png')

  // Capture Dark mode math rendering
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.clickSelector('[data-testid="mode-dark"]')
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.waitFor('document.documentElement.dataset.appearance === "dark"', 5000, 'dark math')
  await scrollMathIntoView()
  await parkMouse()
  await cdp.screenshot('math-render-dark-1366x880.png')

  // Switch back to Claude Light & capture Mobile narrow viewport (390x844) + verify zero overflow
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  await cdp.clickSelector('[data-testid="mode-light"]')
  await cdp.clickSelector('[data-testid="appearance-trigger"]')
  // Reproduce a long actual session title instead of relying on document.scrollWidth
  // (the workspace masks overflow). All three header controls must remain onscreen.
  await cdp.clickSelector('[data-testid="header-title-trigger"]')
  await cdp.clickSelector('[data-testid="session-popover-rename"]')
  const longTitle = '手机端响应式布局长标题测试 '.repeat(12)
  await cdp.fillSelector('[data-testid="rename-session-input"]', longTitle)
  await cdp.clickSelector('[data-testid="rename-session-submit"]')
  await cdp.waitFor('document.querySelector("[data-testid=header-title-trigger]")?.title.startsWith("手机端响应式布局长标题测试")', 5000, 'long title saved')
  for (const width of [320, 360, 390, 430]) {
    await cdp.setViewport(width, 760, true)
    await sleep(180)
    const checks = await cdp.evalJs(`(() => {
      const get = id => document.querySelector('[data-testid="'+id+'"]');
      const within = e => {const r=e?.getBoundingClientRect();return !!(r && r.width>0 && r.height>0 && r.left>=-1 && r.right<=innerWidth+1)};
      const title=get('header-title-trigger')?.querySelector('span.truncate');
      const hud=get('statusline-mobile');
      const hudBtn=get('statusline-mobile-details');
      return {width:innerWidth, menu:within(get('header-toggle-sidebar')), title:within(get('header-title-trigger')), titleTruncated:!!title&&title.scrollWidth>title.clientWidth, inspector:within(get('toggle-inspector')), hud:within(hud), hudHeight:hud?.getBoundingClientRect().height, hudOverflow:!!hudBtn&&hudBtn.scrollWidth>hudBtn.clientWidth+1, desktopDisplay:get('statusline-hud')&&getComputedStyle(get('statusline-hud')).display, composer:within(get('composer-input'))};
    })()`)
    assert.ok(checks.menu && checks.title && checks.titleTruncated && checks.inspector && checks.hud && checks.composer, `${width}: ${JSON.stringify(checks)}`)
    assert.ok(checks.hudHeight <= 44 && !checks.hudOverflow && checks.desktopDisplay === 'none', `${width}: one-line compact HUD ${JSON.stringify(checks)}`)
    await cdp.clickSelector('[data-testid="statusline-mobile-details"]')
    await cdp.waitFor('Boolean(document.querySelector("[data-testid=statusline-mobile-breakdown]"))', 5000, 'tappable HUD breakdown')
    const popup = await cdp.evalJs(`(() => {const p=document.querySelector('[data-testid=statusline-mobile-breakdown]').closest('.ui-pop-content'); const r=p.getBoundingClientRect(); return {left:r.left,right:r.right,width:innerWidth};})()`)
    assert.ok(popup.left>=-1 && popup.right<=popup.width+1, `${width}: HUD popup clipped ${JSON.stringify(popup)}`)
    if (width===320) await cdp.screenshot('mobile-hud-breakdown-320.png')
    await cdp.clickSelector('[data-testid="statusline-mobile-open-context"]')
    await cdp.waitFor('Boolean(document.querySelector("[data-testid=inspector-panel]"))', 5000, 'mobile inspector from HUD')
    await sleep(350) // allow the sliding inspector panel to finish its entry transition
    const toolbar = await cdp.evalJs(`(() => {const tabs=[...document.querySelectorAll('[role=tab][data-testid^=inspector-tab-]')];const close=document.querySelector('[data-testid=inspector-close-btn]');const rects=[...tabs,close].map(e=>{const r=e.getBoundingClientRect();return {id:e.dataset.testid,left:r.left,right:r.right,width:r.width,height:r.height}});return {tabs:tabs.length,rects,allVisible:rects.every(r=>r.left>=-1&&r.right<=innerWidth+1&&r.width>0&&r.height>0)};})()`)
    assert.equal(toolbar.tabs, 6, `${width}: six inspector tabs`)
    assert.equal(toolbar.allVisible, true, `${width}: mobile inspector controls clipped ${JSON.stringify(toolbar.rects)}`)
    await cdp.clickSelector('[data-testid="inspector-tab-diff"]')
    const diffToolbar = await cdp.evalJs(`(() => {const e=document.querySelector('.minar-inspector-actions');const r=e.getBoundingClientRect();return r.left>=-1&&r.right<=innerWidth+1&&e.scrollWidth<=e.clientWidth+1})()`)
    assert.equal(diffToolbar, true, `${width}: diff action strip clipped`)
    if(width===320) await cdp.screenshot('mobile-inspector-320.png')
    await cdp.clickSelector('[data-testid="inspector-close-btn"]')
    await cdp.waitFor('!document.querySelector("[data-testid=inspector-panel]")',5000,'mobile inspector closed')
    console.log(`[e2e] ${width}px actual header bounds, compact HUD/details, six inspector tabs, composer and diff actions passed`)
  }
  await cdp.setViewport(390, 844, true)
  await scrollMathIntoView()
  const mobileOverflow = await cdp.evalJs(
    'document.documentElement.scrollWidth > window.innerWidth + 1',
  )
  assert.equal(mobileOverflow, false, 'Wide math formulas must scroll internally on 390px mobile')
  await parkMouse()
  await cdp.screenshot('mobile-chat-390x844.png')
  console.log(
    `[e2e] Verified lazy KaTeX math rendering (blocks=${mathStats.blocks}, inline=${mathStats.inlines}, errors=0, mobileOverflow=false)!`,
  )

  await cdp.clickSelector('[data-testid="header-toggle-sidebar"]')
  await cdp.waitFor(
    'Boolean(document.querySelector(\'[data-testid="sidebar-close-btn"]\'))',
    10_000,
    'mobile drawer open',
  )
  await parkMouse()
  await cdp.screenshot('mobile-drawer-390x844.png')
}

async function runBrowserSuite(origin, workspaceDir) {
  const { cdp, close } = await launchBrowserCdp()
  const consoleErrors = []
  const pageErrors = []
  const interruptStatuses = []
  const failedHttp = []

  try {
    await cdp.send('Page.enable')
    await cdp.send('Runtime.enable')
    await cdp.send('Network.enable')
    await cdp.setViewport(1366, 880, false)

    cdp.on('Runtime.consoleAPICalled', (evt) => {
      if (evt.type === 'error') {
        const text = (evt.args ?? []).map((a) => a.value ?? a.description ?? '').join(' ')
        consoleErrors.push(text)
        console.error(`[e2e][console.error] ${text}`)
      }
    })
    cdp.on('Runtime.exceptionThrown', (evt) => {
      const msg =
        evt.exceptionDetails?.exception?.description ?? evt.exceptionDetails?.text ?? 'unknown'
      pageErrors.push(msg)
      console.error(`[e2e][pageerror] ${msg}`)
    })
    cdp.on('Network.responseReceived', (evt) => {
      const url = evt.response?.url ?? ''
      const status = evt.response?.status ?? 0
      if (url.endsWith('/api/turn/interrupt')) interruptStatuses.push(status)
      if (status >= 400) failedHttp.push(`${status} ${url}`)
    })

    await cdp.send('Page.addScriptToEvaluateOnNewDocument', {
      source: `window.__cspViolations = [];
        document.addEventListener('securitypolicyviolation', (e) => {
          window.__cspViolations.push(e.violatedDirective + ': ' + e.blockedURI);
        });`,
    })

    await cdp.send('Page.navigate', { url: `${origin}/` })
    await cdp.waitFor(
      'Boolean(document.querySelector(\'[data-testid="minar-app-root"]\')) && Boolean(document.querySelector(\'[data-testid="new-session-btn"]\'))',
      25_000,
      'app mounted & auto-authenticated',
    )
    await cdp.waitFor(
      'document.querySelector(\'[data-testid="connection-status"]\')?.getAttribute("aria-label") === "已连接"',
      20_000,
      'WebSocket connected',
    )
    console.log(
      '[e2e] Pure SolidJS WebUI auto-authenticated & connected to official 1.0.2 /rpc WS!',
    )

    await exerciseConversationAndInspector(cdp, workspaceDir, interruptStatuses)
    await exerciseThemesSettingsAndScreenshots(cdp)

    const cspViolations = (await cdp.evalJs('window.__cspViolations ?? []')) ?? []
    const unexpectedHttp = failedHttp.filter(
      (entry) => !entry.startsWith('401 ') || !entry.endsWith('/auth/session'),
    )
    const unexpectedConsole = consoleErrors.filter((m) => !m.includes('401'))

    assert.deepEqual(cspViolations, [], `CSP violations detected: ${JSON.stringify(cspViolations)}`)
    assert.deepEqual(pageErrors, [], `Page errors detected: ${JSON.stringify(pageErrors)}`)
    assert.deepEqual(
      unexpectedHttp,
      [],
      `Unexpected HTTP errors: ${JSON.stringify(unexpectedHttp)}`,
    )
    assert.deepEqual(
      unexpectedConsole,
      [],
      `Unexpected console errors: ${JSON.stringify(unexpectedConsole)}`,
    )
    console.log('[e2e] Verified 0 CSP violations, 0 page errors, 0 unexpected HTTP/console errors!')
  } finally {
    await close()
  }
}

async function main() {
  assert.ok(fs.existsSync(HARNESS_BIN), `harness binary not found at ${HARNESS_BIN}`)
  console.log(`[e2e] Target harness binary: ${HARNESS_BIN}`)
  verifyDistBundle()

  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'minar-solid-e2e-'))
  const authDir = path.join(tmpRoot, 'auth')
  const dataDir = path.join(tmpRoot, 'data')
  const workspaceDir = path.join(tmpRoot, 'workspace')
  const configPath = path.join(tmpRoot, 'config.json')
  fs.mkdirSync(authDir, { recursive: true })
  fs.mkdirSync(dataDir, { recursive: true })
  fs.mkdirSync(workspaceDir, { recursive: true })
  fs.writeFileSync(path.join(workspaceDir, 'README.md'), '# E2E Workspace\n', 'utf8')

  const provider = await startStreamingMockProvider(buildMockHandler())
  const port = await freePort()
  const origin = `http://127.0.0.1:${port}`
  fs.writeFileSync(configPath, `${JSON.stringify(makeHarnessConfig(provider.url), null, 2)}\n`)

  const stderrBuf = []
  const child = spawn(
    HARNESS_BIN,
    [
      'serve',
      '--no-open',
      '--port',
      String(port),
      '--data-dir',
      dataDir,
      '--auth-dir',
      authDir,
      '--config',
      configPath,
      '--web-dist',
      WEB_DIST_DIR,
    ],
    {
      cwd: workspaceDir,
      env: {
        ...process.env,
        HARNESS_HOME: tmpRoot,
        HARNESS_E2E_MOCK_KEY: 'e2e-mock-secret',
        HARNESS_AGY_BIN: 'no-agy.exe',
      },
      stdio: ['ignore', 'pipe', 'pipe'],
    },
  )
  child.stderr?.on('data', (chunk) => stderrBuf.push(String(chunk)))

  try {
    await waitForServerReady(child, port, stderrBuf)
    console.log(`[e2e] Official harness serve ready at ${origin}`)

    await verifyStrictCspAndCliCoexistence(origin)
    await runBrowserSuite(origin, workspaceDir)
    assert.ok(
      provider.getAbortedStreams() >= 1,
      `Expected >= 1 aborted upstream SSE stream from Stop button, got ${provider.getAbortedStreams()}`,
    )
    await verifyConfigWebDistMount(provider.url, tmpRoot)
    console.log(
      `\n[e2e] ALL OFFICIAL 1.0.2 LIVE E2E CHECKS PASSED! (upstream aborts=${provider.getAbortedStreams()})`,
    )
  } finally {
    await stopChild(child)
    await provider.close()
    await removeDirWithRetry(tmpRoot)
  }
}

await main()
