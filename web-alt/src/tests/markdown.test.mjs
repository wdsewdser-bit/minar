import assert from 'node:assert/strict'
import { test } from 'node:test'
import katex from 'katex'
import {
  createMarkdownPartitioner,
  partitionMarkdownBlocks,
  sanitizeLinkHref,
} from '../lib/markdownBlocks.ts'
import { renderTexWithEngine } from '../lib/mathRenderer.ts'

test('partitionMarkdownBlocks freezes completed blocks while streaming and isolates trailing block', () => {
  const source =
    '# Heading\n\nFirst paragraph.\n\n```powershell\ncd C:\\Dev\n.\\harness.exe serve\n```\n\nStreaming tail...'
  const streaming = partitionMarkdownBlocks(source, true)
  assert.equal(streaming.settled.length, 3)
  assert.equal(streaming.settled[0].type, 'heading')
  assert.equal(streaming.settled[1].type, 'paragraph')
  assert.equal(streaming.settled[2].type, 'code')
  assert.ok(streaming.tail)
  assert.equal(streaming.tail.type, 'paragraph')

  const settled = partitionMarkdownBlocks(source, false)
  assert.equal(settled.settled.length, 4)
  assert.equal(settled.tail, null)
})

test('partitionMarkdownBlocks handles empty and single-block streaming safely', () => {
  assert.deepEqual(partitionMarkdownBlocks('', true), { settled: [], tail: null })
  const single = partitionMarkdownBlocks('Hello streaming', true)
  assert.equal(single.settled.length, 0)
  assert.equal(single.tail?.type, 'paragraph')
})

test('sanitizeLinkHref blocks unsafe schemes and preserves safe URLs', () => {
  assert.equal(
    sanitizeLinkHref('https://github.com/wdsewdser-bit/minar'),
    'https://github.com/wdsewdser-bit/minar',
  )
  assert.equal(sanitizeLinkHref('http://127.0.0.1:8787'), 'http://127.0.0.1:8787')
  assert.equal(sanitizeLinkHref('/api/sessions/1'), '/api/sessions/1')
  assert.equal(sanitizeLinkHref('#section-1'), '#section-1')
  assert.equal(sanitizeLinkHref('mailto:test@example.com'), 'mailto:test@example.com')

  assert.equal(sanitizeLinkHref('javascript:alert(1)'), null)
  assert.equal(sanitizeLinkHref('JAVASCRIPT:alert(1)'), null)
  assert.equal(sanitizeLinkHref('data:text/html,<script>alert(1)</script>'), null)
  assert.equal(sanitizeLinkHref('vbscript:msgbox(1)'), null)
  assert.equal(sanitizeLinkHref('   '), null)
})

test('lexer preserves LaTeX backslashes (\\\\, \\,, \\!) and renders all 7 canonical formulas losslessly', () => {
  const sample = [
    '行内质能方程：$E = mc^2$，以及括号写法 \\(a^2 + b^2 = c^2\\)。',
    '',
    '$$e^{i\\pi} + 1 = 0$$',
    '',
    '$$x = \\frac{-b \\pm \\sqrt{b^2 - 4ac}}{2a}$$',
    '',
    '$$\\sum_{k=1}^{n} k = \\frac{n(n+1)}{2}, \\qquad \\int_{0}^{\\infty} e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}$$',
    '',
    '$$A = \\begin{pmatrix} a_{11} & a_{12} \\\\ a_{21} & a_{22} \\end{pmatrix}, \\qquad \\det A = a_{11}a_{22} - a_{12}a_{21}$$',
    '',
    '$$\\lim_{x \\to 0} \\frac{\\sin x}{x} = 1, \\qquad \\frac{d}{dx}\\ln x = \\frac{1}{x}$$',
    '',
    '$$f(x) = \\frac{1}{\\sigma\\sqrt{2\\pi}} \\exp\\!\\left(-\\frac{(x-\\mu)^2}{2\\sigma^2}\\right)$$',
    '',
    '$$\\begin{aligned} (a+b)^2 &= a^2 + 2ab + b^2 \\\\ (a-b)^2 &= a^2 - 2ab + b^2 \\end{aligned}$$',
    '',
    '\\[\\nabla \\cdot \\mathbf{E} = \\frac{\\rho}{\\varepsilon_0}\\]',
  ].join('\n')

  const { settled } = partitionMarkdownBlocks(sample, false)
  const mathBlocks = settled.filter((t) => t.type === 'mathBlock')
  assert.equal(mathBlocks.length, 8, `Expected 8 display math blocks, got ${mathBlocks.length}`)

  // Verify marked did NOT eat \\, \,, or \!
  assert.ok(mathBlocks[2].text.includes('\\,dx'), 'must preserve \\, spacing command')
  assert.ok(mathBlocks[3].text.includes('\\\\'), 'must preserve matrix row separator \\\\')
  assert.ok(mathBlocks[5].text.includes('\\!\\left'), 'must preserve \\! negative thin space')
  assert.ok(mathBlocks[6].text.includes('\\\\'), 'must preserve aligned row separator \\\\')

  for (const blk of mathBlocks) {
    const out = renderTexWithEngine(katex, blk.text, true)
    assert.equal(out.failed, false, `KaTeX failed on "${blk.text}"`)
    assert.ok(out.html.includes('katex-display'), 'display math must emit katex-display')
  }

  // Verify inline tokens ($...$ and \(...\))
  const firstPara = settled[0]
  assert.equal(firstPara.type, 'paragraph')
  const inlineMaths = (firstPara.tokens ?? []).filter((t) => t.type === 'mathInline')
  assert.equal(inlineMaths.length, 2)
  assert.equal(inlineMaths[0].text, 'E = mc^2')
  assert.equal(inlineMaths[1].text, 'a^2 + b^2 = c^2')
  for (const tok of inlineMaths) {
    const out = renderTexWithEngine(katex, tok.text, false)
    assert.equal(out.failed, false)
    assert.ok(out.html.includes('class="katex"'))
  }
})

