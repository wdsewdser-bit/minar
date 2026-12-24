import { createMemo, createSignal, For, Show } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import { Icon } from "../../components/Icon.tsx";
import type { PinnedItem, SessionView } from "../../types.ts";
import type { TowerSnapshot } from "./createLedger.ts";
import { EvidenceReader } from "./Evidence.tsx";
import { LedgerTasks } from "./LedgerTasks.tsx";
import { LongText } from "./LongText.tsx";
import type { ReadEvidence } from "./ledgerEvidence.ts";
import { towerDigest } from "./ledgerGroups.ts";
import { buildLedgerModel, ledgerItems, recordLine } from "./ledgerView.ts";
import type { NoteActions, PinControl } from "./NoteButtons.tsx";

const KIND_LABELS: Record<string, string> = { message: "消息", file_slice: "文件片段", note: "笔记" };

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
  // The session object is new with every event; its notes are not.
  const notes = createMemo(() => props.session?.ledgerNotes);
  const model = createMemo(() => buildLedgerModel(ledgerItems(notes() ?? [])));
  const prefix = () => "ledger:" + (props.session?.session_id ?? "");
  const pin: PinControl = {
    get disabled() {
      return props.pinUnsupported;
    },
    toggle: (id, pinned) => props.onTogglePin("note", id, pinned),
  };
  const blocked = () => model().open.filter((card) => card.status === "blocked").length;
  const messageLabel = (id: string) => {
    const message = props.session?.messages.find((m) => m.message_id === id);
    return message?.text && (message.role === "user" ? "你：" : "助手：") + message.text.replace(/\s+/g, " ").trim();
  };
  const noteLabel = (id: string) => {
    const { open, closed, loose } = model();
    for (const card of [...open, ...closed]) {
      const record = [card.latest, ...card.history].find((r) => r.noteId === id);
      if (record) return card.title + "：" + recordLine(record);
    }
    const record = loose.find((r) => r.noteId === id);
    return record && recordLine(record);
  };
  /** What was pinned rather than its internal id. */
  const pinnedText = (item: PinnedItem) =>
    item.label ||
    (item.target_kind === "message" && messageLabel(item.target_id)) ||
    (item.target_kind === "note" && noteLabel(item.target_id)) ||
    item.target_id;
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

      <Fold
        class="lg-tech"
        id={prefix() + ":tech"}
        summary={
          <>
            <span class="chev" aria-hidden="true" />
            记忆塔 · 技术信息
          </>
        }
      >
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
                  <section aria-label={`记忆塔只读快照 #${snap().revision}`}>
                    <pre class="raw-snapshot">{snap().text}</pre>
                  </section>
                </Show>
              </>
            )}
          </Show>
        </div>
      </Fold>
    </div>
  );
}
