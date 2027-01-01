import { bi } from '../theme/i18n.ts'
import { copyText } from '../../../web/src/lib/clipboard.ts'
import type { Token, Tokens } from 'marked'
import {
  type Accessor,
  createEffect,
  createMemo,
  createSignal,
  For,
  type JSX,
  onCleanup,
  Show,
} from 'solid-js'
import {
  createMarkdownPartitioner,
  type MathBlockToken,
  type MathInlineToken,
  sanitizeLinkHref,
} from '../lib/markdownBlocks.ts'
import {
  getLoadedMathEngine,
  type KatexLike,
  loadMathEngine,
  renderTexToElement,
} from '../lib/mathRenderer.ts'
import {
  highlightCodeLines,
  resolveCodeLanguage,
  type SyntaxRole,
} from '../theme/syntaxHighlight.ts'
import { Icon } from './Icon.tsx'

const ROLE_CLASS: Readonly<Record<SyntaxRole, string>> = {
  plain: 'text-ink',
  comment: 'text-syn-comment italic',
  keyword: 'text-syn-keyword',
  string: 'text-syn-string',
  number: 'text-syn-number',
  title: 'text-syn-title',
  attribute: 'text-syn-attribute',
  type: 'text-syn-type',
  operator: 'text-syn-operator',
}

export interface CodeBlockProps {
  readonly code: string
  readonly lang?: string
}

export function CodeBlock(props: CodeBlockProps): JSX.Element {
  const [copied, setCopied] = createSignal(false)
  let copyTimer: ReturnType<typeof setTimeout> | undefined

  onCleanup(() => {
    if (copyTimer !== undefined) clearTimeout(copyTimer)
  })

  const highlightedLines = createMemo(() => highlightCodeLines(props.code, props.lang))
  const langLabel = createMemo(() => {
    const raw = (props.lang ?? '').trim()
    if (raw) return raw
    return resolveCodeLanguage(props.lang, props.code) ?? ''
  })

  const handleCopy = (): void => {
    void copyText(props.code).then(ok=>setCopied(ok)).catch(()=>setCopied(false))
    if (copyTimer !== undefined) clearTimeout(copyTimer)
    copyTimer = setTimeout(() => setCopied(false), 1600)
  }

  return (
    <div
      data-testid="code-block"
      class="group/code relative my-2.5 overflow-hidden rounded-[8px] border border-line bg-hover-paper"
    >
      <div class="flex h-7 items-center justify-between border-b border-line px-3">
        <span class="font-mono text-[11px] font-medium text-muted select-none">
          {langLabel() || 'code'}
        </span>
        <button
          type="button"
          data-testid="code-copy-btn"
          aria-label={bi("Copy code","复制代码")}
          onClick={handleCopy}
          class="inline-flex h-5 cursor-pointer items-center gap-1 rounded-[5px] px-1.5 text-[11px] text-muted transition-colors hover:bg-press-paper hover:text-title"
        >
          <Icon name={copied() ? 'check' : 'copy'} size={12} />
          <span>{copied() ? bi('Copied','已复制') : bi('Copy','复制')}</span>
        </button>
      </div>
      <div class="overflow-x-auto px-3 py-2.5 font-mono text-[12.5px] leading-[1.58]">
        <pre class="m-0 whitespace-pre">
          <code>
            <For each={highlightedLines()}>
              {(line, idx) => (
                <>
                  <Show when={idx() > 0}>{'\n'}</Show>
                  <For each={line}>
                    {(span) => <span class={ROLE_CLASS[span.role]}>{span.text}</span>}
                  </For>
                </>
              )}
            </For>
          </code>
        </pre>
      </div>
    </div>
  )
}

function useMathEngine(): Accessor<KatexLike | null> {
  const [engine, setEngine] = createSignal<KatexLike | null>(getLoadedMathEngine())
  if (!engine()) {
    void loadMathEngine()
      .then((loaded) => setEngine(() => loaded))
      .catch(() => undefined)
  }
  return engine
}

