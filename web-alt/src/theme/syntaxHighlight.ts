import type { SyntaxTokens } from './tokens.ts'

/**
 * Dependency-free syntax highlighter for Minar code blocks.
 *
 * Pure TypeScript with ZERO NSH runtime imports so both Node unit tests
 * (`node --test`) and NSH TSX components can import this module directly.
 *
 * Lossless invariant: joining `span.text` across every line returned by
 * `highlightCodeLines(code, language)` always reconstructs the exact original
 * line character-for-character (`lines.map(l => l.map(s => s.text).join("")).join("\n") === code`).
 */

export type SyntaxRole = keyof SyntaxTokens | 'plain'

export interface SyntaxSpan {
  readonly text: string
  readonly role: SyntaxRole
}

/** Code blocks longer than this threshold return plain spans so huge pastes never stall UI layout. */
export const MAX_HIGHLIGHT_CHARS = 40_000

const LANGUAGE_ALIASES: Readonly<Record<string, string>> = {
  sh: 'shell',
  bash: 'shell',
  zsh: 'shell',
  shell: 'shell',
  console: 'shell',
  fish: 'shell',
  ash: 'shell',
  dash: 'shell',
  ksh: 'shell',
  terminal: 'shell',

  pwsh: 'powershell',
  powershell: 'powershell',
  ps1: 'powershell',
  ps: 'powershell',
  psm1: 'powershell',
  psd1: 'powershell',

  cmd: 'cmd',
  bat: 'cmd',
  dos: 'cmd',
  batch: 'cmd',
  dosbatch: 'cmd',
  winbatch: 'cmd',

  ts: 'ts',
  tsx: 'ts',
  typescript: 'ts',
  mts: 'ts',
  cts: 'ts',

  js: 'js',
  jsx: 'js',
  mjs: 'js',
  cjs: 'js',
  javascript: 'js',

  rs: 'rust',
  rust: 'rust',

  py: 'python',
  python: 'python',
  python3: 'python',
  pyi: 'python',

  go: 'go',
  golang: 'go',

  json: 'json',
  jsonc: 'json',
  json5: 'json',
  jsonl: 'json',

  yml: 'yaml',
  yaml: 'yaml',

  toml: 'toml',

  sql: 'sql',
  sqlite: 'sql',
  postgres: 'sql',
  postgresql: 'sql',
  mysql: 'sql',
  plsql: 'sql',

  diff: 'diff',
  patch: 'diff',

  c: 'c',
  cpp: 'c',
  'c++': 'c',
  cc: 'c',
  cxx: 'c',
  h: 'c',
  hpp: 'c',
  java: 'c',
  cs: 'c',
  csharp: 'c',
  swift: 'c',
  kt: 'c',
  kotlin: 'c',
  scala: 'c',
  objc: 'c',

  css: 'css',
  scss: 'css',
  less: 'css',

  html: 'html',
  htm: 'html',
  xhtml: 'html',
  xml: 'html',
  svg: 'html',
  vue: 'html',
}

const words = (list: string): ReadonlySet<string> => new Set(list.split(' '))

/** Unambiguous CLI executables used for unlabeled command-block detection. */
const CLI_DETECT_VERBS = words(
  'cd ls dir cat echo curl git cargo npm pnpm bun yarn node python python3 uv uvx pip pip3 docker kubectl ssh scp rg fd taskkill tasklist powershell pwsh cmd mkdir rmdir rm cp mv touch chmod chown ln pwd which where whoami kill pkill ps env unset source sudo apt apt-get brew winget scoop choco npx pnpx bunx rustc rustup cmake just gh rsync tar zip unzip 7z wget jq yq sed awk grep xargs netstat ipconfig ping nslookup dotnet java javac mvn gradle flutter adb sqlite3 psql mysql redis-cli helm terraform aws gcloud az nsh pushd popd cls type copy del move ren xcopy robocopy',
)

/** Multi-command subcommands highlighted as `title` immediately after a CLI command verb. */
const CLI_SUBCOMMANDS = words(
  'serve test run build check install add push pull commit status diff start stop restart init new create delete remove rm list ls show get set update upgrade publish deploy exec logs ps up down dev fmt lint clippy doc bench clean fetch merge rebase checkout switch branch tag stash log reset revert clone apply describe edit login logout config info help version watch preview bundle pack package sync migrate seed prune inspect compose images volume network search audit outdated uninstall link unlink doctor repair verify format analyze export import restore backup pair connect disconnect daemon agent chat ask shell repl eval compile parse validate generate gen exec-file',
)

/** Commands whose first argument is a path, text, or pattern rather than a subcommand. */
const NON_SUBCOMMAND_VERBS = words(
  'cd pushd popd ls dir cat type echo printf rm del rmdir cp copy mv move mkdir touch chmod chown ln export set unset curl wget rg fd grep sed awk kill pkill taskkill ssh scp ping sleep source which where head tail less more wc sort uniq tee tar zip unzip 7z',
)

/** Wrapper commands that delegate to a following command verb. */
const CLI_WRAPPER_VERBS = words('sudo env time command nohup exec nice ionice watch')

/** Shell / PowerShell control-flow keywords. */
const CLI_CONTROL_KEYWORDS = words(
  'if then else elif elseif fi for foreach in do done while until case esac function select return exit local readonly export unset set source param try catch finally throw switch break continue begin process end',
)

/** Lowercase Unix root directory names that should be treated as paths rather than Windows slash flags. */
const UNIX_ROOT_DIRS = words(
  'bin boot dev etc home lib lib64 media mnt opt proc root run sbin srv sys tmp usr var',
)

const CLI_PROMPT_RE =
  /^(?:PS(?:\s+[^>\r\n]*)?>[ \t]*|[A-Za-z]:\\[^>\r\n]*>[ \t]*|\$[ \t]+|>[ \t]+)/i
const CLI_SHEBANG_RE =
  /^#!\/(?:usr\/bin\/env[ \t]+)?(?:ba|z|da|a|k|fi)?sh\b|^#!\/usr\/bin\/env[ \t]+pwsh\b/i
const PS_CMDLET_RE =
  /^(?:Get|Set|New|Remove|Stop|Start|Restart|Invoke|Test|Select|Where|ForEach|Write|Read|Out|Copy|Move|Rename|Clear|Import|Export|Enter|Exit|Resolve|Join|Split|ConvertTo|ConvertFrom|Measure|Sort|Group|Format|Enable|Disable|Add|Update|Wait|Watch|Show|Push|Pop)-[A-Za-z][A-Za-z0-9]*\b/
