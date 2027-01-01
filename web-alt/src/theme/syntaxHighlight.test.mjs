import assert from 'node:assert/strict'
import { test } from 'node:test'
import { highlightCodeLines, MAX_HIGHLIGHT_CHARS, resolveCodeLanguage } from './syntaxHighlight.ts'

/**
 * Verifies the lossless reconstruction invariant:
 * every line's spans join back to the exact original line character-for-character,
 * and no empty spans are emitted.
 */
function assertLossless(code, language) {
  const lines = highlightCodeLines(code, language)
  const rawLines = code.split('\n')
  assert.equal(
    lines.length,
    rawLines.length,
    `Line count mismatch for language=${String(language)}`,
  )
  for (let i = 0; i < rawLines.length; i++) {
    const reconstructed = lines[i].map((span) => span.text).join('')
    assert.equal(
      reconstructed,
      rawLines[i],
      `Lossless mismatch at line ${i} for language=${String(language)}`,
    )
    for (const span of lines[i]) {
      assert.ok(span.text.length > 0, `Empty span emitted at line ${i}`)
    }
  }
  return lines
}

function findSpan(line, text) {
  return line.find((span) => span.text === text)
}

test('resolveCodeLanguage normalizes all language aliases cleanly', () => {
  const cases = [
    ['sh', 'shell'],
    ['bash', 'shell'],
    ['zsh', 'shell'],
    ['shell', 'shell'],
    ['console', 'shell'],
    ['pwsh', 'powershell'],
    ['PowerShell', 'powershell'],
    ['ps1', 'powershell'],
    ['cmd', 'cmd'],
    ['bat', 'cmd'],
    ['dos', 'cmd'],
    ['ts', 'ts'],
    ['tsx', 'ts'],
    ['typescript', 'ts'],
    ['js', 'js'],
    ['jsx', 'js'],
    ['mjs', 'js'],
    ['cjs', 'js'],
    ['javascript', 'js'],
    ['rs', 'rust'],
    ['rust', 'rust'],
    ['py', 'python'],
    ['python', 'python'],
    ['go', 'go'],
    ['golang', 'go'],
    ['json', 'json'],
    ['jsonc', 'json'],
    ['yml', 'yaml'],
    ['yaml', 'yaml'],
    ['toml', 'toml'],
    ['sql', 'sql'],
    ['diff', 'diff'],
    ['patch', 'diff'],
    ['c', 'c'],
    ['cpp', 'c'],
    ['h', 'c'],
    ['hpp', 'c'],
    ['java', 'c'],
    ['cs', 'c'],
    ['swift', 'c'],
    ['kt', 'c'],
    ['css', 'css'],
    ['scss', 'css'],
    ['html', 'html'],
    ['xml', 'html'],
    ['svg', 'html'],
    ['language-ts', 'ts'],
    ['  bash title=build.sh  ', 'shell'],
  ]

  for (const [input, expected] of cases) {
    assert.equal(
      resolveCodeLanguage(input, 'x'),
      expected,
      `Alias "${input}" should resolve to "${expected}"`,
    )
  }

  // Explicit unknown / plain labels must NOT trigger CLI auto-detection
  assert.equal(resolveCodeLanguage('text', 'cd /tmp\nls -la'), null)
  assert.equal(resolveCodeLanguage('plaintext', 'git status'), null)
  assert.equal(resolveCodeLanguage('unknownlang', 'cargo test'), null)
})

test('resolveCodeLanguage auto-detects unlabeled shell / PowerShell / CMD blocks and avoids false positives', () => {
  const cliSamples = [
    'cd C:\\Dev\\temp\\minar-1.0.2-windows-x64\n.\\harness.exe serve --port 9000',
    'PS> Get-Process -Name node',
    'PS C:\\Dev\\home> taskkill /PID 10636 /F',
    '$ git status && cargo test --workspace',
    './scripts/deploy.sh --env prod',
    'C:\\Dev\\tools\\nsh.exe check',
    'export NODE_ENV=production\npnpm run build',
    'set PORT=8787\ncurl -fsSL http://127.0.0.1:8787/health',
    '#!/usr/bin/env bash\necho hello',
    '# Restart harness\ncd /opt/minar\ndocker compose up -d',
  ]

  for (const sample of cliSamples) {
    assert.equal(
      resolveCodeLanguage(undefined, sample),
      'shell',
      `Expected unlabeled CLI detection for:\n${sample}`,
    )
    assert.equal(resolveCodeLanguage('', sample), 'shell')
  }

  const nonCliSamples = [
    'The server is now running on port 9000.\nSet the environment variable to customize it.',
    '{"name": "minar", "port": 9000}',
    'export const PORT = 9000;\nexport function start() { return PORT; }',
    'fn main() {\n    println!("hello");\n}',
    'def serve(port: int) -> None:\n    print(port)',
    '<div class="panel">Hello</div>',
    'SELECT id, name FROM sessions WHERE active = 1;',
    '   ',
  ]

  for (const sample of nonCliSamples) {
    assert.equal(
      resolveCodeLanguage(undefined, sample),
      null,
      `Did NOT expect CLI detection for:\n${sample}`,
    )
  }
})

