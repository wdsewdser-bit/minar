import { Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";

export function DeleteSessionDialog(props: {
  target: { session_id: string; title: string; lastSeq: string } | null;
  deleting: boolean;
  onClose: () => void;
  onConfirm: () => void;
}) {
  return (
    <Show when={props.target}>
      {(target) => (
        <Dialog
          title="确认删除会话"
          busy={props.deleting}
          onClose={props.onClose}
          footer={
            <>
              <button type="button" class="btn-secondary" disabled={props.deleting} onClick={props.onClose}>
                取消
              </button>
              <button type="button" class="btn-danger" disabled={props.deleting} onClick={props.onConfirm}>
                {props.deleting ? "删除中…" : "永久删除"}
              </button>
            </>
          }
        >
          <p>
            确定要永久删除会话「<strong>{target().title || "未命名会话"}</strong>」吗？
          </p>
          <p class="row-d">
            删除后将彻底清除该会话的事件、消息、检查点、账本、工作集及不再被引用的文件快照，且无法恢复。只想收起它可以改用“归档”。
          </p>
        </Dialog>
      )}
    </Show>
  );
}
