import { Marked, type Token, type Tokens, type TokensList } from 'marked'

export interface MathBlockToken extends Tokens.Generic {
  readonly type: 'mathBlock'
  readonly raw: string
  readonly text: string
  readonly unclosed?: boolean
}

export interface MathInlineToken extends Tokens.Generic {
  readonly type: 'mathInline'
  readonly raw: string
  readonly text: string
  readonly displayMode: boolean
}

export interface MarkdownBlockSlice {
  /** Settled leading blocks whose raw source is complete and can be frozen during streaming. */
  readonly settled: readonly Token[]
  /** Active trailing block (the last token while streaming, or null when settled). */
  readonly tail: Token | null
}

const SAFE_LINK_PROTOCOL = /^(https?:|mailto:|#)/i

/** Allows only safe external/anchor link targets (blocks `javascript:`, `data:`, `vbscript:`). */
export function sanitizeLinkHref(href: string | undefined): string | null {
  if (!href) return null
  const trimmed = href.trim()
  if (!trimmed) return null
  if (trimmed.startsWith('/') || trimmed.startsWith('./') || trimmed.startsWith('../')) {
    return trimmed
  }
  return SAFE_LINK_PROTOCOL.test(trimmed) ? trimmed : null
}

const BLOCK_DOLLAR_RE = /^ {0,3}\$\$(?!\$)([\s\S]+?)\$\$[ \t]*(?:\n+|$)/
const BLOCK_BRACKET_RE = /^ {0,3}\\\[([\s\S]+?)\\\][ \t]*(?:\n+|$)/
const BLOCK_UNCLOSED_DOLLAR_RE = /^ {0,3}\$\$(?!\$)([\s\S]+)$/
const BLOCK_UNCLOSED_BRACKET_RE = /^ {0,3}\\\[([\s\S]+)$/

const INLINE_DOUBLE_DOLLAR_RE = /^\$\$(?!\$)([\s\S]+?)\$\$/
const INLINE_BRACKET_RE = /^\\\[([\s\S]+?)\\\]/
const INLINE_PAREN_RE = /^\\\(([\s\S]+?)\\\)/

function isWhitespaceChar(ch: string | undefined): boolean {
  return ch === ' ' || ch === '\t' || ch === '\n' || ch === '\r'
}

function isDigitChar(ch: string | undefined): boolean {
  return ch !== undefined && ch >= '0' && ch <= '9'
}

/**
 * Currency-safe inline `$...$` matcher following Pandoc / GitHub `tex_math_dollars` rules:
 * - Opening `$` cannot be followed by whitespace or `$`.
 * - Closing `$` cannot be preceded by whitespace, cannot be escaped (`\$`), and cannot be
 *   followed by an ASCII digit (prevents `$5 到 $10` / `从$5涨到$10` / `$100+$200` false matches).
 * - Never spans across a blank line (`\n\n`).
 */
function matchInlineDollar(src: string): MathInlineToken | undefined {
  if (!src.startsWith('$') || src.startsWith('$$')) return undefined
  if (src.length < 3 || isWhitespaceChar(src[1])) return undefined

  for (let i = 1; i < src.length; i += 1) {
    const ch = src[i]
    if (ch === '\\') {
      i += 1
      continue
    }
    if (ch === '\n' && src[i + 1] === '\n') return undefined
    if (ch !== '$') continue
    if (i === 1) return undefined
    if (isWhitespaceChar(src[i - 1])) return undefined
    if (isDigitChar(src[i + 1])) return undefined

    const inner = src.slice(1, i)
    if (!inner.trim()) return undefined
    return {
      type: 'mathInline',
      raw: src.slice(0, i + 1),
      text: inner.trim(),
      displayMode: false,
    }
  }
  return undefined
}

function findNextMathStart(src: string): number {
  let best = -1
  for (const needle of ['$', '\\(', '\\[']) {
    const idx = src.indexOf(needle)
    if (idx !== -1 && (best === -1 || idx < best)) best = idx
  }
  return best
}

function tokenizeMathBlock(src: string): MathBlockToken | undefined {
  const dollarMatch = BLOCK_DOLLAR_RE.exec(src)
  if (dollarMatch?.[1].trim()) {
    return {
      type: 'mathBlock',
      raw: dollarMatch[0],
      text: dollarMatch[1].trim(),
    }
  }
  const bracketMatch = BLOCK_BRACKET_RE.exec(src)
  if (bracketMatch?.[1].trim()) {
    return {
      type: 'mathBlock',
      raw: bracketMatch[0],
      text: bracketMatch[1].trim(),
    }
  }
  // Capture trailing unclosed display math during streaming so `marked` does not corrupt `\\`
  // or emit raw paragraph fragments before the closing delimiter arrives.
  const unclosedDollar = BLOCK_UNCLOSED_DOLLAR_RE.exec(src)
  if (unclosedDollar && !unclosedDollar[1].includes('$$') && unclosedDollar[1].trim()) {
    return {
      type: 'mathBlock',
      raw: unclosedDollar[0],
      text: unclosedDollar[1].trim(),
      unclosed: true,
    }
  }
  const unclosedBracket = BLOCK_UNCLOSED_BRACKET_RE.exec(src)
  if (unclosedBracket && !unclosedBracket[1].includes('\\]') && unclosedBracket[1].trim()) {
    return {
      type: 'mathBlock',
      raw: unclosedBracket[0],
      text: unclosedBracket[1].trim(),
      unclosed: true,
    }
  }
  return undefined
}

function tokenizeMathInline(src: string): MathInlineToken | undefined {
  const doubleDollar = INLINE_DOUBLE_DOLLAR_RE.exec(src)
  if (doubleDollar?.[1].trim()) {
    return {
      type: 'mathInline',
      raw: doubleDollar[0],
      text: doubleDollar[1].trim(),
      displayMode: true,
    }
  }
  const bracket = INLINE_BRACKET_RE.exec(src)
  if (bracket?.[1].trim()) {
    return {
      type: 'mathInline',
      raw: bracket[0],
      text: bracket[1].trim(),
      displayMode: true,
    }
  }
  const paren = INLINE_PAREN_RE.exec(src)
  if (paren?.[1].trim()) {
    return {
      type: 'mathInline',
      raw: paren[0],
      text: paren[1].trim(),
      displayMode: false,
    }
  }
  return matchInlineDollar(src)
}

/** Isolated Marked instance with lexer-level LaTeX math tokenization (preserves `\\`, `\,`, `\!`, `_`). */
const markdownEngine = new Marked({
  gfm: true,
  breaks: false,
  extensions: [
    {
      name: 'mathBlock',
      level: 'block',
      start(src: string) {
        const match = src.match(/(?:^|\n)( {0,3}(?:\$\$|\\\[))/)
        if (!match || match.index === undefined) return -1
        return match[0].startsWith('\n') ? match.index + 1 : match.index
      },
      tokenizer(src: string) {
        return tokenizeMathBlock(src)
      },
    },
    {
      name: 'mathInline',
      level: 'inline',
      start(src: string) {
        return findNextMathStart(src)
      },
      tokenizer(src: string) {
        return tokenizeMathInline(src)
      },
    },
  ],
})

/**
 * Determines how many leading raw bytes of `tokens` can be permanently frozen during streaming
 * without risking retroactive changes when more characters append to the trailing block.
 */
function computeFreezablePrefix(
  tokens: readonly Token[],
  visibleCount: number,
): { readonly frozen: Token[]; readonly consumedLen: number; readonly tail: Token | null } {
  if (visibleCount === 0) return { frozen: [], consumedLen: 0, tail: null }
  if (visibleCount === 1) {
    const single = tokens.find((t) => t.type !== 'space') ?? null
    return { frozen: [], consumedLen: 0, tail: single }
  }

  // Locate the index of the final visible token in the raw `tokens` list (which includes `space`).
  let lastVisibleIdx = tokens.length - 1
  while (lastVisibleIdx >= 0 && tokens[lastVisibleIdx].type === 'space') {
    lastVisibleIdx -= 1
  }

  // Walk up to `lastVisibleIdx` and freeze all preceding blocks that cannot be retroactively
  // altered by appending to the tail. A trailing `list` right before a `list` stays unfrozen in
  // case a loose list extends; once any non-list block follows a list, that list is sealed.
  let freezeEndIdx = lastVisibleIdx
  if (freezeEndIdx > 0 && tokens[lastVisibleIdx].type === 'list') {
    let prevVis = freezeEndIdx - 1
    while (prevVis >= 0 && tokens[prevVis].type === 'space') prevVis -= 1
    if (prevVis >= 0 && tokens[prevVis].type === 'list') {
      freezeEndIdx = prevVis
    }
  }

  const frozen: Token[] = []
  let consumedLen = 0
  for (let i = 0; i < freezeEndIdx; i += 1) {
    const tok = tokens[i]
    consumedLen += tok.raw.length
    if (tok.type !== 'space') frozen.push(tok)
  }

  // Ensure the frozen boundary ends on a blank-line or closed-block boundary (`\n\n` or fence/math).
  // If we didn't consume any bytes, keep everything in tail.
  if (frozen.length === 0 || consumedLen === 0) {
    const allVisible = tokens.filter((t) => t.type !== 'space')
    return {
      frozen: allVisible.slice(0, -1),
      consumedLen: 0,
      tail: allVisible[allVisible.length - 1] ?? null,
    }
  }

  return {
    frozen,
    consumedLen,
    tail: tokens[lastVisibleIdx] ?? null,
  }
}

export interface StreamingMarkdownPartitioner {
  readonly partition: (source: string, streaming?: boolean) => MarkdownBlockSlice
}

interface PartitionState {
  settled: readonly Token[]
  settledRawLen: number
  settledPrefix: string
  lastSource: string
  lastStreaming: boolean
  lastResult: MarkdownBlockSlice
}

const EMPTY_SLICE: MarkdownBlockSlice = { settled: [], tail: null }
const MAX_SETTLED_CACHE = 128
const MAX_STREAM_STATES = 6

const settledCache = new Map<string, MarkdownBlockSlice>()
const sharedStreamStates: PartitionState[] = []

function getCachedSettled(source: string): MarkdownBlockSlice | undefined {
  const hit = settledCache.get(source)
  if (!hit) return undefined
  // LRU refresh
  settledCache.delete(source)
  settledCache.set(source, hit)
  return hit
}

function setCachedSettled(source: string, slice: MarkdownBlockSlice): void {
  if (settledCache.size >= MAX_SETTLED_CACHE) {
    const oldest = settledCache.keys().next().value
    if (oldest !== undefined) settledCache.delete(oldest)
  }
  settledCache.set(source, slice)
}

const UNCLOSED_FENCE_RE = /^ {0,3}(`{3,}|~{3,})([^\n]*)\n([\s\S]*)$/

function isClosingFenceLine(body: string, start: number, marker: string, minLen: number): boolean {
  let p = start
  let spaces = 0
  while (p < body.length && body[p] === ' ' && spaces < 3) {
    p += 1
    spaces += 1
  }
  let count = 0
  while (p < body.length && body[p] === marker) {
    p += 1
    count += 1
  }
  if (count < minLen) return false
  while (p < body.length && (body[p] === ' ' || body[p] === '\t')) p += 1
  return p === body.length || body[p] === '\n' || body[p] === '\r'
}

/**
 * O(1) fast-path for an actively streaming, unclosed fenced code block at the tail of a message.
 * Avoids re-running `marked`'s full GFM regex suite across thousands of streaming code characters
 * on every token delta; as soon as a closing fence appears, normal `markdownEngine.lexer` runs.
 */
function tryFastUnclosedCodeTail(tailSlice: string): Tokens.Code | null {
  const m = UNCLOSED_FENCE_RE.exec(tailSlice)
  if (!m) return null
  const fence = m[1]
  const info = m[2].trim()
  const body = m[3]
  if (fence[0] === '`' && info.includes('`')) return null

  const marker = fence[0]
  const minLen = fence.length
  let pos = 0
  while (pos < body.length) {
    if (isClosingFenceLine(body, pos, marker, minLen)) return null
    const nl = body.indexOf('\n', pos)
    if (nl === -1) break
    pos = nl + 1
  }
  const lang = info ? info.split(/\s+/)[0] : undefined
  return {
    type: 'code',
    raw: tailSlice,
    codeBlockStyle: undefined,
    lang,
    text: body,
  }
}

function countVisibleTokens(tokens: readonly Token[]): number {
  let count = 0
  for (const t of tokens) {
    if (t.type !== 'space') count += 1
  }
  return count
}

function commitStateResult(
  state: PartitionState,
  source: string,
  streaming: boolean,
  result: MarkdownBlockSlice,
): MarkdownBlockSlice {
  state.lastSource = source
  state.lastStreaming = streaming
  state.lastResult = result
  return result
}

function stepIncrementalTail(
  state: PartitionState,
  source: string,
  streaming: boolean,
): MarkdownBlockSlice {
  const tailSlice = source.slice(state.settledRawLen)
  if (streaming) {
    const fastCode = tryFastUnclosedCodeTail(tailSlice)
    if (fastCode) {
      return commitStateResult(state, source, true, { settled: state.settled, tail: fastCode })
    }
  }
  const tailTokens: TokensList = markdownEngine.lexer(tailSlice)
  if (!streaming) {
    const tailVisible = tailTokens.filter((t) => t.type !== 'space')
    const combined = tailVisible.length > 0 ? [...state.settled, ...tailVisible] : state.settled
    const result: MarkdownBlockSlice = { settled: combined, tail: null }
    state.settled = combined
    state.settledRawLen = source.length
    state.settledPrefix = source
    setCachedSettled(source, result)
    return commitStateResult(state, source, false, result)
  }

  const { frozen, consumedLen, tail } = computeFreezablePrefix(
    tailTokens,
    countVisibleTokens(tailTokens),
  )
  if (frozen.length > 0 && consumedLen > 0) {
    state.settled = [...state.settled, ...frozen]
    state.settledRawLen += consumedLen
    state.settledPrefix = source.slice(0, state.settledRawLen)
    return commitStateResult(state, source, true, { settled: state.settled, tail })
  }
  if (frozen.length > 0) {
    return commitStateResult(state, source, true, {
      settled: [...state.settled, ...frozen],
      tail,
    })
  }
  return commitStateResult(state, source, true, { settled: state.settled, tail })
}

function stepPartitionState(
  state: PartitionState,
  source: string,
  streaming: boolean,
): MarkdownBlockSlice {
  if (!source) {
    state.settled = []
    state.settledRawLen = 0
    state.settledPrefix = ''
    return commitStateResult(state, '', streaming, EMPTY_SLICE)
  }
  if (source === state.lastSource && streaming === state.lastStreaming) {
    return state.lastResult
  }
  if (
    state.settledRawLen > 0 &&
    source.length >= state.settledRawLen &&
    source.startsWith(state.settledPrefix)
  ) {
    return stepIncrementalTail(state, source, streaming)
  }
  if (!streaming) {
    const cached = getCachedSettled(source)
    if (cached) {
      state.settled = cached.settled
      state.settledRawLen = source.length
      state.settledPrefix = source
      return commitStateResult(state, source, false, cached)
    }
  }

  const tokens: TokensList = markdownEngine.lexer(source)
  if (!streaming) {
    const visible = tokens.filter((t) => t.type !== 'space')
    const result: MarkdownBlockSlice =
      visible.length === 0 ? EMPTY_SLICE : { settled: visible, tail: null }
    state.settled = result.settled
    state.settledRawLen = source.length
    state.settledPrefix = source
    setCachedSettled(source, result)
    return commitStateResult(state, source, false, result)
  }

  const { frozen, consumedLen, tail } = computeFreezablePrefix(tokens, countVisibleTokens(tokens))
  state.settled = consumedLen > 0 ? frozen : []
  state.settledRawLen = consumedLen
  state.settledPrefix = consumedLen > 0 ? source.slice(0, consumedLen) : ''
  return commitStateResult(state, source, true, { settled: frozen, tail })
}

/**
 * Stateful incremental Markdown block partitioner for a single `MarkdownView` instance.
 * Preserves frozen `Token` object identity across streaming deltas (`settledRefChurn === 0`)
 * and reduces streaming lexing from `O(N^2)` to `O(N)`.
 */
export function createMarkdownPartitioner(): StreamingMarkdownPartitioner {
  const state: PartitionState = {
    settled: [],
    settledRawLen: 0,
    settledPrefix: '',
    lastSource: '',
    lastStreaming: false,
    lastResult: EMPTY_SLICE,
  }
  return {
    partition: (source: string, streaming = false) => stepPartitionState(state, source, streaming),
  }
}

/**
 * Lexes Markdown text into top-level GFM + LaTeX math tokens and splits settled blocks
 * from the active trailing streaming block. Automatically reuses frozen streaming prefixes
 * (O(N) streaming) and caches settled documents (O(1) virtualized scroll-back).
 */
export function partitionMarkdownBlocks(source: string, streaming = false): MarkdownBlockSlice {
  if (!source) return EMPTY_SLICE
  if (!streaming) {
    const cached = getCachedSettled(source)
    if (cached) return cached
  }

  // Match an existing active streaming state whose frozen prefix (or exact source) matches.
  for (let i = 0; i < sharedStreamStates.length; i += 1) {
    const st = sharedStreamStates[i]
    const exactMatch = st.lastSource === source
    const prefixMatch =
      (st.settledRawLen > 0 &&
        source.length >= st.settledRawLen &&
        source.startsWith(st.settledPrefix)) ||
      (st.lastStreaming &&
        st.lastSource.length > 0 &&
        source.length >= st.lastSource.length &&
        source.startsWith(st.lastSource))
    if (exactMatch || prefixMatch) {
      if (i > 0) {
        sharedStreamStates.splice(i, 1)
        sharedStreamStates.unshift(st)
      }
      return stepPartitionState(st, source, streaming)
    }
  }

  const fresh: PartitionState = {
    settled: [],
    settledRawLen: 0,
    settledPrefix: '',
    lastSource: '',
    lastStreaming: false,
    lastResult: EMPTY_SLICE,
  }
  const result = stepPartitionState(fresh, source, streaming)
  if (streaming) {
    sharedStreamStates.unshift(fresh)
    if (sharedStreamStates.length > MAX_STREAM_STATES) sharedStreamStates.pop()
  }
  return result
}
