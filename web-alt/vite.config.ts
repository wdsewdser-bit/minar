import { execFileSync } from 'node:child_process'
import { readdirSync, readFileSync, writeFileSync } from 'node:fs'
import type { ClientRequest, IncomingMessage } from 'node:http'
import { join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { gzipSync } from 'node:zlib'
import tailwindcss from '@tailwindcss/vite'
import { defineConfig, type ProxyOptions } from 'vite'
import solidPlugin from 'vite-plugin-solid'

function deterministicGzip(buf: Buffer): Buffer {
  const gz = gzipSync(buf, { level: 9 })
  // Zero out gzip MTIME (bytes 4..7) and normalize OS byte (byte 9 = Unix 0x03) for reproducible builds.
  if (gz.length >= 10) {
    gz[4] = 0
    gz[5] = 0
    gz[6] = 0
    gz[7] = 0
    gz[9] = 0x03
  }
  return gz
}

function collectFilesRecursive(dir: string): string[] {
  const out: string[] = []
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name)
    if (entry.isDirectory()) out.push(...collectFilesRecursive(full))
    else if (entry.isFile()) out.push(full)
  }
  return out.sort()
}

let commit = 'unknown'
try {
  commit = execFileSync('git', ['rev-parse', 'HEAD'], {
    cwd: fileURLToPath(new URL('.', import.meta.url)),
    encoding: 'utf8',
  }).trim()
  if (
    execFileSync('git', ['status', '--porcelain', '--untracked-files=no'], {
      cwd: fileURLToPath(new URL('.', import.meta.url)),
      encoding: 'utf8',
    }).trim()
  ) {
    commit += '-dirty'
  }
} catch {
  // Non-git build environment
}

const pkg = JSON.parse(readFileSync(new URL('./package.json', import.meta.url), 'utf8')) as {
  version: string
}

const backend = new URL(process.env.HARNESS_DEV_TARGET || 'http://127.0.0.1:8787')
const asLocal: ProxyOptions['configure'] = (proxy) => {
  const rewrite = (out: ClientRequest, req: IncomingMessage) => {
    if (!['127.0.0.1', '::1', '::ffff:127.0.0.1'].includes(req.socket.remoteAddress ?? '')) {
      out.setHeader('host', 'remote.invalid')
      return
    }
    const host = req.headers.host ?? ''
    if (!/^(localhost|127\.0\.0\.1|\[::1\])(:\d+)?$/.test(host)) return
    out.setHeader('host', backend.host)
    if (req.headers.origin === `http://${host}`) out.setHeader('origin', backend.origin)
  }
  proxy.on('proxyReq', rewrite)
  proxy.on('proxyReqWs', rewrite)
}
const route: ProxyOptions = { target: backend.origin, configure: asLocal }

export default defineConfig(({ command }) => ({
  define: {
    __MINAR_ALT_SETTINGS__: JSON.stringify(true),
    __MINAR_UI_COMMIT__: JSON.stringify(command === 'serve' ? 'dev' : commit),
    __MINAR_UI_VERSION__: JSON.stringify(pkg.version),
  },
  resolve: { dedupe: ['solid-js'] },
  plugins: [
    solidPlugin(),
    {
      name: 'scoped-stock-settings-css',
      resolveId(id) {
        if (id === 'virtual:stock-settings.css') return '\0virtual:stock-settings.css'
      },
      load(id) {
        if (id !== '\0virtual:stock-settings.css') return null
        const files = [
          'styles/base.css',
          'components/components.css',
          'features/settings/settings.css',
          'features/providers/providers.css',
          'features/models/models.css',
          'features/auth/auth.css',
          'features/automations/automations.css',
        ]
        const css = files
          .map((file) => {
            const path = fileURLToPath(new URL(`../web/src/${file}`, import.meta.url))
            this.addWatchFile(path)
            return readFileSync(path, 'utf8')
          })
          .join('\n')
        return `@scope (.alt-stock-settings) to (.alt-native-appearance) { ${css} }`
      },
    },
    tailwindcss(),
    // Modern ESNext browsers all support WOFF2; strip legacy .woff/.ttf fallbacks from KaTeX CSS
    // so dist/assets/ stays compact (~20 WOFF2 files instead of 60 font copies).
    {
      name: 'katex-woff2-only',
      enforce: 'pre',
      transform(code, id) {
        if (!id.replace(/\\/g, '/').endsWith('katex/dist/katex.min.css')) return null
        const stripped = code.replace(
          /,\s*url\(fonts\/[^)]+\.(?:woff|ttf)\)\s*format\("[^"]+"\)/g,
          '',
        )
        return { code: stripped, map: null }
      },
    },
    // Precompress all text static assets in dist/ (including public/theme-init.js, favicon.svg,
    // and build-info.json); Minar's `harness serve` prefers `.gz` siblings on every non-index asset.
    {
      name: 'harness-gzip',
      closeBundle() {
        const outDir = resolve(fileURLToPath(new URL('./dist', import.meta.url)))
        for (const full of collectFilesRecursive(outDir)) {
          if (!/\.(js|mjs|css|svg|json)$/.test(full)) continue
          writeFileSync(`${full}.gz`, deterministicGzip(readFileSync(full)))
        }
      },
    },
    {
      name: 'harness-build-marker',
      generateBundle() {
        this.emitFile({
          type: 'asset',
          fileName: 'build-info.json',
          source: JSON.stringify(
            {
              web_commit: commit,
              version: pkg.version,
              target_harness: '1.0.2',
              ui_stack: 'solid-kobalte-tailwind4',
            },
            null,
            2,
          ),
        })
      },
      transformIndexHtml() {
        return [
          { tag: 'meta', attrs: { name: 'harness-build', content: commit }, injectTo: 'head' },
        ]
      },
    },
  ],
  build: {
    target: 'esnext',
    outDir: 'dist',
    emptyOutDir: true,
    // Official harness CSP uses `default-src 'self'` (no `data:` in `font-src`), so never inline
    // small assets such as KaTeX_Size3-Regular.woff2 (< 4 KiB) as `data:` URIs.
    assetsInlineLimit: 0,
    rollupOptions: {
      output: {
        manualChunks(id) {
          if (id.includes('node_modules/katex')) return 'math'
          if (id.includes('node_modules/marked')) return 'markdown'
          if (id.includes('node_modules/@kobalte') || id.includes('node_modules/@floating-ui')) {
            return 'kobalte'
          }
          return undefined
        },
      },
    },
  },
  server: {
    proxy: {
      '/rpc': { ...route, ws: true },
      '/auth': route,
      '/api': route,
      '/healthz': route,
    },
  },
}))