const CODE_DISQUALIFIER_RE =
  /^(?:[{[\]<>]|import\s+|export\s+(?:default|const|let|var|function|async|class|interface|type|enum|\{|\*)\b|(?:const|let|var|function|class|interface|enum|namespace)\s+[A-Za-z_$]|type\s+[A-Za-z_$][A-Za-z0-9_$]*\s*=|(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:fn|struct|enum|trait|impl|mod|use)\s+|def\s+[A-Za-z_][A-Za-z0-9_]*\s*\(|from\s+[A-Za-z0-9_.]+\s+import\s+|package\s+[A-Za-z_]|func\s+(?:\([^)]*\)\s*)?[A-Za-z_]|#include\b|SELECT\s+.+\s+FROM\b|CREATE\s+(?:TABLE|INDEX|VIEW)\b|return\s+)/i

function isWordChar(ch: string): boolean {
  const c = ch.charCodeAt(0)
  return (
    (c >= 97 && c <= 122) || (c >= 65 && c <= 90) || (c >= 48 && c <= 57) || c === 95 || c === 36
  )
}

function isIdentStart(ch: string): boolean {
  const c = ch.charCodeAt(0)
  return (c >= 97 && c <= 122) || (c >= 65 && c <= 90) || c === 95 || c === 36
}

function isAsciiDigit(ch: string): boolean {
  const c = ch.charCodeAt(0)
  return c >= 48 && c <= 57
}

function isAsciiLetter(ch: string): boolean {
  const c = ch.charCodeAt(0)
  return (c >= 97 && c <= 122) || (c >= 65 && c <= 90)
}

function isSpace(ch: string): boolean {
  return ch === ' ' || ch === '\t' || ch === '\n' || ch === '\r'
}

function isInlineSpace(ch: string): boolean {
  return ch === ' ' || ch === '\t'
}

function isPascalCaseType(word: string): boolean {
  if (word.length < 2) return false
  const first = word.charCodeAt(0)
  if (first < 65 || first > 90) return false
  for (let i = 1; i < word.length; i++) {
    const c = word.charCodeAt(i)
    if (c >= 97 && c <= 122) return true
  }
  return false
}

const AMBIGUOUS_CLI_PROSE_VERBS = new Set(['type', 'cat', 'dir', 'ps', 'echo'])
const CLI_LEADING_LINE_PATTERNS: readonly RegExp[] = [
  CLI_PROMPT_RE,
  /^\.[\\/][^\s]+/,
  /^[A-Za-z]:[\\/][^\s]+/,
  /^"(?:[A-Za-z]:[\\/]|\.[\\/])[^"]+"(?:\s|$)/,
  /^&\s+(?:"[^"]+"|\.[\\/]\S+|[A-Za-z]:[\\/]\S+|\$env:[A-Za-z_])/i,
  /^\$env:[A-Za-z_][A-Za-z0-9_]*\b/i,
  PS_CMDLET_RE,
  /^[A-Z_][A-Z0-9_]*=(?:"[^"]*"|'[^']*'|\S+)/,
]

function matchesSpecialCliVerb(
  verb: string,
  lower: string,
  rest: string,
  isLowerOrAllCaps: boolean,
): boolean | null {
  if (lower === 'export') {
    return isLowerOrAllCaps && /^[A-Za-z_][A-Za-z0-9_]*(?:=|$|\s+#)/.test(rest)
  }
  if (lower === 'set') {
    return (
      isLowerOrAllCaps &&
      (rest === '' ||
        /^-[A-Za-z]/.test(rest) ||
        /^\/[A-Za-z]\b/.test(rest) ||
        /^"?[A-Za-z_][A-Za-z0-9_]*=/.test(rest))
    )
  }
  if (lower === 'go') {
    return (
      verb === 'go' &&
      /^(?:run|test|build|mod|get|vet|fmt|install|env|version|work|generate|clean|doc|tool)\b/.test(
        rest,
      )
    )
  }
  return null
}

function isCliCommandLine(trimmed: string): boolean {
  if (!trimmed) return false
  if (CLI_LEADING_LINE_PATTERNS.some((re) => re.test(trimmed))) return true

  const firstMatch = /^([A-Za-z0-9_.-]+)(?:\s+([\s\S]*))?$/.exec(trimmed)
  if (!firstMatch) return false
  const verb = firstMatch[1]
  const rest = firstMatch[2] ?? ''
  if (rest.startsWith('(') || rest.startsWith('{') || verb.endsWith(':')) return false

  const lower = verb.toLowerCase()
  const isLowerOrAllCaps = verb === lower || (verb.length >= 2 && verb === verb.toUpperCase())
  const special = matchesSpecialCliVerb(verb, lower, rest, isLowerOrAllCaps)
  if (special !== null) return special

  if (CLI_DETECT_VERBS.has(lower) && isLowerOrAllCaps) {
    const looksLikeProse =
      AMBIGUOUS_CLI_PROSE_VERBS.has(lower) &&
      rest.length > 0 &&
      /^[A-Z][a-z]+\s+[a-z]+\s+[a-z]+/.test(rest)
    return !looksLikeProse
  }

  return (
    /^[a-z0-9][a-z0-9._-]*\.exe$/i.test(verb) ||
    (/^[a-z][a-z0-9_-]{1,24}$/.test(verb) &&
      /(?:^|\s)(?:--[a-z0-9][a-z0-9-]*|\/[A-Z]{1,4}\b)/.test(rest))
  )
}

function isCliLineComment(trimmed: string): boolean {
  return trimmed.startsWith('#') || trimmed.startsWith('::') || /^REM(?:\s|$)/i.test(trimmed)
}

function looksLikeCliCode(code: string): boolean {
  const rawLines = code.split('\n')
  let inspected = 0
  let candidates = 0
  let matched = 0
  let continued = false

  for (let i = 0; i < rawLines.length && inspected < 8; i++) {
    const trimmed = rawLines[i].trim()
    if (!trimmed) {
      continued = false
      continue
    }
    inspected++
    if (i === 0 && CLI_SHEBANG_RE.test(trimmed)) return true
    if (continued) {
      continued = /(?:\s\\|`| \^)$/.test(trimmed)
      continue
    }
    if (isCliLineComment(trimmed)) continue
    if (CODE_DISQUALIFIER_RE.test(trimmed)) return false
    candidates++
    if (isCliCommandLine(trimmed)) matched++
    continued = /(?:\s\\|`|\^)$/.test(trimmed)
  }

  return matched > 0 && matched * 2 >= candidates
}

/**
 * Resolves a fence language hint (or inspects unlabeled code for CLI commands)
 * into a canonical highlighter language key, or `null` for plain text.
 */
export function resolveCodeLanguage(language: string | undefined, code: string): string | null {
  const raw = (language ?? '').trim()
  if (raw.length > 0) {
    const stripped = raw.toLowerCase().replace(/^language-/, '')
    const firstWord = /^[\w+#.-]+/.exec(stripped)?.[0] ?? ''
    if (!firstWord) return null
    return LANGUAGE_ALIASES[firstWord] ?? null
  }
  if (!code.trim()) return null
  return looksLikeCliCode(code) ? 'shell' : null
}

function splitTokensIntoLines(tokens: readonly SyntaxSpan[], lineCount: number): SyntaxSpan[][] {
  const lines: SyntaxSpan[][] = Array.from({ length: lineCount }, () => [])
  let lineIdx = 0

  const pushSpan = (role: SyntaxRole, text: string): void => {
    if (!text) return
    const line = lines[lineIdx]
    if (!line) return
    const prev = line[line.length - 1]
    if (prev && prev.role === role) {
      line[line.length - 1] = { text: prev.text + text, role }
    } else {
      line.push({ text, role })
    }
  }

  for (let i = 0; i < tokens.length; i++) {
    const token = tokens[i]
    if (!token.text.includes('\n')) {
      pushSpan(token.role, token.text)
      continue
    }
    const parts = token.text.split('\n')
    for (let p = 0; p < parts.length; p++) {
      if (p > 0) lineIdx++
      if (parts[p].length > 0) {
        pushSpan(token.role, parts[p])
      }
    }
  }

  return lines
}

function plainLines(code: string): SyntaxSpan[][] {
  return code.split('\n').map((line) => (line.length > 0 ? [{ text: line, role: 'plain' }] : []))
}

function pushSpan(out: SyntaxSpan[], role: SyntaxRole, text: string): void {
  if (!text) return
  const prev = out[out.length - 1]
  if (prev && prev.role === role) {
    out[out.length - 1] = { text: prev.text + text, role }
  } else {
    out.push({ text, role })
  }
}

// ── First-Class Command-Line Highlighter (shell / powershell / cmd) ──────────

type CliDialect = 'shell' | 'powershell' | 'cmd'

function hasLaterQuoteOnLine(code: string, from: number): boolean {
  const lineEnd = code.indexOf('\n', from)
  const limit = lineEnd < 0 ? code.length : lineEnd
  const nextQuote = code.indexOf('"', from)
  return nextQuote !== -1 && nextQuote < limit
}

function readCliSingleQuoted(code: string, start: number, dialect: CliDialect): number {
  const n = code.length
  let i = start + 1
  while (i < n && code[i] !== '\n') {
    if (dialect === 'powershell' && code[i] === "'" && code[i + 1] === "'") {
      i += 2
      continue
    }
    if (code[i] === "'") return i + 1
    i++
  }
  return i
}

function readCliDoubleQuoted(code: string, start: number, dialect: CliDialect): number {
  const n = code.length
  let i = start + 1
  while (i < n && code[i] !== '\n') {
    const c = code[i]
    if (dialect === 'powershell' && c === '`' && i + 1 < n && code[i + 1] !== '\n') {
      i += 2
      continue
    }
    if (dialect === 'shell' && c === '\\' && i + 1 < n && code[i + 1] !== '\n') {
      if (code[i + 1] === '"' && !hasLaterQuoteOnLine(code, i + 2)) return i + 2
      i += 2
      continue
    }
    if (c === '"') return i + 1
    i++
  }
  return i
}

function readCliQuoted(code: string, start: number, quote: string, dialect: CliDialect): number {
  return quote === '"'
    ? readCliDoubleQuoted(code, start, dialect)
    : readCliSingleQuoted(code, start, dialect)
}

function isWindowsSlashFlag(token: string, dialect: CliDialect): boolean {
  if (!token.startsWith('/') || token.length < 2) return false
  const body = token.slice(1)
  // Multi-segment Unix paths (`/usr/bin`, `/tmp/foo`) or files with extensions (`/foo.log`) are paths.
  if (body.includes('/') || body.includes('.')) return false
  if (body === '?') return true
  if (/^[A-Z][A-Z0-9_-]*(?::[A-Za-z0-9_.-]+)?$/.test(body)) return true
  if (/^[A-Za-z]$/.test(body)) return true
  if (dialect === 'cmd' && /^[A-Za-z][A-Za-z0-9_-]*(?::[A-Za-z0-9_.-]+)?$/.test(body)) {
    return !UNIX_ROOT_DIRS.has(body.toLowerCase())
  }
  return false
}

function matchCliOperator(code: string, i: number): string | null {
  const three = code.slice(i, i + 3)
  if (three === '<<<' || three === '2>>' || three === '1>>') return three
  const four = code.slice(i, i + 4)
  if (four === '2>&1' || four === '1>&2') return four
  const two = code.slice(i, i + 2)
  if (
    two === '&&' ||
    two === '||' ||
    two === '>>' ||
    two === '<<' ||
    two === '|&' ||
    two === '&>' ||
    two === '>&' ||
    two === '<&' ||
    two === '2>' ||
    two === '1>' ||
    two === ';;'
  ) {
    return two
  }
  const c = code[i]
  if (c === '|' || c === ';' || c === '>' || c === '<' || c === '=' || c === '&') {
    return c
  }
  return null
}

function matchCliEnvVar(code: string, i: number): number {
  const c = code[i]
  if (c === '$') {
    const rest = code.slice(i)
    const psScoped = /^\$(?:env|global|script|local|private|using):[A-Za-z_][A-Za-z0-9_]*/i.exec(
      rest,
    )
    if (psScoped) return i + psScoped[0].length
    const braced = /^\$\{[^}\r\n]+\}/.exec(rest)
    if (braced) return i + braced[0].length
    const simple = /^\$(?:[A-Za-z_][A-Za-z0-9_]*|[0-9@*#?$!-])/.exec(rest)
    if (simple) return i + simple[0].length
  } else if (c === '%') {
    const rest = code.slice(i)
    const cmdVar = /^%[A-Za-z_][A-Za-z0-9_.-]*%/.exec(rest)
    if (cmdVar) return i + cmdVar[0].length
    const cmdArg = /^%~?[0-9*](?![A-Za-z0-9_])/.exec(rest)
    if (cmdArg) return i + cmdArg[0].length
  }
  return -1
}

function isCliTokenBoundaryAfter(code: string, pos: number): boolean {
  if (pos >= code.length) return true
  const c = code[pos]
  return (
    isSpace(c) ||
    c === '|' ||
    c === '&' ||
    c === ';' ||
    c === '>' ||
    c === '<' ||
    c === '=' ||
    c === ')' ||
    c === '(' ||
    c === ',' ||
    c === ']' ||
    c === '}'
  )
}

interface CliScanState {
  i: number
  atLineStart: boolean
  expectCmd: boolean
  expectSubcmd: boolean
  expectEnvName: boolean
  expectAssignValue: boolean
  resumeCmdAfterAssign: boolean
  lineContinued: boolean
  readonly dialect: CliDialect
}

const CLI_CHAIN_OPS = new Set(['|', '&&', '||', ';', ';;', '|&', '&'])
const CLI_CMD_FOLLOW_KW = new Set(['then', 'do', 'else', 'elif'])
const CLI_ENV_DECL_KW = new Set(['export', 'set', 'unset', 'local', 'readonly'])
const CLI_TOKEN_BREAK_CHARS = new Set(['|', '&', ';', '>', '<', '(', ')', '"', "'", '='])

function finishCliAssignValue(s: CliScanState): void {
  if (!s.expectAssignValue) return
  s.expectAssignValue = false
  s.expectCmd = s.resumeCmdAfterAssign
  s.resumeCmdAfterAssign = false
}

function tryScanCliTrivia(code: string, s: CliScanState, out: SyntaxSpan[]): boolean {
  const c = code[s.i]
  if (c === '\n') {
    pushSpan(out, 'plain', '\n')
    s.i++
    s.atLineStart = true
    s.expectAssignValue = false
    s.resumeCmdAfterAssign = false
    if (!s.lineContinued) {
      s.expectCmd = true
      s.expectSubcmd = false
      s.expectEnvName = false
    }
    s.lineContinued = false
    return true
  }
  if (c === '\r') {
    pushSpan(out, 'plain', '\r')
    s.i++
    return true
  }
  if (isInlineSpace(c)) {
    let j = s.i + 1
    while (j < code.length && isInlineSpace(code[j])) j++
    pushSpan(out, 'plain', code.slice(s.i, j))
    s.i = j
    finishCliAssignValue(s)
    return true
  }
  if (!s.atLineStart) return false
  s.atLineStart = false
  const lineEnd = code.indexOf('\n', s.i)
  const promptMatch = CLI_PROMPT_RE.exec(code.slice(s.i, lineEnd < 0 ? code.length : lineEnd))
  if (!promptMatch) return false
  pushSpan(out, 'comment', promptMatch[0])
  s.i += promptMatch[0].length
  s.expectCmd = true
  s.expectSubcmd = false
  s.expectEnvName = false
  return true
}

function isCliLineContinuation(code: string, pos: number, dialect: CliDialect): boolean {
  const c = code[pos]
  const isContChar =
    c === '\\' || (dialect === 'powershell' && c === '`') || (dialect === 'cmd' && c === '^')
  if (!isContChar) return false
  return (
    pos + 1 === code.length ||
    code[pos + 1] === '\n' ||
    (code[pos + 1] === '\r' && code[pos + 2] === '\n')
  )
}

function tryScanCliCommentOrCont(code: string, s: CliScanState, out: SyntaxSpan[]): boolean {
  const i = s.i
  const n = code.length
  const c = code[i]
  if (code.startsWith('<#', i)) {
    const end = code.indexOf('#>', i + 2)
    const stop = end < 0 ? n : end + 2
    pushSpan(out, 'comment', code.slice(i, stop))
    s.i = stop
    return true
  }
  const isLineComment =
    (c === '#' && (i === 0 || isSpace(code[i - 1]))) ||
    (s.expectCmd && (code.startsWith('::', i) || /^REM(?=[ \t\r\n]|$)/i.test(code.slice(i, i + 4))))
  if (isLineComment) {
    const end = code.indexOf('\n', i)
    const stop = end < 0 ? n : end
    pushSpan(out, 'comment', code.slice(i, stop))
    s.i = stop
    return true
  }
  if (isCliLineContinuation(code, i, s.dialect)) {
    pushSpan(out, 'operator', c)
    s.lineContinued = true
    s.i++
    return true
  }
  return false
}

function tryScanCliSyntaxChar(code: string, s: CliScanState, out: SyntaxSpan[]): boolean {
  const i = s.i
  const c = code[i]
  if (c === '"' || c === "'") {
    const stop = readCliQuoted(code, i, c, s.dialect)
    pushSpan(out, 'string', code.slice(i, stop))
    s.i = stop
    if (s.expectAssignValue) finishCliAssignValue(s)
    else if (s.expectCmd) {
      s.expectCmd = false
      s.expectSubcmd = true
    } else s.expectSubcmd = false
    s.expectEnvName = false
    return true
  }
  if (c === '(' || c === ')' || c === '{' || c === '}') {
    pushSpan(out, 'plain', c)
    if (c === '(') {
      s.expectCmd = true
      s.expectSubcmd = false
    }
    s.i++
    return true
  }
  if (code.startsWith('$(', i)) {
    pushSpan(out, 'operator', '$(')
    s.expectCmd = true
    s.expectSubcmd = false
    s.i += 2
    return true
  }
  const op = matchCliOperator(code, i)
  if (!op) return false
  pushSpan(out, 'operator', op)
  s.i += op.length
  s.expectSubcmd = false
  if (CLI_CHAIN_OPS.has(op)) {
    s.expectCmd = true
    s.expectEnvName = false
  }
  return true
}

function tryScanCliEnvAssign(code: string, s: CliScanState, out: SyntaxSpan[]): boolean {
  const i = s.i
  const n = code.length
  const c = code[i]
  if (!(s.expectCmd || s.expectEnvName) || !isIdentStart(c) || c === '$') return false
  let j = i + 1
  while (j < n && isWordChar(code[j]) && code[j] !== '$') j++
  if (j < n && code[j] === '=') {
    pushSpan(out, 'type', code.slice(i, j))
    pushSpan(out, 'operator', '=')
    s.i = j + 1
    s.resumeCmdAfterAssign = s.expectCmd
    s.expectCmd = false
    s.expectEnvName = false
    s.expectSubcmd = false
    s.expectAssignValue = true
    return true
  }
  if (s.expectEnvName && isCliTokenBoundaryAfter(code, j)) {
    pushSpan(out, 'type', code.slice(i, j))
    s.i = j
    s.expectEnvName = false
    return true
  }
  return false
}

function tryScanCliVarOrUrl(code: string, s: CliScanState, out: SyntaxSpan[]): boolean {
  const i = s.i
  const envEnd = matchCliEnvVar(code, i)
  if (envEnd > i) {
    pushSpan(out, 'type', code.slice(i, envEnd))
    s.i = envEnd
    if (s.expectAssignValue) finishCliAssignValue(s)
    else s.expectCmd = false
    s.expectSubcmd = false
    s.expectEnvName = false
    return true
  }
  if (tryScanCliEnvAssign(code, s, out)) return true
  if (s.expectCmd || !isAsciiLetter(code[i])) return false
  const urlMatch = /^(?:https?|wss?|file|ssh|git|ftp):\/\/[^\s"'|;<>()]+/i.exec(code.slice(i))
  if (!urlMatch) return false
  const chainIdx = urlMatch[0].search(/&&|\|\|/)
  const urlText = chainIdx >= 0 ? urlMatch[0].slice(0, chainIdx) : urlMatch[0]
  pushSpan(out, 'string', urlText)
  s.i += urlText.length
  s.expectSubcmd = false
  finishCliAssignValue(s)
  return true
}

function isCliFlagToken(token: string, dialect: CliDialect): boolean {
  if (token.startsWith('--') && token.length > 2) {
    return isAsciiLetter(token[2]) || isAsciiDigit(token[2])
  }
  if (token.startsWith('-') && token.length > 1) {
    return isAsciiLetter(token[1]) || token[1] === '?'
  }
  return isWindowsSlashFlag(token, dialect)
}

function isCliPathToken(token: string): boolean {
  return (
    /^[A-Za-z]:[\\/]/.test(token) ||
    /^\.\.?[\\/]/.test(token) ||
    /^~[\\/]/.test(token) ||
    token.startsWith('/') ||
    (/[A-Za-z]/.test(token) && /[\\/]/.test(token) && !token.includes('://'))
  )
}

function emitCliCmdToken(token: string, lower: string, s: CliScanState, out: SyntaxSpan[]): void {
  if (token === '!') {
    pushSpan(out, 'operator', token)
    return
  }
  if (token.startsWith('-') && token.length >= 2 && isAsciiLetter(token[1])) {
    pushSpan(out, 'attribute', token)
    return
  }
  pushSpan(out, 'keyword', token)
  if (CLI_WRAPPER_VERBS.has(lower) || CLI_CMD_FOLLOW_KW.has(lower)) {
    s.expectCmd = true
    s.expectSubcmd = false
    s.expectEnvName = false
  } else if (CLI_ENV_DECL_KW.has(lower)) {
    s.expectCmd = false
    s.expectSubcmd = false
    s.expectEnvName = true
  } else {
    s.expectCmd = false
    s.expectSubcmd = !NON_SUBCOMMAND_VERBS.has(lower)
    s.expectEnvName = false
  }
}

function emitCliArgToken(token: string, lower: string, s: CliScanState, out: SyntaxSpan[]): void {
  if (token === '--') {
    pushSpan(out, 'operator', token)
    s.expectSubcmd = false
    return
  }
  if (isCliFlagToken(token, s.dialect)) {
    pushSpan(out, 'attribute', token)
    return
  }
  if (/^(?:https?|wss?|file|ssh|git|ftp):\/\/\S+$/i.test(token)) {
    pushSpan(out, 'string', token)
    s.expectSubcmd = false
    return
  }
  if (isCliPathToken(token)) {
    pushSpan(out, 'string', token)
    s.expectSubcmd = false
    finishCliAssignValue(s)
    return
  }
  if (/^-?(?:0x[0-9a-fA-F]+|\d+(?:\.\d+)?)$/.test(token)) {
    pushSpan(out, 'number', token)
    s.expectSubcmd = false
    finishCliAssignValue(s)
    return
  }
  if (s.expectSubcmd && CLI_SUBCOMMANDS.has(lower)) {
    pushSpan(out, 'title', token)
    s.expectSubcmd = false
    return
  }
  if (!s.expectAssignValue && CLI_CONTROL_KEYWORDS.has(lower)) {
    pushSpan(out, 'keyword', token)
    s.expectSubcmd = false
    return
  }
  pushSpan(out, 'plain', token)
  s.expectSubcmd = false
  finishCliAssignValue(s)
}

function scanCliWordToken(code: string, s: CliScanState, out: SyntaxSpan[]): void {
  let tokEnd = s.i
  while (tokEnd < code.length) {
    const ch = code[tokEnd]
    if (isSpace(ch) || CLI_TOKEN_BREAK_CHARS.has(ch)) break
    tokEnd++
  }
  if (tokEnd === s.i) {
    pushSpan(out, 'plain', code[s.i])
    s.i++
    return
  }
  const token = code.slice(s.i, tokEnd)
  const lower = token.toLowerCase()
  s.i = tokEnd
  if (s.expectCmd) emitCliCmdToken(token, lower, s, out)
  else emitCliArgToken(token, lower, s, out)
}

function scanCli(code: string, dialect: CliDialect): SyntaxSpan[] {
  const out: SyntaxSpan[] = []
  const s: CliScanState = {
    i: 0,
    atLineStart: true,
    expectCmd: true,
    expectSubcmd: false,
    expectEnvName: false,
    expectAssignValue: false,
    resumeCmdAfterAssign: false,
    lineContinued: false,
    dialect,
  }
  while (s.i < code.length) {
    if (tryScanCliTrivia(code, s, out)) continue
    if (tryScanCliCommentOrCont(code, s, out)) continue
    if (tryScanCliSyntaxChar(code, s, out)) continue
    if (tryScanCliVarOrUrl(code, s, out)) continue
    scanCliWordToken(code, s, out)
  }
  return out
}

// ── Standard Programming Languages ───────────────────────────────────────────

interface CodeGrammar {
  readonly lineComments?: readonly string[]
  readonly blockComments?: readonly (readonly [string, string])[]
  readonly quotes?: string
  readonly multilineQuotes?: string
  readonly tripleQuotes?: boolean
  readonly charLiteral?: boolean
  readonly rustFeatures?: boolean
  readonly decorators?: boolean
  readonly preprocessor?: boolean
  readonly typedIdentifiers?: boolean
  readonly ignoreCase?: boolean
  readonly keywords: ReadonlySet<string>
  readonly builtinTypes?: ReadonlySet<string>
  readonly functionDecls?: ReadonlySet<string>
}

const C_BLOCK_COMMENTS: readonly (readonly [string, string])[] = [['/*', '*/']]

const JS_TS_KEYWORDS = words(
  'abstract as async await break case catch class const continue debugger declare default delete do else enum export extends false finally for from function get if implements import in instanceof interface keyof let namespace new null of override private protected public readonly return satisfies set static super switch this throw true try type typeof undefined var void while yield',
)

const TS_TYPES = words(
  'any bigint boolean never number object string symbol unknown void Array Map Promise Partial Pick Omit Readonly Record Required Set WeakMap WeakSet Date RegExp Error Function',
)

const RUST_KEYWORDS = words(
  'Self as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self static struct super trait true type unsafe use where while',
)

const RUST_TYPES = words(
  'bool char f32 f64 i8 i16 i32 i64 i128 isize str u8 u16 u32 u64 u128 usize Arc Box BTreeMap BTreeSet HashMap HashSet Option Path PathBuf Rc Result String Vec',
)

const PYTHON_KEYWORDS = words(
  'False None True and as assert async await break case class continue def del elif else except finally for from global if import in is lambda match nonlocal not or pass raise return self try while with yield',
)

const PYTHON_TYPES = words(
  'int float str bool bytes list dict set tuple object type Any Optional Union Sequence Mapping Iterable Callable',
)

const GO_KEYWORDS = words(
  'break case chan const continue default defer else fallthrough false for func go goto if import interface map nil package range return select struct switch true type var',
)

const GO_TYPES = words(
  'any bool byte comparable complex64 complex128 error float32 float64 int int8 int16 int32 int64 rune string uint uint8 uint16 uint32 uint64 uintptr',
)

const C_KEYWORDS = words(
  'abstract auto break case catch class const continue default delete do else enum explicit extern false final finally for fun func goto if implements import in inline interface internal let namespace new nil null nullptr operator override package private protected public return sizeof static struct super switch template this throw throws true try typedef typename union unsigned using val var virtual volatile when while',
)

const C_TYPES = words(
  'bool boolean char double float int long short signed void size_t ssize_t uint8_t uint16_t uint32_t uint64_t int8_t int16_t int32_t int64_t string String Int Double Float Bool Boolean',
)

const SQL_KEYWORDS = words(
  'add all alter and as asc begin between by case check column commit constraint create cross default delete desc distinct drop else end exists explain foreign from full group having if in index inner insert into is join key left like limit not null offset on or order outer pragma primary references right rollback select set table then transaction union unique update values view when where with',
)

const SQL_TYPES = words(
  'int integer bigint smallint tinyint text varchar char blob real double float numeric decimal boolean bool date time timestamp json jsonb uuid',
)

const GRAMMARS: Readonly<Record<string, CodeGrammar>> = {
  ts: {
    lineComments: ['//'],
    blockComments: C_BLOCK_COMMENTS,
    quotes: '"\'`',
    multilineQuotes: '`',
    decorators: true,
    typedIdentifiers: true,
    keywords: JS_TS_KEYWORDS,
    builtinTypes: TS_TYPES,
    functionDecls: words('function'),
  },
  js: {
    lineComments: ['//'],
    blockComments: C_BLOCK_COMMENTS,
    quotes: '"\'`',
    multilineQuotes: '`',
    decorators: true,
    typedIdentifiers: true,
    keywords: JS_TS_KEYWORDS,
    builtinTypes: TS_TYPES,
    functionDecls: words('function'),
  },
  rust: {
    lineComments: ['//'],
    blockComments: C_BLOCK_COMMENTS,
    quotes: '"\'',
    multilineQuotes: '"',
    charLiteral: true,
    rustFeatures: true,
    typedIdentifiers: true,
    keywords: RUST_KEYWORDS,
    builtinTypes: RUST_TYPES,
    functionDecls: words('fn'),
  },
  python: {
    lineComments: ['#'],
    quotes: '"\'',
    tripleQuotes: true,
    decorators: true,
    typedIdentifiers: true,
    keywords: PYTHON_KEYWORDS,
    builtinTypes: PYTHON_TYPES,
    functionDecls: words('def'),
  },
  go: {
    lineComments: ['//'],
    blockComments: C_BLOCK_COMMENTS,
    quotes: '"\'`',
    multilineQuotes: '`',
    charLiteral: true,
    typedIdentifiers: true,
    keywords: GO_KEYWORDS,
    builtinTypes: GO_TYPES,
    functionDecls: words('func'),
  },
  c: {
    lineComments: ['//'],
    blockComments: C_BLOCK_COMMENTS,
    quotes: '"\'',
    charLiteral: true,
    decorators: true,
    preprocessor: true,
    typedIdentifiers: true,
    keywords: C_KEYWORDS,
    builtinTypes: C_TYPES,
    functionDecls: words('fun func'),
  },
  sql: {
    lineComments: ['--'],
    blockComments: C_BLOCK_COMMENTS,
    quotes: '\'"',
    multilineQuotes: "'",
    ignoreCase: true,
    keywords: SQL_KEYWORDS,
    builtinTypes: SQL_TYPES,
  },
}

const CODE_OPERATOR_CHARS = new Set([
  '+',
  '-',
  '*',
  '/',
  '%',
  '=',
  '!',
  '<',
  '>',
  '&',
  '|',
  '^',
  '~',
  '?',
  ':',
])

interface GrammarScanState {
  i: number
  expectFnName: boolean
}

function tryScanGrammarComment(
  code: string,
  s: GrammarScanState,
  g: CodeGrammar,
  out: SyntaxSpan[],
): boolean {
  const n = code.length
  for (const [open, close] of g.blockComments ?? []) {
    if (!code.startsWith(open, s.i)) continue
    const end = code.indexOf(close, s.i + open.length)
    const stop = end < 0 ? n : end + close.length
    pushSpan(out, 'comment', code.slice(s.i, stop))
    s.i = stop
    return true
  }
  for (const start of g.lineComments ?? []) {
    if (!code.startsWith(start, s.i)) continue
    const end = code.indexOf('\n', s.i)
    const stop = end < 0 ? n : end
    pushSpan(out, 'comment', code.slice(s.i, stop))
    s.i = stop
    return true
  }
  return false
}

function tryScanRustAttr(code: string, s: GrammarScanState, out: SyntaxSpan[]): boolean {
  const i = s.i
  const isInner = code[i] === '#' && code[i + 1] === '!' && code[i + 2] === '['
  const isOuter = code[i] === '#' && code[i + 1] === '['
  if (!isOuter && !isInner) return false
  let j = i + (isInner ? 3 : 2)
  let depth = 1
  while (j < code.length && depth > 0 && code[j] !== '\n') {
    if (code[j] === '[') depth++
    else if (code[j] === ']') depth--
    j++
  }
  pushSpan(out, 'attribute', code.slice(i, j))
  s.i = j
  return true
}

function tryScanRustRawString(code: string, s: GrammarScanState, out: SyntaxSpan[]): boolean {
  const i = s.i
  const n = code.length
  if (code[i] !== 'r' || (code[i + 1] !== '#' && code[i + 1] !== '"')) return false
  if (i > 0 && isWordChar(code[i - 1])) return false
  let hashes = 0
  let j = i + 1
  while (j < n && code[j] === '#') {
    hashes++
    j++
  }
  if (j >= n || code[j] !== '"') return false
  const closer = `"${'#'.repeat(hashes)}`
  const end = code.indexOf(closer, j + 1)
  const stop = end < 0 ? n : end + closer.length
  pushSpan(out, 'string', code.slice(i, stop))
  s.i = stop
  return true
}

function tryScanGrammarRustSpecial(
  code: string,
  s: GrammarScanState,
  g: CodeGrammar,
  out: SyntaxSpan[],
): boolean {
  if (!g.rustFeatures) return false
  return tryScanRustAttr(code, s, out) || tryScanRustRawString(code, s, out)
}

function tryScanGrammarPrefix(
  code: string,
  s: GrammarScanState,
  g: CodeGrammar,
  out: SyntaxSpan[],
): boolean {
  const i = s.i
  const n = code.length
  const c = code[i]
  if (
    g.preprocessor &&
    c === '#' &&
    (i === 0 || code[i - 1] === '\n' || isInlineSpace(code[i - 1]))
  ) {
    const m = /^#[ \t]*[A-Za-z_][A-Za-z0-9_]*/.exec(code.slice(i, i + 32))
    if (m) {
      pushSpan(out, 'attribute', m[0])
      s.i += m[0].length
      return true
    }
  }
  if (g.decorators && c === '@' && i + 1 < n && isIdentStart(code[i + 1])) {
    let j = i + 2
    while (j < n && (isWordChar(code[j]) || code[j] === '.')) j++
    pushSpan(out, 'attribute', code.slice(i, j))
    s.i = j
    return true
  }
  return false
}

function scanGrammarCharOrLifetime(
  code: string,
  s: GrammarScanState,
  g: CodeGrammar,
  out: SyntaxSpan[],
): void {
  const i = s.i
  const literal = /^'(?:\\[^\n][^'\n]{0,8}|[^'\\\n])'/.exec(code.slice(i, i + 12))
  if (literal) {
    pushSpan(out, 'string', literal[0])
    s.i += literal[0].length
    return
  }
  if (g.rustFeatures && i + 1 < code.length && isIdentStart(code[i + 1])) {
    let j = i + 2
    while (j < code.length && isWordChar(code[j])) j++
    pushSpan(out, 'type', code.slice(i, j))
    s.i = j
    return
  }
  pushSpan(out, 'plain', "'")
  s.i++
}

function scanDelimitedGrammarString(
  code: string,
  start: number,
  quote: string,
  spans: boolean,
): number {
  const n = code.length
  let j = start + 1
  while (j < n && code[j] !== quote) {
    if (code[j] === '\\') {
      if (!spans && j + 1 < n && code[j + 1] === '\n') return j + 1
      j += 2
      continue
    }
    if (code[j] === '\n' && !spans) break
    j++
  }
  return j
}

function tryScanGrammarString(
  code: string,
  s: GrammarScanState,
  g: CodeGrammar,
  out: SyntaxSpan[],
): boolean {
  const i = s.i
  const n = code.length
  const c = code[i]
  if (!g.quotes?.includes(c)) return false
  if (g.tripleQuotes && code.startsWith(c + c + c, i)) {
    const end = code.indexOf(c + c + c, i + 3)
    const stop = end < 0 ? n : end + 3
    pushSpan(out, 'string', code.slice(i, stop))
    s.i = stop
    s.expectFnName = false
    return true
  }
  if (c === "'" && g.charLiteral) {
    scanGrammarCharOrLifetime(code, s, g, out)
    return true
  }
  const spans = Boolean(g.multilineQuotes?.includes(c))
  const j = scanDelimitedGrammarString(code, i, c, spans)
  if (spans && j >= n) {
    pushSpan(out, 'plain', c)
    s.i++
    return true
  }
  const stop = Math.min(n, j < n && code[j] === c ? j + 1 : j)
  pushSpan(out, 'string', code.slice(i, stop))
  s.i = stop
  s.expectFnName = false
  return true
}

function classifyGrammarIdent(
  code: string,
  end: number,
  word: string,
  g: CodeGrammar,
  s: GrammarScanState,
): SyntaxRole {
  const lookup = g.ignoreCase ? word.toLowerCase() : word
  if (g.keywords.has(lookup)) {
    s.expectFnName = Boolean(g.functionDecls?.has(lookup))
    return 'keyword'
  }
  if (s.expectFnName) {
    s.expectFnName = false
    return 'title'
  }
  if (g.builtinTypes?.has(lookup)) return 'type'
  if (g.typedIdentifiers && isPascalCaseType(word)) return 'type'
  if (end < code.length && code[end] === '(') return 'title'
  return 'plain'
}

function tryScanGrammarOperator(
  code: string,
  s: GrammarScanState,
  g: CodeGrammar,
  out: SyntaxSpan[],
): boolean {
  const i = s.i
  const c = code[i]
  if (!CODE_OPERATOR_CHARS.has(c)) return false
  const hasDashComment = Boolean(g.lineComments?.includes('--'))
  let j = i + 1
  while (j < code.length && CODE_OPERATOR_CHARS.has(code[j]) && j - i < 3) {
    if (
      code.startsWith('//', j) ||
      code.startsWith('/*', j) ||
      (hasDashComment && code.startsWith('--', j))
    ) {
      break
    }
    j++
  }
  pushSpan(out, 'operator', code.slice(i, j))
  s.i = j
  if (c !== ':') s.expectFnName = false
  return true
}

function tryScanGrammarAtom(
  code: string,
  s: GrammarScanState,
  g: CodeGrammar,
  out: SyntaxSpan[],
): boolean {
  const i = s.i
  const n = code.length
  const c = code[i]
  if (isAsciiDigit(c) && (i === 0 || !isWordChar(code[i - 1]))) {
    let j = i + 1
    while (
      j < n &&
      (isWordChar(code[j]) || (code[j] === '.' && j + 1 < n && isAsciiDigit(code[j + 1])))
    ) {
      j++
    }
    pushSpan(out, 'number', code.slice(i, j))
    s.i = j
    s.expectFnName = false
    return true
  }
  if (isIdentStart(c)) {
    let j = i + 1
    while (j < n && isWordChar(code[j])) j++
    const word = code.slice(i, j)
    if (g.rustFeatures && j < n && code[j] === '!' && code[j + 1] !== '=') {
      pushSpan(out, 'attribute', `${word}!`)
      s.i = j + 1
      s.expectFnName = false
      return true
    }
    pushSpan(out, classifyGrammarIdent(code, j, word, g, s), word)
    s.i = j
    return true
  }
  return tryScanGrammarOperator(code, s, g, out)
}

function scanCodeGrammar(code: string, g: CodeGrammar): SyntaxSpan[] {
  const out: SyntaxSpan[] = []
  const s: GrammarScanState = { i: 0, expectFnName: false }
  while (s.i < code.length) {
    if (tryScanGrammarComment(code, s, g, out)) continue
    if (tryScanGrammarRustSpecial(code, s, g, out)) continue
    if (tryScanGrammarPrefix(code, s, g, out)) continue
    if (tryScanGrammarString(code, s, g, out)) continue
    if (tryScanGrammarAtom(code, s, g, out)) continue
    const ch = code[s.i]
    if (!isSpace(ch)) s.expectFnName = false
    pushSpan(out, 'plain', ch)
    s.i++
  }
  return out
}

// ── JSON / YAML / TOML / Diff / CSS / HTML ───────────────────────────────────

function scanCStyleComment(code: string, i: number, out: SyntaxSpan[]): number {
  const n = code.length
  if (code.startsWith('//', i)) {
    const end = code.indexOf('\n', i)
    const stop = end < 0 ? n : end
    pushSpan(out, 'comment', code.slice(i, stop))
    return stop
  }
  if (code.startsWith('/*', i)) {
    const end = code.indexOf('*/', i + 2)
    const stop = end < 0 ? n : end + 2
    pushSpan(out, 'comment', code.slice(i, stop))
    return stop
  }
  return -1
}

function scanSingleLineQuoted(
  code: string,
  start: number,
  quote: string,
  allowEscape: boolean,
): number {
  const n = code.length
  let j = start + 1
  while (j < n && code[j] !== quote && code[j] !== '\n') {
    if (allowEscape && code[j] === '\\' && j + 1 < n && code[j + 1] !== '\n') j++
    j++
  }
  return Math.min(n, j < n && code[j] === quote ? j + 1 : j)
}

function scanJsonToken(code: string, i: number, out: SyntaxSpan[]): number {
  const c = code[i]
  const n = code.length
  if (c === '"') {
    const stop = scanSingleLineQuoted(code, i, '"', true)
    let k = stop
    while (k < n && isInlineSpace(code[k])) k++
    pushSpan(out, k < n && code[k] === ':' ? 'type' : 'string', code.slice(i, stop))
    return stop
  }
  if ((c === '-' && i + 1 < n && isAsciiDigit(code[i + 1])) || isAsciiDigit(c)) {
    const m = /^-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/.exec(code.slice(i, i + 40))
    if (m) {
      pushSpan(out, 'number', m[0])
      return i + m[0].length
    }
  }
  if (isAsciiLetter(c)) {
    let j = i + 1
    while (j < n && isAsciiLetter(code[j])) j++
    const word = code.slice(i, j)
    pushSpan(
      out,
      word === 'true' || word === 'false' || word === 'null' ? 'keyword' : 'plain',
      word,
    )
    return j
  }
  pushSpan(out, c === ':' ? 'operator' : 'plain', c)
  return i + 1
}

function scanJson(code: string): SyntaxSpan[] {
  const out: SyntaxSpan[] = []
  let i = 0
  while (i < code.length) {
    const commentEnd = scanCStyleComment(code, i, out)
    if (commentEnd >= 0) {
      i = commentEnd
      continue
    }
    i = scanJsonToken(code, i, out)
  }
  return out
}

const YAML_KEYWORDS = words('true false null yes no on off ~')

function scanYamlValueAt(line: string, i: number, out: SyntaxSpan[]): number {
  const len = line.length
  const c = line[i]
  if (isInlineSpace(c)) {
    let j = i + 1
    while (j < len && isInlineSpace(line[j])) j++
    pushSpan(out, 'plain', line.slice(i, j))
    return j
  }
  if (c === '#' && (i === 0 || isInlineSpace(line[i - 1]))) {
    pushSpan(out, 'comment', line.slice(i))
    return len
  }
  if (c === '"' || c === "'") {
    const stop = scanSingleLineQuoted(line, i, c, c === '"')
    pushSpan(out, 'string', line.slice(i, stop))
    return stop
  }
  const numMatch = /^-?(?:0x[0-9a-fA-F]+|\d+(?:\.\d+)?)(?=[ \t,\]}]|$)/.exec(line.slice(i))
  if (numMatch) {
    pushSpan(out, 'number', numMatch[0])
    return i + numMatch[0].length
  }
  const wordMatch = /^[A-Za-z_~][A-Za-z0-9_-]*/.exec(line.slice(i))
  if (wordMatch) {
    const w = wordMatch[0]
    const next = line[i + w.length]
    const isEnd = !next || isInlineSpace(next) || next === ',' || next === ']' || next === '}'
    pushSpan(out, YAML_KEYWORDS.has(w.toLowerCase()) && isEnd ? 'keyword' : 'plain', w)
    return i + w.length
  }
  pushSpan(out, 'plain', c)
  return i + 1
}

function scanYamlLine(line: string, out: SyntaxSpan[]): void {
  const len = line.length
  let i = 0
  while (i < len && isInlineSpace(line[i])) i++
  if (i > 0) pushSpan(out, 'plain', line.slice(0, i))
  if (i >= len) return
  if (line[i] === '#') {
    pushSpan(out, 'comment', line.slice(i))
    return
  }
  const rest = line.slice(i)
  if (rest === '---' || rest === '...') {
    pushSpan(out, 'operator', rest)
    return
  }
  if (line[i] === '-' && (i + 1 === len || isInlineSpace(line[i + 1]))) {
    pushSpan(out, 'operator', '-')
    i++
    let ws = i
    while (ws < len && isInlineSpace(line[ws])) ws++
    if (ws > i) {
      pushSpan(out, 'plain', line.slice(i, ws))
      i = ws
    }
  }
  const keyMatch = /^((?:"[^"]*"|'[^']*'|[A-Za-z0-9_.-]+))(:)(?=[ \t]|$)/.exec(line.slice(i))
  if (keyMatch) {
    pushSpan(out, 'type', keyMatch[1])
    pushSpan(out, 'operator', keyMatch[2])
    i += keyMatch[0].length
  }
  while (i < len) {
    i = scanYamlValueAt(line, i, out)
  }
}

function scanYaml(code: string): SyntaxSpan[] {
  const out: SyntaxSpan[] = []
  const rawLines = code.split('\n')
  for (let lineIdx = 0; lineIdx < rawLines.length; lineIdx++) {
    if (lineIdx > 0) pushSpan(out, 'plain', '\n')
    if (rawLines[lineIdx]) scanYamlLine(rawLines[lineIdx], out)
  }
  return out
}

function tryScanTomlLineStart(code: string, i: number, out: SyntaxSpan[]): number {
  const lineEnd = code.indexOf('\n', i)
  const lineRest = code.slice(i, lineEnd < 0 ? code.length : lineEnd)
  if (code[i] === '[') {
    const header = /^\[\[?[^\]\r\n]+\]?\]/.exec(lineRest)
    if (header) {
      pushSpan(out, 'title', header[0])
      return i + header[0].length
    }
  }
  const keyEq = /^((?:"[^"]*"|'[^']*'|[A-Za-z0-9_.-]+))([ \t]*)(=)/.exec(lineRest)
  if (keyEq) {
    pushSpan(out, 'type', keyEq[1])
    pushSpan(out, 'plain', keyEq[2])
    pushSpan(out, 'operator', keyEq[3])
    return i + keyEq[0].length
  }
  return -1
}

function scanTomlValueToken(code: string, i: number, out: SyntaxSpan[]): number {
  const c = code[i]
  const n = code.length
  if (c === '"' || c === "'") {
    if (code.startsWith(c + c + c, i)) {
      const end = code.indexOf(c + c + c, i + 3)
      const stop = end < 0 ? n : end + 3
      pushSpan(out, 'string', code.slice(i, stop))
      return stop
    }
    const stop = scanSingleLineQuoted(code, i, c, c === '"')
    pushSpan(out, 'string', code.slice(i, stop))
    return stop
  }
  if (c === '=') {
    pushSpan(out, 'operator', c)
    return i + 1
  }
  const numMatch =
    /^-?(?:0x[0-9a-fA-F_]+|\d[\d_]*(?:-\d{2}-\d{2}(?:[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?)?|\.\d[\d_]*)?)/.exec(
      code.slice(i, i + 40),
    )
  if (numMatch && (i === 0 || !isWordChar(code[i - 1]))) {
    pushSpan(out, 'number', numMatch[0])
    return i + numMatch[0].length
  }
  if (isAsciiLetter(c)) {
    let j = i + 1
    while (j < n && isWordChar(code[j])) j++
    const word = code.slice(i, j)
    pushSpan(out, word === 'true' || word === 'false' ? 'keyword' : 'plain', word)
    return j
  }
  pushSpan(out, 'plain', c)
  return i + 1
}

function scanToml(code: string): SyntaxSpan[] {
  const out: SyntaxSpan[] = []
  let i = 0
  let atLineStart = true
  while (i < code.length) {
    const c = code[i]
    if (c === '\n') {
      pushSpan(out, 'plain', '\n')
      i++
      atLineStart = true
      continue
    }
    if (isInlineSpace(c) || c === '\r') {
      pushSpan(out, 'plain', c)
      i++
      continue
    }
    if (c === '#') {
      const end = code.indexOf('\n', i)
      const stop = end < 0 ? code.length : end
      pushSpan(out, 'comment', code.slice(i, stop))
      i = stop
      atLineStart = false
      continue
    }
    if (atLineStart) {
      atLineStart = false
      const consumed = tryScanTomlLineStart(code, i, out)
      if (consumed >= 0) {
        i = consumed
        continue
      }
    }
    i = scanTomlValueToken(code, i, out)
  }
  return out
}

function scanDiff(code: string): SyntaxSpan[] {
  const out: SyntaxSpan[] = []
  let at = 0
  while (at < code.length) {
    const end = code.indexOf('\n', at)
    const stop = end < 0 ? code.length : end + 1
    const line = code.slice(at, stop)
    let role: SyntaxRole = 'plain'
    if (line.startsWith('@@')) {
      role = 'title'
    } else if (
      line.startsWith('diff ') ||
      line.startsWith('index ') ||
      line.startsWith('--- ') ||
      line.startsWith('+++ ') ||
      line === '---\n' ||
      line === '+++\n'
    ) {
      role = 'comment'
    } else if (line.startsWith('+')) {
      role = 'string'
    } else if (line.startsWith('-')) {
      role = 'keyword'
    }
    out.push({ text: line, role })
    at = stop
  }
  return out
}

function tryScanCssPrefix(code: string, i: number, out: SyntaxSpan[]): number {
  const c = code[i]
  if (c === '"' || c === "'") {
    const stop = scanSingleLineQuoted(code, i, c, true)
    pushSpan(out, 'string', code.slice(i, stop))
    return stop
  }
  if (c === '@') {
    const m = /^@[A-Za-z-]+/.exec(code.slice(i, i + 32))
    if (m) {
      pushSpan(out, 'keyword', m[0])
      return i + m[0].length
    }
  }
  if (c === '#') {
    const hex = /^#[0-9a-fA-F]{3,8}\b/.exec(code.slice(i, i + 12))
    if (hex) {
      pushSpan(out, 'number', hex[0])
      return i + hex[0].length
    }
  }
  return -1
}

function scanCssToken(code: string, i: number, out: SyntaxSpan[]): number {
  const prefixed = tryScanCssPrefix(code, i, out)
  if (prefixed >= 0) return prefixed
  const c = code[i]
  const atWordBoundary = i === 0 || !isWordChar(code[i - 1])
  if (isAsciiDigit(c) && atWordBoundary) {
    const num = /^\d+(?:\.\d+)?(?:px|rem|em|vh|vw|%|ms|s|deg|fr)?/.exec(code.slice(i, i + 24))
    if (num) {
      pushSpan(out, 'number', num[0])
      return i + num[0].length
    }
  }
  if ((isAsciiLetter(c) || c === '-') && atWordBoundary) {
    const prop = /^(--?[A-Za-z_][A-Za-z0-9_-]*|[A-Za-z][A-Za-z0-9_-]*)(?=[ \t]*:)/.exec(
      code.slice(i, i + 48),
    )
    if (prop) {
      pushSpan(out, prop[1].startsWith('--') ? 'type' : 'attribute', prop[1])
      return i + prop[1].length
    }
  }
  pushSpan(out, c === ':' || c === '>' || c === '+' || c === '~' ? 'operator' : 'plain', c)
  return i + 1
}

function scanCss(code: string): SyntaxSpan[] {
  const out: SyntaxSpan[] = []
  let i = 0
  while (i < code.length) {
    const commentEnd = scanCStyleComment(code, i, out)
    if (commentEnd >= 0) {
      i = commentEnd
      continue
    }
    i = scanCssToken(code, i, out)
  }
  return out
}

function scanHtmlTagAttrToken(code: string, i: number, out: SyntaxSpan[]): number {
  const ch = code[i]
  if (isSpace(ch)) {
    pushSpan(out, 'plain', ch)
    return i + 1
  }
  if (ch === '"' || ch === "'") {
    let j = i + 1
    while (j < code.length && code[j] !== ch) j++
    const stop = Math.min(code.length, j < code.length ? j + 1 : j)
    pushSpan(out, 'string', code.slice(i, stop))
    return stop
  }
  if (ch === '=') {
    pushSpan(out, 'operator', '=')
    return i + 1
  }
  const attr = /^[A-Za-z_:@][A-Za-z0-9_.:@-]*/.exec(code.slice(i, i + 64))
  if (attr) {
    pushSpan(out, 'attribute', attr[0])
    return i + attr[0].length
  }
  pushSpan(out, 'plain', ch)
  return i + 1
}

function scanHtmlTagBody(code: string, start: number, out: SyntaxSpan[]): number {
  let i = start
  while (i < code.length) {
    if (code.startsWith('/>', i)) {
      pushSpan(out, 'operator', '/>')
      return i + 2
    }
    if (code[i] === '>') {
      pushSpan(out, 'operator', '>')
      return i + 1
    }
    i = scanHtmlTagAttrToken(code, i, out)
  }
  return i
}

function tryScanHtmlTag(code: string, i: number, out: SyntaxSpan[]): number {
  const n = code.length
  if (code[i] !== '<' || i + 1 >= n) return -1
  if (!isAsciiLetter(code[i + 1]) && code[i + 1] !== '/') return -1
  const openOp = code[i + 1] === '/' ? '</' : '<'
  pushSpan(out, 'operator', openOp)
  let pos = i + openOp.length
  let nameEnd = pos
  while (nameEnd < n && /[\w:.-]/.test(code[nameEnd])) nameEnd++
  if (nameEnd > pos) {
    pushSpan(out, 'keyword', code.slice(pos, nameEnd))
    pos = nameEnd
  }
  return scanHtmlTagBody(code, pos, out)
}

function scanHtml(code: string): SyntaxSpan[] {
  const out: SyntaxSpan[] = []
  const n = code.length
  let i = 0
  while (i < n) {
    if (code.startsWith('<!--', i)) {
      const end = code.indexOf('-->', i + 4)
      const stop = end < 0 ? n : end + 3
      pushSpan(out, 'comment', code.slice(i, stop))
      i = stop
      continue
    }
    if (code.startsWith('<!', i)) {
      const end = code.indexOf('>', i + 2)
      const stop = end < 0 ? n : end + 1
      pushSpan(out, 'keyword', code.slice(i, stop))
      i = stop
      continue
    }
    const afterTag = tryScanHtmlTag(code, i, out)
    if (afterTag >= 0) {
      i = afterTag
      continue
    }
    const nextTag = code.indexOf('<', i + 1)
    const stop = nextTag < 0 ? n : nextTag
    pushSpan(out, 'plain', code.slice(i, stop))
    i = stop
  }
  return out
}

const MAX_HIGHLIGHT_LRU = 256
const MAX_STREAM_HIGHLIGHT_CACHE = 8

const highlightLru = new Map<string, readonly (readonly SyntaxSpan[])[]>()

interface StreamHighlightEntry {
  langKey: string
  resolved: string
  frozenPrefix: string
  frozenLines: readonly (readonly SyntaxSpan[])[]
}

const streamHighlightCache: StreamHighlightEntry[] = []

function scanResolvedLines(code: string, resolved: string): readonly (readonly SyntaxSpan[])[] {
  const lineCount = code.split('\n').length
  let tokens: SyntaxSpan[]
  switch (resolved) {
    case 'shell':
      tokens = scanCli(code, 'shell')
      break
    case 'powershell':
      tokens = scanCli(code, 'powershell')
      break
    case 'cmd':
      tokens = scanCli(code, 'cmd')
      break
    case 'json':
      tokens = scanJson(code)
      break
    case 'yaml':
      tokens = scanYaml(code)
      break
    case 'toml':
      tokens = scanToml(code)
      break
    case 'diff':
      tokens = scanDiff(code)
      break
    case 'css':
      tokens = scanCss(code)
      break
    case 'html':
      tokens = scanHtml(code)
      break
    default: {
      const grammar = GRAMMARS[resolved]
      if (!grammar) return plainLines(code)
      tokens = scanCodeGrammar(code, grammar)
      break
    }
  }
  return splitTokensIntoLines(tokens, lineCount)
}

/**
 * Conservative O(delta) check confirming a code chunk ending at `\n` leaves no unclosed
 * multi-line comment/string/tag state, guaranteeing incremental line-prefix highlighting
 * is 100% span-for-span identical to full-file highlighting.
 */
function isChunkBoundarySafe(chunk: string, resolved: string): boolean {
  if (chunk.includes('/*') || chunk.includes('*/')) return false
  if (chunk.includes('`')) return false
  if (chunk.includes('"""') || chunk.includes("'''")) return false
  if (
    resolved === 'powershell' &&
    (chunk.includes('<#') || chunk.includes('@"') || chunk.includes("@'"))
  ) {
    return false
  }
  if (resolved === 'html' && (chunk.includes('<!--') || chunk.includes('<'))) {
    return false
  }
  // Check trailing line continuation backslash
  const trimmed = chunk.endsWith('\n') ? chunk.slice(0, -1) : chunk
  if (trimmed.endsWith('\\')) return false
  return true
}

function getLruHighlight(cacheKey: string): readonly (readonly SyntaxSpan[])[] | undefined {
  const hit = highlightLru.get(cacheKey)
  if (!hit) return undefined
  highlightLru.delete(cacheKey)
  highlightLru.set(cacheKey, hit)
  return hit
}

function putLruHighlight(cacheKey: string, lines: readonly (readonly SyntaxSpan[])[]): void {
  if (highlightLru.size >= MAX_HIGHLIGHT_LRU) {
    const oldest = highlightLru.keys().next().value
    if (oldest !== undefined) highlightLru.delete(oldest)
  }
  highlightLru.set(cacheKey, lines)
}

function recordStreamHighlight(
  langKey: string,
  resolved: string,
  code: string,
  lines: readonly (readonly SyntaxSpan[])[],
  existing?: StreamHighlightEntry,
): void {
  const lastNl = code.lastIndexOf('\n')
  if (lastNl <= 0 || lines.length < 2) return
  const nextPrefix = code.slice(0, lastNl + 1)
  const deltaChunk = existing ? nextPrefix.slice(existing.frozenPrefix.length) : nextPrefix
  if (!isChunkBoundarySafe(deltaChunk, resolved)) return

  const frozenLines = lines.slice(0, -1)
  if (existing) {
    existing.frozenPrefix = nextPrefix
    existing.frozenLines = frozenLines
    return
  }
  streamHighlightCache.unshift({
    langKey,
    resolved,
    frozenPrefix: nextPrefix,
    frozenLines,
  })
  if (streamHighlightCache.length > MAX_STREAM_HIGHLIGHT_CACHE) {
    streamHighlightCache.pop()
  }
}

/**
 * Highlights `code` line by line into semantic `SyntaxSpan` tokens.
 * Always lossless: joining each line's spans reproduces `code.split("\n")[i]`.
 * Uses bounded LRU caching (O(1) virtualized scroll-back) and safe incremental
 * line-prefix reuse (O(N) streaming code growth).
 */
export function highlightCodeLines(
  code: string,
  language?: string,
): readonly (readonly SyntaxSpan[])[] {
  if (code.length === 0) return [[]]
  if (code.length > MAX_HIGHLIGHT_CHARS) return plainLines(code)

  const langKey = (language ?? '').trim().toLowerCase()
  const cacheKey = `${langKey}\0${code}`
  const lruHit = getLruHighlight(cacheKey)
  if (lruHit) return lruHit

  // Fast path: extend an active streaming prefix when the language is explicit and boundary is safe.
  if (langKey) {
    for (let i = 0; i < streamHighlightCache.length; i += 1) {
      const entry = streamHighlightCache[i]
      if (
        entry.langKey === langKey &&
        code.length > entry.frozenPrefix.length &&
        code.startsWith(entry.frozenPrefix)
      ) {
        const tailCode = code.slice(entry.frozenPrefix.length)
        const tailLines = scanResolvedLines(tailCode, entry.resolved)
        const merged = [...entry.frozenLines, ...tailLines]
        if (i > 0) {
          streamHighlightCache.splice(i, 1)
          streamHighlightCache.unshift(entry)
        }
        recordStreamHighlight(langKey, entry.resolved, code, merged, entry)
        putLruHighlight(cacheKey, merged)
        return merged
      }
    }
  }

  const resolved = resolveCodeLanguage(language, code)
  if (!resolved) {
    const plain = plainLines(code)
    putLruHighlight(cacheKey, plain)
    return plain
  }

  const result = scanResolvedLines(code, resolved)
  if (langKey) {
    recordStreamHighlight(langKey, resolved, code, result)
  }
  putLruHighlight(cacheKey, result)
  return result
}