test('highlights unlabeled Windows command block accurately and losslessly', () => {
  const code = 'cd C:\\Dev\\temp\\minar-1.0.2-windows-x64\n.\\harness.exe serve --port 9000'
  assert.equal(resolveCodeLanguage(undefined, code), 'shell')

  const lines = assertLossless(code, undefined)

  assert.deepEqual(lines[0], [
    { text: 'cd', role: 'keyword' },
    { text: ' ', role: 'plain' },
    { text: 'C:\\Dev\\temp\\minar-1.0.2-windows-x64', role: 'string' },
  ])

  assert.deepEqual(lines[1], [
    { text: '.\\harness.exe', role: 'keyword' },
    { text: ' ', role: 'plain' },
    { text: 'serve', role: 'title' },
    { text: ' ', role: 'plain' },
    { text: '--port', role: 'attribute' },
    { text: ' ', role: 'plain' },
    { text: '9000', role: 'number' },
  ])
})

test('highlights PowerShell block with taskkill /PID, $env:PATH, prompt, and block comments', () => {
  const code = [
    '<# Restart local server',
    '   on Windows #>',
    'PS C:\\Dev\\home> $env:PATH = "C:\\tools;$env:PATH"',
    'taskkill /PID 10636 /F',
  ].join('\n')

  const lines = assertLossless(code, 'powershell')

  assert.deepEqual(lines[0], [{ text: '<# Restart local server', role: 'comment' }])
  assert.deepEqual(lines[1], [{ text: '   on Windows #>', role: 'comment' }])

  assert.deepEqual(lines[2], [
    { text: 'PS C:\\Dev\\home> ', role: 'comment' },
    { text: '$env:PATH', role: 'type' },
    { text: ' ', role: 'plain' },
    { text: '=', role: 'operator' },
    { text: ' ', role: 'plain' },
    { text: '"C:\\tools;$env:PATH"', role: 'string' },
  ])

  assert.deepEqual(lines[3], [
    { text: 'taskkill', role: 'keyword' },
    { text: ' ', role: 'plain' },
    { text: '/PID', role: 'attribute' },
    { text: ' ', role: 'plain' },
    { text: '10636', role: 'number' },
    { text: ' ', role: 'plain' },
    { text: '/F', role: 'attribute' },
  ])
})

test('highlights CMD block with :: / REM comments, %PATH%, set, and slash flags', () => {
  const code = [':: Clean env setup', 'REM Stop old daemon', 'set PORT=8787', 'echo %PATH%'].join(
    '\n',
  )

  const lines = assertLossless(code, 'cmd')

  assert.deepEqual(lines[0], [{ text: ':: Clean env setup', role: 'comment' }])
  assert.deepEqual(lines[1], [{ text: 'REM Stop old daemon', role: 'comment' }])
  assert.deepEqual(lines[2], [
    { text: 'set', role: 'keyword' },
    { text: ' ', role: 'plain' },
    { text: 'PORT', role: 'type' },
    { text: '=', role: 'operator' },
    { text: '8787', role: 'number' },
  ])
  assert.deepEqual(lines[3], [
    { text: 'echo', role: 'keyword' },
    { text: ' ', role: 'plain' },
    { text: '%PATH%', role: 'type' },
  ])
})

