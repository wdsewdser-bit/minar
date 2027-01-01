import type { KatexOptions } from 'katex'

/**
 * Security-hardened, on-demand KaTeX loader & renderer.
 *
 * - Never loaded on conversations without math syntax (lives in its own `math` chunk).
 * - Locks `trust: false` (disables `\href`, `\url`, `\htmlClass`, `\htmlStyle`, `\includegraphics`),
 *   `maxExpand: 1000`, and `maxSize: 10` to defend against XSS and macro-expansion DoS in a
 *   privileged local Agent UI.
 */

export interface KatexLike {
  readonly renderToString: (tex: string, options?: KatexOptions) => string
  readonly render?: (tex: string, element: HTMLElement, options?: KatexOptions) => void
}

export const SAFE_KATEX_OPTIONS: Readonly<Omit<KatexOptions, 'displayMode'>> = {
  output: 'htmlAndMathml',
  throwOnError: false,
  errorColor: 'var(--ui-muted)',
  strict: 'ignore',
  trust: false,
  maxExpand: 1000,
  maxSize: 10,
}

export interface MathRenderResult {
  readonly html: string
  readonly failed: boolean
}

export function renderTexWithEngine(
  engine: KatexLike,
  tex: string,
  displayMode: boolean,
): MathRenderResult {
  const cleaned = tex.trim()
  if (!cleaned) return { html: '', failed: false }
  try {
    const html = engine.renderToString(cleaned, {
      ...SAFE_KATEX_OPTIONS,
      displayMode,
    })
    return { html, failed: html.includes('katex-error') }
  } catch {
    return { html: '', failed: true }
  }
}

/** Renders LaTeX directly into a DOM container using `katex.render` (zero `innerHTML`). */
export function renderTexToElement(
  engine: KatexLike,
  tex: string,
  element: HTMLElement,
  displayMode: boolean,
): boolean {
  const cleaned = tex.trim()
  if (!cleaned) {
    element.textContent = ''
    return false
  }
  try {
    if (typeof engine.render === 'function') {
      engine.render(cleaned, element, {
        ...SAFE_KATEX_OPTIONS,
        displayMode,
      })
      return true
    }
    element.textContent = cleaned
    return false
  } catch {
    element.textContent = cleaned
    return false
  }
}

let cachedEngine: KatexLike | null = null
let pendingEngine: Promise<KatexLike> | null = null

export function getLoadedMathEngine(): KatexLike | null {
  return cachedEngine
}

export async function loadMathEngine(): Promise<KatexLike> {
  if (cachedEngine) return cachedEngine
  if (!pendingEngine) {
    pendingEngine = Promise.all([import('katex'), import('katex/dist/katex.min.css')]).then(
      ([katexMod]) => {
        const candidate = 'default' in katexMod && katexMod.default ? katexMod.default : katexMod
        cachedEngine = candidate as KatexLike
        return cachedEngine
      },
    )
  }
  return pendingEngine
}