test('currency amounts, shell variables, and code blocks are never misparsed as math', () => {
  const prose = [
    '价格从 $5 到 $10 不等，也可以写成从$5涨到$10元，或者 $100+$200。',
    '',
    'Shell 变量：echo $HOME and $USER 以及 $env:PATH。',
    '',
    '行内代码 `$E = mc^2$` 与 `\\(x+1\\)` 保持原样。',
    '',
    '```markdown',
    '$$e^{i\\pi} + 1 = 0$$',
    '```',
  ].join('\n')

  const { settled } = partitionMarkdownBlocks(prose, false)
  assert.equal(
    settled.some((t) => t.type === 'mathBlock'),
    false,
    'fenced code block containing $$ must stay code, never mathBlock',
  )
  for (const blk of settled) {
    if (blk.type === 'paragraph') {
      const hasMath = (blk.tokens ?? []).some((t) => t.type === 'mathInline')
      assert.equal(hasMath, false, `Unexpected mathInline in prose: "${blk.raw}"`)
    }
  }
})

test('streaming unclosed display math stays marked unclosed without corrupting LaTeX', () => {
  const partial = '推导如下：\n\n$$\\begin{pmatrix} a_{11} & a_{12} \\\\ a_{21}'
  const { settled, tail } = partitionMarkdownBlocks(partial, true)
  assert.equal(settled.length, 1)
  assert.equal(tail?.type, 'mathBlock')
  assert.equal(tail?.unclosed, true)
  assert.ok(tail?.text.includes('\\\\'), 'unclosed streaming math still preserves \\\\')
})

test('KaTeX security sandbox blocks javascript: \\href XSS and bounds recursive macro expansion', () => {
  const xss = renderTexWithEngine(katex, '\\href{javascript:alert(1)}{click}', false)
  assert.equal(xss.html.includes('<a '), false, 'trust:false must never emit <a> link elements')
  assert.equal(xss.html.includes('href='), false, 'trust:false must never emit href attributes')

  const bomb = renderTexWithEngine(katex, '\\def\\a{\\a\\a}\\a', false)
  assert.equal(bomb.failed, true, 'recursive macro DoS must fail cleanly via maxExpand')
})

test('createMarkdownPartitioner freezes settled block references with zero churn and matches cold lexing', () => {
  const full = [
    '## Incremental Stream\n\n',
    'Intro paragraph with $E = mc^2$ inline math.\n\n',
    '```ts\nconst a = 1\nconst b = a + 2\nexport function sum(x: number): number { return x + b }\n```\n\n',
    '$$e^{i\\pi} + 1 = 0$$\n\n',
    '- item one\n\n- item two\n\n',
    'Closing summary paragraph.',
  ].join('')

  const partitioner = createMarkdownPartitioner()
  let prevSettled = []
  let refChurn = 0
  for (let len = 12; len < full.length; len += 17) {
    const slice = partitioner.partition(full.slice(0, len), true)
    const overlap = Math.min(prevSettled.length, slice.settled.length)
    for (let i = 0; i < overlap; i += 1) {
      if (prevSettled[i] !== slice.settled[i]) refChurn += 1
    }
    prevSettled = slice.settled
  }

  const incrementalFinal = partitioner.partition(full, false)
  const coldFinal = partitionMarkdownBlocks(full, false)
  assert.equal(refChurn, 0, `Expected 0 settled token ref churn during streaming, got ${refChurn}`)
  assert.equal(incrementalFinal.tail, null)
  assert.equal(incrementalFinal.settled.length, coldFinal.settled.length)
  assert.deepEqual(
    incrementalFinal.settled.map((t) => ({ type: t.type, raw: t.raw })),
    coldFinal.settled.map((t) => ({ type: t.type, raw: t.raw })),
  )
})
