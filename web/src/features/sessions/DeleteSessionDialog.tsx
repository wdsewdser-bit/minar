import { Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import type { createSessionDeletion } from "./createSessionDeletion.ts";

export function DeleteSessionDialog(props: { deletion: ReturnType<typeof createSessionDeletion> }) {
  const { target, deleting, close, confirm } = props.deletion;
  return (
    <Show when={target()}>
      {(session) => (
        <Dialog
          title="确认删除会话"
          busy={deleting()}
          onClose={close}
          footer={
            <>
              <button type="button" class="btn-secondary" disabled={deleting()} onClick={close}>
                取消
              </button>
              <button type="button" class="btn-danger" disabled={deleting()} onClick={() => void confirm()}>
                {deleting() ? "删除中…" : "永久删除"}
              </button>
            </>
          }
        >
          <p>
            确定要永久删除会话「<strong>{session().title || "未命名会话"}</strong>」吗？
          </p>
          <p class="row-d">
            删除后将彻底清除该会话的事件、消息、检查点、账本、工作集及不再被引用的文件快照，且无法恢复。只想收起它可以改用“归档”。
          </p>
        </Dialog>
      )}
    </Show>
  );
}
