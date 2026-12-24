import { createContext, createEffect, createMemo, createSignal, For, on, onCleanup, Show, useContext } from "solid-js";
import { confirmDialog } from "./components/ConfirmDialog.tsx";
import { citations, type EvidenceView, evidenceViewer, type ReadEvidence } from "./ledgerEvidence.ts";
import {
  buildLedgerModel,
  isClosedStatus,
  type LedgerCard,
  type LedgerModel,
  type LedgerRecord,
  ledgerItems,
  previewCount,
  recordLine,
  segmentText,
  type TextBlock,
} from "./ledgerView.ts";
import type { PinnedItem, SessionView } from "./types.ts";
import { Icon } from "./ui.tsx";
import { isFoldOpen, ledgerStatusLabel, setFoldOpen, towerDigest } from "./uiCore.ts";

export interface TowerSnapshot {
  sessionId: string;
  revision: string;
  raw: unknown;
  text: string;
}

const KIND_LABELS: Record<string, string> = { message: "消息", file_slice: "文件片段", note: "笔记" };
const NOTE_KINDS: Record<string, string> = {
  note: "笔记",
  progress: "进展",
  decision: "决定",
  constraint: "约束",
  reasoning: "推理",
};

export interface PinControl {
  disabled: boolean;
  toggle: (noteId: string, pinned: boolean) => void;
}
export interface NoteActions {
  disabled?: boolean;
  onUpdateStatus: (noteId: string, status: string) => void;
  onDelete: (noteId: string) => void;
}

function Block(props: { block: TextBlock }) {
  return (
    <Show
      when={props.block.kind === "decision"}
      fallback={
        <p>
          <Show when={props.block.label}>
            <b class="lg-label">{props.block.label}</b>
          </Show>
          {props.block.text}
        </p>
      }
    >
      <p class="lg-decision">
        <b>决定</b>
        {props.block.text}
      </p>
    </Show>
  );
}

/** 分段排版的长文；超过约 limit 个字先收起 / Segmented long text, clipped after about `limit` characters. */
export function LongText(props: { text: string; foldId: string; limit?: number }) {
  const blocks = createMemo(() => segmentText(props.text));
  const preview = () => previewCount(blocks(), props.limit ?? 220);
  const clipped = () => preview() < blocks().length;
  const expanded = () => isFoldOpen(props.foldId);
  return (
    <div class="lg-text">
      <For each={expanded() || !clipped() ? blocks() : blocks().slice(0, preview())}>
        {(block) => <Block block={block} />}
      </For>
      <Show when={clipped()}>
        <button
          type="button"
          class="lg-more"
          aria-expanded={expanded()}
          onClick={() => setFoldOpen(props.foldId, !expanded())}
        >
          {expanded() ? "收起" : `展开全文（${props.text.length} 字）`}
        </button>
      </Show>
    </div>
  );
}

function StatusChip(props: { status?: string }) {
  return (
    <Show when={props.status}>
      {(status) => <span class={"cs-chip st-" + status()}>{ledgerStatusLabel(status())}</span>}
    </Show>
  );
}

function Flags(props: { record: LedgerRecord }) {
  return (
    <>
      <Show when={props.record.unverified}>
        <span class="lg-warn">
          <Icon name="alert" size={12} />
          证据未验证
        </span>
      </Show>
      <Show when={props.record.pinned}>
        <span class="lg-pinned">
          <Icon name="pin" size={12} />
          已钉住
        </span>
      </Show>
    </>
  );
}

// Only the main ledger supplies a reader. The shared child tab keeps plain citations.
const EvidenceReader = createContext<() => { sessionId: string; read: ReadEvidence } | undefined>();