test('highlights bash block with prompts, pipes, chains, flags, URLs, paths, env vars, strings, and comments', () => {
  const userVar = `${'$'}{USER}`
  const code = [
    '# Run tests and stream logs',
    '$ NODE_ENV=test cargo test --workspace --no-open | rg -n "FAILED" && curl -fsSL https://example.com/health?v=1 > /tmp/out.log',
    `echo $HOME ${userVar} ./script.sh --data-dir=/var/lib/minar`,
  ].join('\n')

  const lines = assertLossless(code, 'bash')

  assert.deepEqual(lines[0], [{ text: '# Run tests and stream logs', role: 'comment' }])

  assert.equal(findSpan(lines[1], '$ ')?.role, 'comment')
  assert.equal(findSpan(lines[1], 'NODE_ENV')?.role, 'type')
  assert.equal(findSpan(lines[1], '=')?.role, 'operator')
  assert.equal(findSpan(lines[1], 'cargo')?.role, 'keyword')
  assert.equal(findSpan(lines[1], 'test')?.role, 'title')
  assert.equal(findSpan(lines[1], '--workspace')?.role, 'attribute')
  assert.equal(findSpan(lines[1], '--no-open')?.role, 'attribute')
  assert.equal(findSpan(lines[1], '|')?.role, 'operator')
  assert.equal(findSpan(lines[1], 'rg')?.role, 'keyword')
  assert.equal(findSpan(lines[1], '-n')?.role, 'attribute')
  assert.equal(findSpan(lines[1], '"FAILED"')?.role, 'string')
  assert.equal(findSpan(lines[1], '&&')?.role, 'operator')
  assert.equal(findSpan(lines[1], 'curl')?.role, 'keyword')
  assert.equal(findSpan(lines[1], '-fsSL')?.role, 'attribute')
  assert.equal(findSpan(lines[1], 'https://example.com/health?v=1')?.role, 'string')
  assert.equal(findSpan(lines[1], '>')?.role, 'operator')
  assert.equal(findSpan(lines[1], '/tmp/out.log')?.role, 'string')

  assert.equal(findSpan(lines[2], 'echo')?.role, 'keyword')
  assert.equal(findSpan(lines[2], '$HOME')?.role, 'type')
  assert.equal(findSpan(lines[2], userVar)?.role, 'type')
  assert.equal(findSpan(lines[2], './script.sh')?.role, 'string')
  assert.equal(findSpan(lines[2], '--data-dir')?.role, 'attribute')
  assert.equal(findSpan(lines[2], '/var/lib/minar')?.role, 'string')
})

test('highlights TypeScript block with keywords, types, functions, decorators, strings, numbers, and comments', () => {
  const tplLiteral = `\`http://127.0.0.1:${'$'}{port}\``
  const code = [
    '// Render block',
    '@sealed',
    'export function formatPort(cfg: ServerConfig): string {',
    '  const port = 9000;',
    `  return ${tplLiteral};`,
    '}',
  ].join('\n')

  const lines = assertLossless(code, 'ts')

  assert.deepEqual(lines[0], [{ text: '// Render block', role: 'comment' }])
  assert.deepEqual(lines[1], [{ text: '@sealed', role: 'attribute' }])
  assert.equal(findSpan(lines[2], 'export')?.role, 'keyword')
  assert.equal(findSpan(lines[2], 'function')?.role, 'keyword')
  assert.equal(findSpan(lines[2], 'formatPort')?.role, 'title')
  assert.equal(findSpan(lines[2], 'ServerConfig')?.role, 'type')
  assert.equal(findSpan(lines[2], 'string')?.role, 'type')
  assert.equal(findSpan(lines[3], 'const')?.role, 'keyword')
  assert.equal(findSpan(lines[3], '9000')?.role, 'number')
  assert.equal(findSpan(lines[4], 'return')?.role, 'keyword')
  assert.equal(findSpan(lines[4], tplLiteral)?.role, 'string')
})

test('highlights Rust block with attributes, macros, lifetimes, char literals, types, and keywords', () => {
  const code = [
    '#[derive(Debug, Clone)]',
    "pub struct Config<'a> {",
    "    pub host: &'a str,",
    '}',
    'pub fn start(port: u16) {',
    "    let sep = ':';",
    '    println!("listening on {port}{sep}");',
    '}',
  ].join('\n')

  const lines = assertLossless(code, 'rust')

  assert.deepEqual(lines[0], [{ text: '#[derive(Debug, Clone)]', role: 'attribute' }])
  assert.equal(findSpan(lines[1], 'pub')?.role, 'keyword')
  assert.equal(findSpan(lines[1], 'struct')?.role, 'keyword')
  assert.equal(findSpan(lines[1], 'Config')?.role, 'type')
  assert.equal(findSpan(lines[1], "'a")?.role, 'type')
  assert.equal(findSpan(lines[2], 'str')?.role, 'type')
  assert.equal(findSpan(lines[4], 'fn')?.role, 'keyword')
  assert.equal(findSpan(lines[4], 'start')?.role, 'title')
  assert.equal(findSpan(lines[4], 'u16')?.role, 'type')
  assert.equal(findSpan(lines[5], "':'")?.role, 'string')
  assert.equal(findSpan(lines[6], 'println!')?.role, 'attribute')
  assert.equal(findSpan(lines[6], '"listening on {port}{sep}"')?.role, 'string')
})

