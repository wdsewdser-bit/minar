import { Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";

export function RenameSessionDialog(props: {
  open: boolean;
  text: string;
  renaming: boolean;
  onText: (v: string) => void;
  onClose: () => void;
  onSubmit: (e: Event) => void;
}) {
  return (
    <Show when={props.open}>
      <Dialog
        title="重命名会话"
        as="form"
        busy={props.renaming}
        onClose={props.onClose}
        onSubmit={props.onSubmit}
        footer={
          <>
            <button type="button" class="btn-secondary" disabled={props.renaming} onClick={props.onClose}>
              取消
            </button>
            <button type="submit" class="btn-primary" disabled={props.renaming || !props.text.trim()}>
              {props.renaming ? "保存中…" : "保存"}
            </button>
          </>
        }
      >
        <label class="field">
          <span>会话标题</span>
          <input type="text" value={props.text} onInput={(e) => props.onText(e.currentTarget.value)} />
        </label>
      </Dialog>
    </Show>
  );
}