function Evidence(props: { record: LedgerRecord }) {
  const context = useContext(EvidenceReader);
  const refs = createMemo(() => citations(props.record));
  const [current, setCurrent] = createSignal<EvidenceView>();
  const viewer = evidenceViewer(setCurrent);
  const scope = createMemo(() => JSON.stringify([context?.()?.sessionId, props.record.noteId, refs()]));
  createEffect(on(scope, viewer.close));
  onCleanup(viewer.close);
  const toggle = (seq: string) => {
    if (current()?.seq === seq) return viewer.close();
    const reader = context?.();
    const note = props.record.noteId;
    if (reader && note) void viewer.open(reader.read, { session_id: reader.sessionId, note_id: note, seq });
  };
  return (
    <Show when={refs().length}>
      <span class="lg-citations">
        证据{" "}
        <For each={refs()}>
          {(ref) => (
            <Show when={ref.readable && context?.()} fallback={<span>#{ref.seq}</span>}>
              <button
                type="button"
                class="btn-link"
                aria-label={"查看证据 #" + ref.seq}
                aria-expanded={current()?.seq === ref.seq}
                onClick={() => toggle(ref.seq)}
              >
                #{ref.seq}
              </button>
            </Show>
          )}
        </For>
      </span>
      <Show when={current()}>
        {(view) => (
          <div class="lg-source" role="status" aria-busy={!!view().loading}>
            <div class="lg-meta">
              <b>
                #{view().seq} · {view().title}
              </b>
              <span class="spacer" />
              <button type="button" class="btn-ghost btn-sm" onClick={viewer.close}>
                收起
              </button>
            </div>
            <Show when={view().meta}>
              <span>{view().meta}</span>
            </Show>
            <Show when={view().text}>
              <p>{view().text}</p>
            </Show>
          </div>
        )}
      </Show>
    </Show>
  );
}

function PinButton(props: { record: LedgerRecord; pin?: PinControl }) {
  return (
    <Show when={props.pin && !props.pin.disabled && props.record.noteId}>
      <button
        type="button"
        class="btn-ghost btn-sm lg-pin"
        disabled={props.pin!.disabled}
        onClick={() => props.pin!.toggle(props.record.noteId!, !props.record.pinned)}
      >
        {props.record.pinned ? "取消钉住" : "钉住"}
      </button>
    </Show>
  );
}

function NoteActionButtons(props: { record: LedgerRecord; actions?: NoteActions }) {
  const done = () => isClosedStatus(props.record.status ?? "");
  return (
    <Show when={props.actions && props.record.noteId}>
      <button
        type="button"
        class="btn-ghost btn-sm lg-pin"
        disabled={props.actions!.disabled}
        onClick={() => props.actions!.onUpdateStatus(props.record.noteId!, done() ? "active" : "done")}
      >
        {done() ? "重开" : "完成"}
      </button>
      <button
        type="button"
        class="btn-ghost btn-sm lg-pin lg-del"
        disabled={props.actions!.disabled}
        onClick={() => {
          const id = props.record.noteId!;
          void confirmDialog({ title: "删除这条账本记录？", text: "删除后无法恢复。", confirm: "删除" }).then(
            (yes) => yes && props.actions!.onDelete(id),
          );
        }}
      >
        删除
      </button>
    </Show>
  );
}

function formatLooseText(record: LedgerRecord): string {
  const raw = record.text || record.content;
  if (!raw?.trim().startsWith("{")) return raw;
  try {
    const obj = JSON.parse(raw);
    if (obj && typeof obj === "object" && !Array.isArray(obj)) {
      const lines: string[] = [];
      for (const [k, v] of Object.entries(obj)) {
        if (v === undefined || v === null || v === "" || (Array.isArray(v) && v.length === 0)) continue;
        lines.push(k + ": " + (typeof v === "string" ? v : JSON.stringify(v)));
      }
      if (lines.length > 0) return lines.join("\n");
    }
  } catch {}
  return raw;
}

/** 决定与标记过的旧记录：不能只藏在历史里 / Older decisions and flagged records kept visible. */
function KeptRecord(props: { record: LedgerRecord; foldId: string; pin?: PinControl }) {
  return (
    <li class="lg-record">
      <LongText text={props.record.text || recordLine(props.record)} foldId={props.foldId} limit={120} />
      <div class="lg-meta">
        <Flags record={props.record} />
        <Evidence record={props.record} />
        <span class="spacer" />
        <PinButton record={props.record} pin={props.pin} />
      </div>
    </li>
  );
}

function HistoryEntry(props: { record: LedgerRecord; foldId: string; pin?: PinControl }) {
  return (
    <li>
      <details
        class="lg-entry"
        open={isFoldOpen(props.foldId)}
        onToggle={(event) => setFoldOpen(props.foldId, event.currentTarget.open)}
      >
        <summary>
          <StatusChip status={props.record.status} />
          <span class="lg-line">{recordLine(props.record)}</span>
        </summary>
        <Show when={isFoldOpen(props.foldId)}>
          <LongText text={props.record.text || props.record.content} foldId={props.foldId + ":text"} limit={600} />
          <Show when={props.record.entry?.next_step}>
            <p class="lg-entry-next">
              <b class="lg-label">下一步：</b>
              {props.record.entry?.next_step}
            </p>
          </Show>
          <div class="lg-meta">
            <Flags record={props.record} />
            <Evidence record={props.record} />
            <span class="spacer" />
            <PinButton record={props.record} pin={props.pin} />
          </div>
        </Show>
      </details>
    </li>
  );
}

const fileName = (path: string) => path.split(/[\\/]/).filter(Boolean).pop() ?? path;

export function LedgerTaskCard(props: {
  card: LedgerCard;
  foldKey: string;
  pin?: PinControl;
  noteActions?: NoteActions;
}) {
  const card = () => props.card;
  const open = () => isFoldOpen(props.foldKey, !isClosedStatus(card().status));
  const entry = () => card().latest.entry;
  const nextStep = () => (isClosedStatus(card().status) ? "" : (entry()?.next_step ?? ""));
  const key = (suffix: string) => props.foldKey + ":" + suffix;
  return (
    <details
      class={"lg-task" + (card().status ? " st-" + card().status : "")}
      open={open()}
      onToggle={(event) => {
        if (event.currentTarget.open !== open()) setFoldOpen(props.foldKey, event.currentTarget.open);
      }}
    >
      <summary>
        <span class="chev" aria-hidden="true" />
        <span class="lg-head">
          <span class="lg-title">{card().title}</span>
          <span class="lg-sub">
            <StatusChip status={card().status} />
            <span class="lg-id mono">{card().id}</span>
            <Show when={card().history.length}>
              <span>{card().history.length + 1} 条记录</span>
            </Show>
            <Show when={card().latest.unverified}>
              <span class="lg-warn">
                <Icon name="alert" size={12} />
                证据未验证
              </span>
            </Show>
          </span>
        </span>
      </summary>
      <Show when={open()}>
        <div class="lg-body">
          <Show when={card().latest.text}>
            <LongText text={card().latest.text} foldId={key("latest")} />
          </Show>
          <Show when={nextStep()}>
            <div class="lg-next">
              <b>下一步</b>
              <LongText text={nextStep()} foldId={key("next")} limit={160} />
            </div>
          </Show>
          <Show when={card().standing}>
            <details
              class="lg-standing"
              open={isFoldOpen(key("standing"))}
              onToggle={(event) => setFoldOpen(key("standing"), event.currentTarget.open)}
            >
              <summary>
                <span class="chev" aria-hidden="true" />
                硬性约束（跨换窗永驻）
              </summary>
              <Show when={isFoldOpen(key("standing"))}>
                <div class="lg-standing-body">
                  <LongText text={card().standing!} foldId={key("standing:text")} limit={320} />
                </div>
              </Show>
            </details>
          </Show>
          <Show when={card().workStyle}>
            <details
              class="lg-workstyle"
              open={isFoldOpen(key("workstyle"))}
              onToggle={(event) => setFoldOpen(key("workstyle"), event.currentTarget.open)}
            >
              <summary>
                <span class="chev" aria-hidden="true" />
                工作习惯与经验（跨换窗）
              </summary>
              <Show when={isFoldOpen(key("workstyle"))}>
                <div class="lg-standing-body">
                  <LongText text={card().workStyle!} foldId={key("workstyle:text")} limit={260} />
                </div>
              </Show>
            </details>
          </Show>
          <Show when={card().decisions.length}>
            <div class="lg-kept">
              <h5>此前的决定</h5>
              <ul>
                <For each={card().decisions}>
                  {(record) => <KeptRecord record={record} foldId={key("kept:" + record.seq)} pin={props.pin} />}
                </For>
              </ul>
            </div>
          </Show>
          <Show when={card().flagged.length}>
            <div class="lg-kept">
              <h5>已钉住或待核实</h5>
              <ul>
                <For each={card().flagged}>
                  {(record) => <KeptRecord record={record} foldId={key("kept:" + record.seq)} pin={props.pin} />}
                </For>
              </ul>
            </div>
          </Show>
          <Show when={entry()?.anchors.length}>
            <div class="lg-anchors">
              <span class="lg-k">定位</span>
              <For each={entry()!.anchors}>
                {(anchor) => (
                  <span
                    class="cs-anchor"
                    title={[anchor.path, anchor.note, anchor.text ?? anchor.match].filter(Boolean).join("\n")}
                  >
                    {fileName(anchor.path)}
                  </span>
                )}
              </For>
            </div>
          </Show>
          <div class="lg-meta">
            <Evidence record={card().latest} />
            <Show when={card().latest.pinned}>
              <span class="lg-pinned">
                <Icon name="pin" size={12} />
                已钉住
              </span>
            </Show>
            <span class="spacer" />
            <PinButton record={card().latest} pin={props.pin} />
            <NoteActionButtons record={card().latest} actions={props.noteActions} />
          </div>
          <Show when={card().history.length}>
            <details
              class="lg-history"
              open={isFoldOpen(key("history"))}
              onToggle={(event) => setFoldOpen(key("history"), event.currentTarget.open)}
            >
              <summary>历史 {card().history.length} 条</summary>
              <Show when={isFoldOpen(key("history"))}>
                <ol>
                  <For each={card().history}>
                    {(record) => <HistoryEntry record={record} foldId={key("entry:" + record.seq)} pin={props.pin} />}
                  </For>
                </ol>
              </Show>
            </details>
          </Show>
        </div>
      </Show>
    </details>
  );
}

/** 任务卡（进行中的展开，结束的收进一组）加零散笔记 / Task cards plus loose notes; shared with the subagent ledger tab. */
export function LedgerTasks(props: {
  model: LedgerModel;
  foldPrefix: string;
  pin?: PinControl;
  noteActions?: NoteActions;
  emptyText: string;
}) {
  const openIds = createMemo(() => props.model.open.map((card) => card.id));
  const closedIds = createMemo(() => props.model.closed.map((card) => card.id));
  const byId = createMemo(() => new Map([...props.model.open, ...props.model.closed].map((card) => [card.id, card])));
  const closedKey = () => props.foldPrefix + ":closed";
  // 按任务编号做 key，新记录到达时卡片和展开状态保持 / Keyed by task id so new records keep cards and fold state.
  const Card = (cardProps: { id: string }) => (
    <Show when={byId().get(cardProps.id)}>
      {(card) => (
        <LedgerTaskCard
          card={card()}
          foldKey={props.foldPrefix + ":task:" + cardProps.id}
          pin={props.pin}
          noteActions={props.noteActions}
        />
      )}
    </Show>
  );
  return (
    <Show
      when={openIds().length || closedIds().length || props.model.loose.length}
      fallback={<p class="empty-hint">{props.emptyText}</p>}
    >
      <Show when={openIds().length || closedIds().length}>
        <section class="lg-sec">
          <div class="sec-head">
            <h4>任务</h4>
            <span class="count">{openIds().length} 个未结束</span>
          </div>
          <For each={openIds()} fallback={<p class="empty-hint">没有进行中的任务</p>}>
            {(id) => <Card id={id} />}
          </For>
          <Show when={closedIds().length}>
            <details
              class="lg-closed"
              open={isFoldOpen(closedKey())}
              onToggle={(event) => setFoldOpen(closedKey(), event.currentTarget.open)}
            >
              <summary>
                <span class="chev" aria-hidden="true" />
                已结束 {closedIds().length} 个任务
              </summary>
              <Show when={isFoldOpen(closedKey())}>
                <For each={closedIds()}>{(id) => <Card id={id} />}</For>
              </Show>
            </details>
          </Show>
        </section>
      </Show>
      <Show when={props.model.loose.length}>
        <section class="lg-sec">
          <div class="sec-head">
            <h4>其他笔记</h4>
            <span class="count">{props.model.loose.length}</span>
          </div>
          <ul class="lg-loose">
            <For each={props.model.loose}>
              {(record) => (
                <li class="lg-note">
                  <div class="lg-meta">
                    <Show when={record.kind}>
                      <span class="tag">{NOTE_KINDS[record.kind!] ?? record.kind}</span>
                    </Show>
                    <StatusChip status={record.status} />
                    <Flags record={record} />
                    <Evidence record={record} />
                    <span class="spacer" />
                    <PinButton record={record} pin={props.pin} />
                    <NoteActionButtons record={record} actions={props.noteActions} />
                  </div>
                  <LongText
                    text={formatLooseText(record)}
                    foldId={props.foldPrefix + ":note:" + (record.noteId ?? record.seq)}
                  />
                </li>
              )}
            </For>
          </ul>
        </section>
      </Show>
    </Show>
  );
}

/**
 * 账本：概况、已钉住、按任务归并的笔记，记忆塔内部字段收在底部“技术信息”里 /
 * Ledger: overview, pins and notes grouped by task; tower internals live in a collapsed technical section.
 */
export function LedgerPanel(props: {
  session: SessionView | null;
  tower: TowerSnapshot | null;
  towerBusy: boolean;
  pinUnsupported: boolean;
  readEvidence?: ReadEvidence;
  noteActions?: NoteActions;
  onRefreshTower: () => void;
  onTogglePin: (kind: "message" | "file_slice" | "note", id: string, pinned: boolean) => void;
}) {
  const [showRaw, setShowRaw] = createSignal(false);
  const current = () =>
    props.tower && props.session && props.tower.sessionId === props.session.session_id ? props.tower : null;
  const digest = createMemo(() => towerDigest(current()?.raw));
  const model = createMemo(() => buildLedgerModel(ledgerItems(props.session?.ledgerNotes ?? [])));
  const prefix = () => "ledger:" + (props.session?.session_id ?? "");
  const pin: PinControl = {
    get disabled() {
      return props.pinUnsupported;
    },
    toggle: (id, pinned) => props.onTogglePin("note", id, pinned),
  };
  const blocked = () => model().open.filter((card) => card.status === "blocked").length;
  const messageLabelById = createMemo(() => {
    const map = new Map<string, string>();
    for (const m of props.session?.messages ?? []) {
      if (m.text) map.set(m.message_id, (m.role === "user" ? "你：" : "助手：") + m.text.replace(/\s+/g, " ").trim());
    }
    return map;
  });
  const noteLabelById = createMemo(() => {
    const map = new Map<string, string>();
    const cur = model();
    for (const card of [...cur.open, ...cur.closed]) {
      for (const r of [card.latest, ...card.history]) {
        if (r.noteId) map.set(r.noteId, card.title + "：" + recordLine(r));
      }
    }
    for (const r of cur.loose) {
      if (r.noteId) map.set(r.noteId, recordLine(r));
    }
    return map;
  });
  /** 钉住项尽量显示内容而不是内部编号（O(1) 索引查询） / Show what was pinned rather than its internal id. */
  const pinnedText = (item: PinnedItem) => {
    if (item.label) return item.label;
    if (item.target_kind === "message") return messageLabelById().get(item.target_id) ?? item.target_id;
    if (item.target_kind === "note") return noteLabelById().get(item.target_id) ?? item.target_id;
    return item.target_id;
  };
  return (
    <div class="ledger">
      <Show
        when={props.session?.claudeInTurnHandoff?.enabled === false ? props.session.claudeInTurnHandoff : undefined}
      >
        {(mode) => <p class="inline-note">{mode().message ?? "Claude 回合内换窗未启用"}</p>}
      </Show>

      <section class="lg-overview">
        <div class="sec-head">
          <h4>概况</h4>
          <button
            type="button"
            class="btn-ghost btn-sm"
            disabled={!props.session || props.towerBusy}
            title={!props.session ? "先选择会话" : "读取当前会话的只读快照"}
            onClick={props.onRefreshTower}
          >
            <Icon name="refresh" size={14} />
            {props.towerBusy ? "读取中…" : "刷新"}
          </button>
        </div>
        <Show when={props.session} fallback={<p class="empty-hint">未选择会话</p>}>
          <p class="lg-stats">
            <span class="st-active">进行中 {model().open.length - blocked()}</span>
            <Show when={blocked()}>
              <span class="st-blocked">受阻 {blocked()}</span>
            </Show>
            <span>已结束 {model().closed.length}</span>
            <span>记录 {props.session?.ledgerNotes.length ?? 0}</span>
          </p>
          <Show
            when={digest().summary}
            fallback={
              <Show when={!current()}>
                <p class="empty-hint">{props.towerBusy ? "正在读取概况…" : "尚未读取概况，点“刷新”获取。"}</p>
              </Show>
            }
          >
            <LongText text={digest().summary} foldId={prefix() + ":summary"} limit={200} />
          </Show>
        </Show>
      </section>

      <Show when={props.session?.pinnedItems.length}>
        <section class="lg-sec">
          <div class="sec-head">
            <h4>已钉住</h4>
            <span class="count">{props.session?.pinnedItems.length}</span>
          </div>
          <ul class="lg-pins">
            <For each={props.session?.pinnedItems ?? []}>
              {(item) => (
                <li class="ledger-item">
                  <span class="tag">{KIND_LABELS[item.target_kind] ?? item.target_kind}</span>
                  <span
                    class="lg-pin-text"
                    classList={{ mono: item.target_kind === "file_slice" }}
                    title={item.target_id}
                  >
                    {pinnedText(item)}
                  </span>
                  <Show when={!props.pinUnsupported}>
                    <button
                      type="button"
                      class="btn-ghost btn-sm"
                      onClick={() => props.onTogglePin(item.target_kind, item.target_id, false)}
                    >
                      取消钉住
                    </button>
                  </Show>
                </li>
              )}
            </For>
          </ul>
        </section>
      </Show>

      <EvidenceReader.Provider
        value={() =>
          props.session && props.readEvidence
            ? { sessionId: props.session.session_id, read: props.readEvidence }
            : undefined
        }
      >
        <LedgerTasks
          model={model()}
          foldPrefix={prefix()}
          pin={pin}
          noteActions={props.noteActions}
          emptyText="暂无笔记"
        />
      </EvidenceReader.Provider>

      <Show when={!props.pinUnsupported && props.session && !props.session.pinnedItems.length}>
        <p class="empty-hint lg-pin-hint">还没有钉住的内容。可在消息的操作菜单里“钉住”。</p>
      </Show>

      <details
        class="lg-tech"
        open={isFoldOpen(prefix() + ":tech")}
        onToggle={(event) => setFoldOpen(prefix() + ":tech", event.currentTarget.open)}
      >
        <summary>
          <span class="chev" aria-hidden="true" />
          记忆塔 · 技术信息
        </summary>
        <div class="lg-tech-body">
          <Show when={props.session?.claudeInTurnHandoff?.enabled}>
            <p class="empty-hint">上次 Claude SDK 回合已启用回合内换窗</p>
          </Show>
          <Show
            when={current()}
            fallback={<p class="empty-hint">{props.session ? "尚未读取记忆塔快照。" : "未选择会话"}</p>}
          >
            {(snap) => (
              <>
                <For each={digest().rows}>
                  {(row) => (
                    <div class="kv">
                      <span>{row.label}</span>
                      <b>{row.value}</b>
                    </div>
                  )}
                </For>
                <div class="kv">
                  <span>快照版本</span>
                  <b class="mono">#{snap().revision}</b>
                </div>
                <button type="button" class="btn-link" aria-expanded={showRaw()} onClick={() => setShowRaw((v) => !v)}>
                  {showRaw() ? "收起原文" : "查看原文"} <Icon name={showRaw() ? "down" : "chevron"} size={13} />
                </button>
                <Show when={showRaw()}>
                  <pre class="raw-snapshot" aria-label={`记忆塔只读快照 #${snap().revision}`}>
                    {snap().text}
                  </pre>
                </Show>
              </>
            )}
          </Show>
        </div>
      </details>
    </div>
  );
}
