import { bi } from '../../theme/i18n.ts'
import { createMemo, For, type JSX, Show } from 'solid-js'
import type { ChildNote, LedgerNote } from '../../protocol/types.ts'
import { Badge, EmptyNote } from '../Primitives.tsx'
import {
  groupChildNotes,
  isClosedLedgerStatus,
  type LedgerTaskGroup,
  parseNoteContent,
} from './ledgerModel.ts'
import { stateLabelZh, stateTone } from './types.ts'

function ReadNote(props: { readonly note: LedgerNote }) {
  const parsed = createMemo(() => parseNoteContent(props.note.content))
  const status = () => parsed().status ?? props.note.status ?? ''
  return (
    <div
      class="border-t border-line py-2 text-[12px]"
      data-testid={`child-ledger-note-${props.note.note_id}`}
    >
      <div class="flex flex-wrap items-center gap-1.5">
        <Badge label={props.note.kind} />
        <Show when={parsed().title}>
          <span class="font-medium text-title">{parsed().title}</span>
        </Show>
        <Show when={status()}>
          <Badge label={stateLabelZh(status())} tone={stateTone(status())} />
        </Show>
      </div>
      <div class="mt-1 whitespace-pre-wrap text-ink">{parsed().text}</div>
      <Show when={parsed().nextStep && !isClosedLedgerStatus(status())}>
        <div class="mt-1 text-[11px] text-muted">{bi("Next step: ", "下一步：")}{parsed().nextStep}</div>
      </Show>
      <Show when={parsed().anchors.length}>
        <div class="mt-1 flex flex-wrap gap-1">
          <For each={parsed().anchors}>
            {(anchor) => (
              <span
                class="max-w-full truncate text-[11px] font-mono text-muted"
                title={[anchor.path, anchor.detail].filter(Boolean).join('\n')}
              >
                {anchor.path}
              </span>
            )}
          </For>
        </div>
      </Show>
      <Show when={parsed().evidence.length}>
        <div class="mt-1 flex flex-wrap gap-1">
          <For each={parsed().evidence}>{(seq) => <Badge label={`#${seq}`} />}</For>
        </div>
      </Show>
    </div>
  )
}

function Task(props: { readonly card: LedgerTaskGroup; readonly opened: boolean }) {
  return (
    <details
      open={props.opened}
      class="rounded-[8px] border border-line bg-paper px-3 py-2.5"
      data-testid={`child-ledger-task-${props.card.id}`}
    >
      <summary class="cursor-pointer text-[12px] text-title font-medium">
        {props.card.title}{' '}
        <Badge label={stateLabelZh(props.card.status)} tone={stateTone(props.card.status)} />
      </summary>
      <p class="my-1 text-[11px] font-mono text-muted">{props.card.id}</p>
      <ReadNote note={props.card.latest} />
      <Show when={props.card.standing}>
        <details class="py-1 text-[11px]">
          <summary class="cursor-pointer text-muted">{bi("Standing rules", "持续规则")}</summary>
          <p class="whitespace-pre-wrap text-ink">{props.card.standing}</p>
        </details>
      </Show>
      <Show when={props.card.workStyle}>
        <details class="py-1 text-[11px]">
          <summary class="cursor-pointer text-muted">{bi("Work style", "工作方式")}</summary>
          <p class="whitespace-pre-wrap text-ink">{props.card.workStyle}</p>
        </details>
      </Show>
      <Show when={props.card.decisions.length}>
        <div class="pt-1 text-[11px] text-muted">
          {bi("Earlier decisions", "早期决策")}<For each={props.card.decisions}>{(note) => <ReadNote note={note} />}</For>
        </div>
      </Show>
      <Show when={props.card.history.length}>
        <details class="border-t border-line py-2 text-[11px]">
          <summary class="cursor-pointer text-muted">{bi(`History ${props.card.history.length}`, `历史记录 ${props.card.history.length}`)}</summary>
          <For each={props.card.history}>{(note) => <ReadNote note={note} />}</For>
        </details>
      </Show>
    </details>
  )
}

export function ChildLedgerView(props: { readonly notes: readonly ChildNote[] }): JSX.Element {
  const grouped = createMemo(() => groupChildNotes(props.notes))
  const open = createMemo(() => grouped().open.map((card) => card.id))
  const closed = createMemo(() => grouped().closed.map((card) => card.id))
  const cards = createMemo(
    () => new Map([...grouped().open, ...grouped().closed].map((card) => [card.id, card])),
  )
  return (
    <div data-testid="agent-ledger-panel" class="flex flex-col gap-2">
      <Show when={props.notes.length} fallback={<EmptyNote label={bi("No key records for this subagent", "该子代理暂无关键记录")} />}>
        <For each={open()}>
          {(id) => (
            <Show when={cards().get(id)}>{(card) => <Task card={card()} opened={true} />}</Show>
          )}
        </For>
        <Show when={closed().length}>
          <details data-testid="child-ledger-closed-fold" class="border-t border-line py-2">
            <summary class="cursor-pointer text-[11px] text-muted">{bi(`Closed tasks ${closed().length}`, `已关闭任务 ${closed().length}`)}</summary>
            <div class="mt-2 flex flex-col gap-2">
              <For each={closed()}>
                {(id) => (
                  <Show when={cards().get(id)}>
                    {(card) => <Task card={card()} opened={false} />}
                  </Show>
                )}
              </For>
            </div>
          </details>
        </Show>
        <Show when={grouped().loose.length}>
          <div class="text-[11px] text-muted">{bi("Other entries", "其他条目")}</div>
          <For each={grouped().loose}>{(note) => <ReadNote note={note} />}</For>
        </Show>
      </Show>
    </div>
  )
}