function MathBlock(props: { readonly tex: string; readonly unclosed?: boolean }): JSX.Element {
  const engine = useMathEngine()
  const [hostEl, setHostEl] = createSignal<HTMLDivElement | null>(null)
  const [copied, setCopied] = createSignal(false)
  let copyTimer: ReturnType<typeof setTimeout> | undefined

  onCleanup(() => {
    if (copyTimer !== undefined) clearTimeout(copyTimer)
  })

  createEffect(() => {
    const el = hostEl()
    if (!el || props.unclosed) return
    const eng = engine()
    if (!eng) {
      el.textContent = props.tex
      return
    }
    renderTexToElement(eng, props.tex, el, true)
  })

  const handleCopy = (): void => {
    void copyText(props.tex).then(ok=>setCopied(ok)).catch(()=>setCopied(false))
    if (copyTimer !== undefined) clearTimeout(copyTimer)
    copyTimer = setTimeout(() => setCopied(false), 1600)
  }

  return (
    <div
      data-testid="math-block"
      data-math-unclosed={props.unclosed ? 'true' : undefined}
      class="group/math relative my-2.5 rounded-[8px] px-2 py-1.5 transition-colors hover:bg-hover-paper/60"
    >
      <Show
        when={!props.unclosed}
        fallback={
          <pre class="m-0 overflow-x-auto text-center font-mono text-[12.5px] leading-[1.6] text-muted">
            {props.tex}
          </pre>
        }
      >
        <div ref={setHostEl} class="minar-math-display text-center" />
      </Show>
      <Show when={!props.unclosed}>
        <button
          type="button"
          data-testid="math-copy-btn"
          aria-label={bi("Copy LaTeX source","复制 LaTeX 源码")}
          onClick={handleCopy}
          class="absolute top-1.5 right-1.5 inline-flex h-6 cursor-pointer items-center gap-1 rounded-[5px] border border-line bg-raised px-1.5 text-[11px] text-muted opacity-0 shadow-control transition-opacity duration-150 group-hover/math:opacity-100 hover:text-title focus-visible:opacity-100"
        >
          <Icon name={copied() ? 'check' : 'copy'} size={11} />
          <span>{copied() ? bi('Copied','已复制') : 'LaTeX'}</span>
        </button>
      </Show>
    </div>
  )
}

function MathInline(props: { readonly tex: string }): JSX.Element {
  const engine = useMathEngine()
  const [hostEl, setHostEl] = createSignal<HTMLSpanElement | null>(null)

  createEffect(() => {
    const el = hostEl()
    if (!el) return
    const eng = engine()
    if (!eng) {
      el.textContent = props.tex
      return
    }
    renderTexToElement(eng, props.tex, el, false)
  })

  return <span ref={setHostEl} data-testid="math-inline" class="minar-math-inline align-baseline" />
}

function renderInlineTokens(tokens: readonly Token[] | undefined): JSX.Element {
  if (!tokens || tokens.length === 0) return null
  return <For each={tokens}>{(tok) => renderInlineToken(tok)}</For>
}

function renderInlineToken(token: Token): JSX.Element {
  switch (token.type) {
    case 'text': {
      const t = token as Tokens.Text
      return t.tokens ? renderInlineTokens(t.tokens) : t.text
    }
    case 'escape':
      return (token as Tokens.Escape).text
    case 'strong':
      return <strong>{renderInlineTokens((token as Tokens.Strong).tokens)}</strong>
    case 'em':
      return <em>{renderInlineTokens((token as Tokens.Em).tokens)}</em>
    case 'del':
      return <del class="text-muted">{renderInlineTokens((token as Tokens.Del).tokens)}</del>
    case 'codespan':
      return <code class="inline-code">{(token as Tokens.Codespan).text}</code>
    case 'mathInline': {
      const math = token as MathInlineToken
      return math.displayMode ? <MathBlock tex={math.text} /> : <MathInline tex={math.text} />
    }
    case 'br':
      return <br />
    case 'link': {
      const link = token as Tokens.Link
      const safe = sanitizeLinkHref(link.href)
      if (!safe) return renderInlineTokens(link.tokens)
      const external = /^https?:/i.test(safe)
      return (
        <a
          href={safe}
          title={link.title ?? undefined}
          target={external ? '_blank' : undefined}
          rel={external ? 'noopener noreferrer' : undefined}
        >
          {renderInlineTokens(link.tokens)}
        </a>
      )
    }
    case 'image': {
      const img = token as Tokens.Image
      const safe = sanitizeLinkHref(img.href)
      if (!safe) return img.text || ''
      return (
        <img
          src={safe}
          alt={img.text}
          title={img.title ?? undefined}
          class="my-2 max-w-full rounded-[8px] border border-line"
          loading="lazy"
        />
      )
    }
    case 'html':
      // Security: never inject raw HTML in a privileged local Agent UI; render literally.
      return (token as Tokens.HTML).raw
    default:
      return 'text' in token && typeof token.text === 'string' ? token.text : token.raw
  }
}

