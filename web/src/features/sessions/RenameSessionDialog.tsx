import { Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import type { createSessionRename } from "./createSessionRename.ts";

export function RenameSessionDialog(props: { rename: ReturnType<typeof createSessionRename> }) {
  const { target, text, setText, saving, close, submit } = props.rename;
  return (
    <Show when={target()}>
      <Dialog
        title="重命名会话"
        as="form"
        busy={saving()}
        onClose={close}
        onSubmit={(e) => void submit(e)}
        footer={
          <>
            <button type="button" class="btn-secondary" disabled={saving()} onClick={close}>
              取消
            </button>
            <button type="submit" class="btn-primary" disabled={saving() || !text().trim()}>
              {saving() ? "保存中…" : "保存"}
            </button>
          </>
        }
      >
        <label class="field">
          <span>会话标题</span>
          <input type="text" value={text()} onInput={(e) => setText(e.currentTarget.value)} />
        </label>
      </Dialog>
    </Show>
  );
}