test('highlights JSON, YAML, TOML, SQL, CSS, HTML, and Diff blocks losslessly', () => {
  const jsonCode = '{\n  "host": "127.0.0.1",\n  "port": 9000,\n  "open": false\n}'
  const jsonLines = assertLossless(jsonCode, 'json')
  assert.equal(findSpan(jsonLines[1], '"host"')?.role, 'type')
  assert.equal(findSpan(jsonLines[1], '"127.0.0.1"')?.role, 'string')
  assert.equal(findSpan(jsonLines[2], '"port"')?.role, 'type')
  assert.equal(findSpan(jsonLines[2], '9000')?.role, 'number')
  assert.equal(findSpan(jsonLines[3], 'false')?.role, 'keyword')

  const yamlCode = 'server:\n  port: 8787\n  enabled: true # active'
  const yamlLines = assertLossless(yamlCode, 'yaml')
  assert.equal(findSpan(yamlLines[0], 'server')?.role, 'type')
  assert.equal(findSpan(yamlLines[1], 'port')?.role, 'type')
  assert.equal(findSpan(yamlLines[1], '8787')?.role, 'number')
  assert.equal(findSpan(yamlLines[2], 'true')?.role, 'keyword')
  assert.equal(findSpan(yamlLines[2], '# active')?.role, 'comment')

  const tomlCode = '[server]\nport = 9000\nname = "minar"\nenabled = true'
  const tomlLines = assertLossless(tomlCode, 'toml')
  assert.deepEqual(tomlLines[0], [{ text: '[server]', role: 'title' }])
  assert.equal(findSpan(tomlLines[1], 'port')?.role, 'type')
  assert.equal(findSpan(tomlLines[1], '9000')?.role, 'number')
  assert.equal(findSpan(tomlLines[2], '"minar"')?.role, 'string')
  assert.equal(findSpan(tomlLines[3], 'true')?.role, 'keyword')

  const diffCode = [
    'diff --git a/a.ts b/a.ts',
    '--- a/a.ts',
    '+++ b/a.ts',
    '@@ -1,2 +1,2 @@',
    '-const oldVal = 1;',
    '+const newVal = 2;',
    ' export {};',
  ].join('\n')
  const diffLines = assertLossless(diffCode, 'diff')
  assert.deepEqual(diffLines[0], [{ text: 'diff --git a/a.ts b/a.ts', role: 'comment' }])
  assert.deepEqual(diffLines[1], [{ text: '--- a/a.ts', role: 'comment' }])
  assert.deepEqual(diffLines[2], [{ text: '+++ b/a.ts', role: 'comment' }])
  assert.deepEqual(diffLines[3], [{ text: '@@ -1,2 +1,2 @@', role: 'title' }])
  assert.deepEqual(diffLines[4], [{ text: '-const oldVal = 1;', role: 'keyword' }])
  assert.deepEqual(diffLines[5], [{ text: '+const newVal = 2;', role: 'string' }])
  assert.deepEqual(diffLines[6], [{ text: ' export {};', role: 'plain' }])

  const htmlCode = '<!-- note -->\n<div class="box">Hello</div>'
  const htmlLines = assertLossless(htmlCode, 'html')
  assert.deepEqual(htmlLines[0], [{ text: '<!-- note -->', role: 'comment' }])
  assert.equal(findSpan(htmlLines[1], 'div')?.role, 'keyword')
  assert.equal(findSpan(htmlLines[1], 'class')?.role, 'attribute')
  assert.equal(findSpan(htmlLines[1], '"box"')?.role, 'string')

  const cssCode = '@media screen {\n  --gap: 12px;\n  color: #faf9f5;\n}'
  const cssLines = assertLossless(cssCode, 'css')
  assert.equal(findSpan(cssLines[0], '@media')?.role, 'keyword')
  assert.equal(findSpan(cssLines[1], '--gap')?.role, 'type')
  assert.equal(findSpan(cssLines[1], '12px')?.role, 'number')
  assert.equal(findSpan(cssLines[2], 'color')?.role, 'attribute')
  assert.equal(findSpan(cssLines[2], '#faf9f5')?.role, 'number')

  const sqlCode = '-- fetch\nSELECT id FROM sessions WHERE port = 9000;'
  const sqlLines = assertLossless(sqlCode, 'sql')
  assert.deepEqual(sqlLines[0], [{ text: '-- fetch', role: 'comment' }])
  assert.equal(findSpan(sqlLines[1], 'SELECT')?.role, 'keyword')
  assert.equal(findSpan(sqlLines[1], '9000')?.role, 'number')

  const pyCode =
    '@dataclass\ndef serve(host: str, port: int = 9000) -> None:\n    """Start server"""\n    return None'
  const pyLines = assertLossless(pyCode, 'python')
  assert.deepEqual(pyLines[0], [{ text: '@dataclass', role: 'attribute' }])
  assert.equal(findSpan(pyLines[1], 'def')?.role, 'keyword')
  assert.equal(findSpan(pyLines[1], 'serve')?.role, 'title')
  assert.equal(findSpan(pyLines[1], 'str')?.role, 'type')
  assert.equal(findSpan(pyLines[1], '9000')?.role, 'number')
  assert.equal(findSpan(pyLines[2], '"""Start server"""')?.role, 'string')

  const goCode = 'package main\nfunc listen(addr string) error {\n\treturn nil\n}'
  const goLines = assertLossless(goCode, 'go')
  assert.equal(findSpan(goLines[0], 'package')?.role, 'keyword')
  assert.equal(findSpan(goLines[1], 'func')?.role, 'keyword')
  assert.equal(findSpan(goLines[1], 'listen')?.role, 'title')
  assert.equal(findSpan(goLines[1], 'string')?.role, 'type')
  assert.equal(findSpan(goLines[1], 'error')?.role, 'type')

  const cCode = '#include <stdio.h>\nint main(void) { return 0; }'
  const cLines = assertLossless(cCode, 'c')
  assert.equal(findSpan(cLines[0], '#include')?.role, 'attribute')
  assert.equal(findSpan(cLines[1], 'int')?.role, 'type')
  assert.equal(findSpan(cLines[1], 'main')?.role, 'title')
  assert.equal(findSpan(cLines[1], 'return')?.role, 'keyword')
  assert.equal(findSpan(cLines[1], '0')?.role, 'number')
})

