import { For, Show, createMemo, createSignal } from "solid-js";
import type { SessionView } from "./types.ts";
import { towerDigest } from "./uiCore.ts";
import { Icon } from "./ui.tsx";

export interface TowerSnapshot { sessionId: string; revision: string; raw: unknown; text: string }

const KIND_LABELS: Record<string, string> = { message: "消息", file_slice: "文件片段", note: "笔记" };

/**
 * 账本：记忆塔摘要（可查看只读原文）、已钉住、笔记 / Ledger: tower digest with read-only raw view,
 * pinned items and notes. 桌面在右侧抽屉，手机在底部弹层里 / Drawer on desktop, sheet on mobile.
 */
function taskNote(content: string): string {
  try {
    const value = JSON.parse(content);
    if (typeof value.task_id !== "string" || typeof value.title !== "string") return content;
    const anchors = Array.isArray(value.anchors) ? value.anchors.map((a: { path: string }) => a.path).join("、") : "";
    const evidence = Array.isArray(value.evidence) ? value.evidence.map((n: number) => "#" + n).join("、") : "";
    return [value.title + " [" + value.task_id + "]", value.text, value.next_step && "下一步：" + value.next_step,
      anchors && "定位：" + anchors, evidence && "证据：" + evidence].filter(Boolean).join("　");
  } catch { return content; }
}

export function LedgerPanel(props: {
  session: SessionView | null;
  tower: TowerSnapshot | null;
  towerBusy: boolean;
  pinUnsupported: boolean;
  onRefreshTower: () => void;
  onTogglePin: (kind: "message" | "file_slice" | "note", id: string, pinned: boolean) => void;
}) {
  const [showRaw, setShowRaw] = createSignal(false);
  const current = () => (props.tower && props.session && props.tower.sessionId === props.session.session_id ? props.tower : null);
  const digest = createMemo(() => towerDigest(current()?.raw));
  return (
    <div class="ledger">
      <section class="ledger-sec">
        <div class="sec-head">
          <h4>记忆塔</h4>
          <button type="button" class="btn-ghost btn-sm" disabled={!props.session || props.towerBusy} title={!props.session ? "先选择会话" : "读取当前会话的只读快照"} onClick={props.onRefreshTower}>
            <Icon name="refresh" size={14} />{props.towerBusy ? "读取中…" : "刷新"}
          </button>
        </div>
        <Show when={current()} fallback={<p class="empty-hint">{props.session ? "尚未读取。点“刷新”获取当前会话的只读快照。" : "未选择会话"}</p>}>
          {(snap) => (
            <>
              <For each={digest().rows}>{(row) => <div class="kv"><span>{row.label}</span><b>{row.value}</b></div>}</For>
              <Show when={digest().summary}><p class="tower-summary">{digest().summary}</p></Show>
              <div class="kv"><span>快照版本</span><b class="mono">#{snap().revision}</b></div>
              <button type="button" class="btn-link" aria-expanded={showRaw()} onClick={() => setShowRaw((v) => !v)}>
                {showRaw() ? "收起原文" : "查看原文"} <Icon name={showRaw() ? "down" : "chevron"} size={13} />
              </button>
              <Show when={showRaw()}>
                <pre class="raw-snapshot" aria-label={`记忆塔只读快照 #${snap().revision}`}>{snap().text}</pre>
              </Show>
            </>
          )}
        </Show>
      </section>

      <section class="ledger-sec">
        <div class="sec-head"><h4>已钉住</h4><span class="count">{props.session?.pinnedItems.length ?? 0}</span></div>
        <For each={props.session?.pinnedItems ?? []} fallback={<p class="empty-hint">还没有钉住的内容。可在消息的操作菜单里“钉住”。</p>}>
          {(item) => (
            <div class="ledger-item">
              <div class="ledger-text">
                <span class="tag">{KIND_LABELS[item.target_kind] ?? item.target_kind}</span>
                <span class="mono truncate" title={item.target_id}>{item.label || item.target_id}</span>
              </div>
              <button type="button" class="btn-ghost btn-sm" disabled={props.pinUnsupported} onClick={() => props.onTogglePin(item.target_kind, item.target_id, false)}>取消钉住</button>
            </div>
          )}
        </For>
      </section>

      <section class="ledger-sec">
        <div class="sec-head"><h4>笔记</h4><span class="count">{props.session?.ledgerNotes.length ?? 0}</span></div>
        <Show when={props.session?.claudeInTurnHandoff}>{(mode) => (
          <p class="empty-hint">{mode().enabled ? "上次 Claude SDK 回合已启用回合内换窗" : (mode().message ?? "Claude 回合内换窗未启用")}</p>
        )}</Show>
        <For each={props.session?.ledgerNotes ?? []} fallback={<p class="empty-hint">暂无笔记</p>}>
          {(note) => (
            <div class="ledger-item note">
              <div class="ledger-text">
                <div class="note-meta">
                  <span class="tag">{note.kind}</span>
                  <Show when={note.status}><span>{note.status}</span></Show>
                  <Show when={note.evidence_status}><span class="warn-text"><Icon name="alert" size={13} /> 证据未验证</span></Show>
                  <Show when={note.is_pinned}><span class="ac-text">已钉住</span></Show>
                </div>
                <p>{note.note_id.startsWith("bridge-ledger-") ? taskNote(note.content) : note.content}</p>
              </div>
              <button type="button" class="btn-ghost btn-sm reveal" disabled={props.pinUnsupported} onClick={() => props.onTogglePin("note", note.note_id, !note.is_pinned)}>
                {note.is_pinned ? "取消钉住" : "钉住"}
              </button>
            </div>
          )}
        </For>
      </section>
    </div>
  );
}
