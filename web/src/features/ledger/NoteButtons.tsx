import { Show } from "solid-js";
import { confirmDialog } from "../../components/ConfirmDialog.tsx";
import { isClosedStatus, type LedgerRecord } from "./ledgerView.ts";

export interface PinControl {
  disabled: boolean;
  toggle: (noteId: string, pinned: boolean) => void;
}

export interface NoteActions {
  disabled?: boolean;
  onUpdateStatus: (noteId: string, status: string) => void;
  onDelete: (noteId: string) => void;
}

export function PinButton(props: { record: LedgerRecord; pin?: PinControl }) {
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

export function NoteActionButtons(props: { record: LedgerRecord; actions?: NoteActions }) {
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
