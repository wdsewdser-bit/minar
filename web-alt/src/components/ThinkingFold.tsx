import { bi } from '../theme/i18n.ts'
import { createMemo, createSignal, Index, type JSX, Show } from 'solid-js'
import type { MinarStore } from '../kernel/store.ts'
import { thinkingBlocks, thinkingPreview } from '../protocol/features/timeline/thinkingText.ts'
import { Icon } from './Icon.tsx'
import { StatusDot } from './Primitives.tsx'

export interface ThinkingFoldProps {
  /** Stable fold key across live streaming and settled durable states (e.g. `thinking:${messageId}`). */
  readonly foldKey: string
  /** Optional shared store for fold persistence across row reconciliation. */
  readonly store?: MinarStore
  readonly text: string
  readonly streaming?: boolean
  readonly tokens?: number
  readonly deferred?: boolean
  readonly onLoadFull?: () => Promise<void>|void
  readonly testID?: string
}

/**
 * Unified single-row collapsible Thinking / Reasoning primitive shared across:
 * - Main timeline live streaming tail (`LiveRowView` & `TurnRowView`)
 * - Main timeline settled reasoning segments (`ReasoningSegmentView` & `AssistantRowView`)
 * - Inspector Subagent detail view (`AgentsTab`)
 *
 * Keeps a constant 26px single-line height when collapsed from the first streaming token
 * through finalization, eliminating vertical layout jumps while still letting users expand
 * and retain open state seamlessly across commit boundaries.
 */
export function ThinkingFold(props: ThinkingFoldProps): JSX.Element {
  const [localOpen, setLocalOpen] = createSignal(false)
  const [loading,setLoading]=createSignal(false)
  const [error,setError]=createSignal('')
  const load=async()=>{
    if(!props.onLoadFull||loading())return
    setLoading(true);setError('')
    try{await props.onLoadFull()}catch{setError(bi('Could not load reasoning. Try again.','思考过程加载失败，请重试。'))}
    finally{setLoading(false)}
  }

  const open = (): boolean => (props.store ? props.store.isFoldOpen(props.foldKey) : localOpen())

  const toggle = (): void => {
    const nextOpen = !open()
    if (props.store) {
      props.store.toggleFold(props.foldKey)
    } else {
      setLocalOpen(nextOpen)
    }
    if (nextOpen && props.deferred && !props.text && props.onLoadFull) {
      void load()
    }
  }

  const counting = createMemo(
    () => Boolean(props.streaming) && !props.text.trim() && (props.tokens ?? 0) > 0,
  )

  const preview = createMemo(() => {
    if (counting()) return bi(`Approx. ${(props.tokens??0).toLocaleString()} tokens`,`约 ${(props.tokens??0).toLocaleString()} tokens`)
    return thinkingPreview(props.text, Boolean(props.streaming))
  })

  const blocks = createMemo(() => (open() ? thinkingBlocks(props.text) : []))

  return (
    <div
      data-testid={props.testID ?? 'thinking-fold'}
      data-fold-key={props.foldKey}
      data-streaming={props.streaming ? 'true' : 'false'}
      class="flex flex-col"
    >
      <button
        type="button"
        aria-expanded={open()}
        onClick={toggle}
        class="flex h-[26px] min-h-[26px] shrink-0 w-full cursor-pointer items-center gap-2 rounded-[6px] px-1.5 py-0.5 text-left whitespace-nowrap overflow-hidden transition-colors hover:bg-hover-paper"
      >
        <Icon
          name="chevron"
          size={12}
          class={`shrink-0 text-muted transition-transform duration-150 ${open() ? 'rotate-90' : ''}`}
        />
        <Show when={props.streaming}>
          <StatusDot tone="running" size={5} />
        </Show>
        <span class="shrink-0 text-[12px] font-medium text-muted">
          {props.streaming ? bi('Thinking','思考中') : bi('Reasoning','思考过程')}
        </span>
        <Show when={!open() && preview()}>
          <span class="min-w-0 flex-1 truncate text-[12px] text-muted/85">{preview()}</span>
        </Show>
        <Show when={!counting() && (props.tokens ?? 0) > 0}>
          <span class="shrink-0 font-mono text-[11px] text-muted tabular-nums">
            {`${props.tokens} tok`}
          </span>
        </Show>
      </button>

      <Show when={open()}>
        <div
          data-testid="thinking-fold-body"
          class="mt-1 mb-1.5 ml-3 flex max-h-[360px] flex-col gap-2 overflow-y-auto border-l-2 border-line pl-3 text-[12.5px] leading-[1.6] text-muted"
        >
          <Show
            when={blocks().length > 0}
            fallback={
              <div class="whitespace-pre-wrap">
                {props.text || (loading() ? bi('Loading reasoning…','正在加载思考过程…') : bi('No detailed reasoning available','暂无明文思考内容'))}
              </div>
            }
          >
            <Index each={blocks()}>
              {(blk) =>
                blk().kind === 'heading' ? (
                  <div class="font-medium text-title">{blk().text}</div>
                ) : (
                  <div class="whitespace-pre-wrap">{blk().text}</div>
                )
              }
            </Index>
          </Show>
          <Show when={props.deferred&&props.onLoadFull}>
            <button type="button" disabled={loading()} onClick={()=>void load()} class="self-start rounded-[6px] border border-line px-2 py-1 text-[11px] hover:bg-hover-paper">
              {loading()?bi('Loading…','正在加载…'):bi('Load full reasoning','加载完整思考过程')}
            </button>
          </Show>
          <Show when={error()}><span role="alert" class="text-[11px] text-bad">{error()}</span></Show>
        </div>
      </Show>
    </div>
  )
}