test('enforces MAX_HIGHLIGHT_CHARS cap and preserves empty / CRLF lines losslessly', () => {
  assert.equal(MAX_HIGHLIGHT_CHARS, 40_000)
  const huge = 'const x = 1;\n'.repeat(3500)
  assert.ok(huge.length > MAX_HIGHLIGHT_CHARS)
  const hugeLines = assertLossless(huge, 'ts')
  for (const line of hugeLines) {
    for (const span of line) {
      assert.equal(span.role, 'plain')
    }
  }

  assert.deepEqual(highlightCodeLines('', 'ts'), [[]])
  assertLossless('cd C:\\Dev\r\n.\\harness.exe serve --port 9000', undefined)
  assertLossless('echo "unterminated\nnext line', 'bash')
  assertLossless(
    'pushd C:\\Dev\\personal\\minar\\ui && & "$env:LOCALAPPDATA\\nsh\\bin\\nsh.exe" check',
    'pwsh',
  )
})

test('incremental streaming highlight preserves completed line identity and handles multi-line comments safely', () => {
  const lines = [
    'const a = 1',
    'const b = 2',
    'export function add(x: number, y: number): number {',
    '  return x + y',
    '}',
  ]
  let prev = []
  let lineChurn = 0
  for (let i = 1; i <= lines.length; i += 1) {
    const snippet = lines.slice(0, i).join('\n')
    const cur = assertLossless(snippet, 'ts')
    if (prev.length >= 2) {
      // Every previously completed line (0..prev.length - 2) must keep exact array reference identity
      for (let j = 0; j < prev.length - 1; j += 1) {
        if (prev[j] !== cur[j]) lineChurn += 1
      }
    }
    prev = cur
  }
  assert.equal(lineChurn, 0, `Expected 0 line ref churn on safe TS streaming, got ${lineChurn}`)

  // Multi-line block comment must NOT reuse stale lines inaccurately
  const commentLines = [
    '/* start comment',
    'const stillComment = 1',
    'end comment */',
    'const real = 42',
  ]
  let finalResult = []
  for (let i = 1; i <= commentLines.length; i += 1) {
    finalResult = assertLossless(commentLines.slice(0, i).join('\n'), 'ts')
  }
  assert.equal(finalResult[1][0]?.role, 'comment', 'Line inside multi-line comment stays comment')
  assert.equal(findSpan(finalResult[3], 'const')?.role, 'keyword')
})