function renderListItem(item: Tokens.ListItem): JSX.Element {
  return (
    <li>
      <Show when={item.task}>
        <input
          type="checkbox"
          checked={Boolean(item.checked)}
          disabled
          class="mr-1.5 align-middle accent-accent"
        />
      </Show>
      <For each={item.tokens}>
        {(child) => {
          if (child.type === 'text') {
            const t = child as Tokens.Text
            return t.tokens ? renderInlineTokens(t.tokens) : t.text
          }
          return renderBlockToken(child)
        }}
      </For>
    </li>
  )
}

function renderTableBlock(table: Tokens.Table): JSX.Element {
  return (
    <div class="timeline-table-scroll my-2.5 overflow-x-auto">
      <table>
        <thead>
          <tr>
            <For each={table.header}>
              {(cell, colIdx) => (
                <th style={{ 'text-align': table.align[colIdx()] ?? 'left' }}>
                  {renderInlineTokens(cell.tokens)}
                </th>
              )}
            </For>
          </tr>
        </thead>
        <tbody>
          <For each={table.rows}>
            {(row) => (
              <tr>
                <For each={row}>
                  {(cell, colIdx) => (
                    <td style={{ 'text-align': table.align[colIdx()] ?? 'left' }}>
                      {renderInlineTokens(cell.tokens)}
                    </td>
                  )}
                </For>
              </tr>
            )}
          </For>
        </tbody>
      </table>
    </div>
  )
}

function renderHeadingBlock(heading: Tokens.Heading): JSX.Element {
  const content = renderInlineTokens(heading.tokens)
  switch (heading.depth) {
    case 1:
      return <h1>{content}</h1>
    case 2:
      return <h2>{content}</h2>
    case 3:
      return <h3>{content}</h3>
    default:
      return <h4>{content}</h4>
  }
}

function renderBlockToken(token: Token): JSX.Element {
  switch (token.type) {
    case 'heading':
      return renderHeadingBlock(token as Tokens.Heading)
    case 'paragraph':
      return <p>{renderInlineTokens((token as Tokens.Paragraph).tokens)}</p>
    case 'text': {
      const t = token as Tokens.Text
      return <p>{t.tokens ? renderInlineTokens(t.tokens) : t.text}</p>
    }
    case 'code': {
      const code = token as Tokens.Code
      return <CodeBlock code={code.text} lang={code.lang} />
    }
    case 'mathBlock': {
      const math = token as MathBlockToken
      return <MathBlock tex={math.text} unclosed={math.unclosed} />
    }
    case 'blockquote':
      return (
        <blockquote>
          <For each={(token as Tokens.Blockquote).tokens}>{(child) => renderBlockToken(child)}</For>
        </blockquote>
      )
    case 'list': {
      const list = token as Tokens.List
      return list.ordered ? (
        <ol start={typeof list.start === 'number' ? list.start : undefined}>
          <For each={list.items}>{(item) => renderListItem(item)}</For>
        </ol>
      ) : (
        <ul>
          <For each={list.items}>{(item) => renderListItem(item)}</For>
        </ul>
      )
    }
    case 'table':
      return renderTableBlock(token as Tokens.Table)
    case 'hr':
      return <hr />
    case 'html':
      // Security: display raw HTML as inert preformatted text, never `innerHTML`.
      return <CodeBlock code={(token as Tokens.HTML).raw.trimEnd()} lang="html" />
    default:
      return 'raw' in token ? <p>{token.raw}</p> : null
  }
}

export interface MarkdownViewProps {
  readonly content: string
  readonly streaming?: boolean
  readonly class?: string
}

export function MarkdownView(props: MarkdownViewProps): JSX.Element {
  const partitioner = createMarkdownPartitioner()
  const blocks = createMemo(() => partitioner.partition(props.content, Boolean(props.streaming)))

  return (
    <div class={`minar-prose ${props.class ?? ''}`}>
      {/* Frozen prefix tokens keep object identity. When a partial token changes
          type (paragraph -> math/code) or a replay replaces the prefix, remount
          only that token rather than keeping stale markup under a reused index. */}
      <For each={blocks().settled}>{(tok) => renderBlockToken(tok)}</For>
      <Show when={blocks().tail} keyed>{(tail) => renderBlockToken(tail)}</Show>
    </div>
  )
}
