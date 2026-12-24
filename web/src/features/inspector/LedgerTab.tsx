import { type JSX, Show } from "solid-js";

/** The form for a new note. */
export interface NoteDraft {
  open: boolean;
  kind: string;
  text: string;
  pinned: boolean;
}

/** The ledger of the session, given as children, with a form to add a note by hand. */
export function LedgerTab(props: {
  draft: NoteDraft;
  onDraft: (change: Partial<NoteDraft>) => void;
  /** Missing when the server cannot change notes. */
  onSave?: () => void;
  saving: boolean;
  children: JSX.Element;
}) {
  return (
    <>
      <div class="sec-head">
        <span>记忆账本 & Pin（跨换窗）</span>
        <Show when={props.onSave}>
          <button type="button" class="usage-link" onClick={() => props.onDraft({ open: !props.draft.open })}>
            {props.draft.open ? "收起" : "+ 新增约束"}
          </button>
        </Show>
      </div>

      <Show when={props.draft.open && props.onSave}>
        <form
          class="panel-card insp-form"
          onSubmit={(event) => {
            event.preventDefault();
            props.onSave?.();
          }}
        >
          <div class="insp-form-row">
            <select
              aria-label="记录类型"
              value={props.draft.kind}
              onChange={(e) => props.onDraft({ kind: e.currentTarget.value })}
            >
              <option value="constraint">约束 (constraint)</option>
              <option value="progress">进展 (progress)</option>
              <option value="decision">决策 (decision)</option>
              <option value="reasoning">推理 (reasoning)</option>
            </select>
            <label class="inline-check">
              <input
                type="checkbox"
                checked={props.draft.pinned}
                onChange={(e) => props.onDraft({ pinned: e.currentTarget.checked })}
              />
              <span>钉住</span>
            </label>
          </div>
          <textarea
            rows={2}
            placeholder="输入需要跨上下文换窗保留的约束、目标或结论…"
            value={props.draft.text}
            onInput={(e) => props.onDraft({ text: e.currentTarget.value })}
          />
          <div class="insp-form-actions">
            <button type="button" class="btn-secondary btn-sm" onClick={() => props.onDraft({ open: false })}>
              取消
            </button>
            <button type="submit" class="btn-primary btn-sm" disabled={!props.draft.text.trim() || props.saving}>
              保存记录
            </button>
          </div>
        </form>
      </Show>

      <div class="insp-ledger-host">{props.children}</div>
    </>
  );
}
