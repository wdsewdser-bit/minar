import { For, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import type { RevertMode } from "../../types.ts";
import type { Revert } from "./createRevert.ts";
import { RevertPreviewPanel } from "./RevertPreviewPanel.tsx";

const MODES: Array<[mode: RevertMode, label: string, text: string]> = [
  ["context_only", "仅上下文", "撤回这条消息之后的对话上下文，不修改文件。发送下一条消息前可撤销。"],
  ["files_only", "仅文件", "把文件恢复到这一轮之前的检查点，对话上下文不变。"],
  ["both", "上下文和文件", "同时回退对话上下文和文件。"],
];

/** Asks what to take back and shows the server's plan. The dialog is the confirmation, there is no second question. */
export function RevertDialog(props: { revert: Revert }) {
  return (
    <Show when={props.revert.target()}>
      {(target) => (
        <Dialog
          title={`回退到第 ${target().turn} 轮之前`}
          wide
          busy={props.revert.reverting()}
          onClose={props.revert.close}
          footer={<RevertButtons revert={props.revert} />}
        >
          <p class="row-d">目标：撤销这条消息及之后的回合。</p>
          <blockquote class="quote">
            {target().text.length > 160 ? target().text.slice(0, 160) + "…" : target().text}
          </blockquote>
          <Show when={props.revert.reviewed()} keyed>
            {(review) => <RevertPreviewPanel plan={review.plan} stale={props.revert.outdated()} />}
          </Show>
          <Show when={props.revert.problem()}>
            <p class="inline-alert" role="alert">
              {props.revert.problem()}
            </p>
          </Show>
          <Show when={props.revert.running()}>
            <p class="inline-alert">回合运行中，请先停止再回退。</p>
          </Show>
          <Show when={!props.revert.supported()}>
            <p class="inline-alert">当前服务不支持回退。</p>
          </Show>
          <Show when={!props.revert.allowed("both")}>
            <p class="inline-alert">
              当前配对设备没有文件恢复（exec）权限，只能回退上下文。文件恢复需在电脑本机用管理员登录。
            </p>
          </Show>
          <ModeChoice revert={props.revert} />
        </Dialog>
      )}
    </Show>
  );
}

function RevertButtons(props: { revert: Revert }) {
  return (
    <>
      <button type="button" class="btn-secondary" disabled={props.revert.reverting()} onClick={props.revert.close}>
        取消
      </button>
      <Show when={props.revert.previewSupported()}>
        <button
          type="button"
          class="btn-secondary"
          disabled={!props.revert.canPreview()}
          onClick={() => void props.revert.preview()}
        >
          {props.revert.reading() ? "预览中…" : props.revert.reviewed() ? "重新预览" : "预览影响"}
        </button>
      </Show>
      <button
        type="button"
        class="btn-danger"
        disabled={!props.revert.canConfirm()}
        onClick={() => void props.revert.confirm()}
      >
        {props.revert.reverting() ? "回退中…" : "确认回退"}
      </button>
    </>
  );
}

function ModeChoice(props: { revert: Revert }) {
  return (
    <div class="choice-list" role="radiogroup" aria-label="回退方式">
      <For each={MODES}>
        {([mode, label, text]) => {
          const blocked = () => !props.revert.allowed(mode);
          const chosen = () => props.revert.mode() === mode;
          return (
            <label class={`choice${chosen() ? " on" : ""}${blocked() ? " disabled" : ""}`}>
              <input
                type="radio"
                name="revert-mode"
                value={mode}
                checked={chosen()}
                disabled={blocked()}
                onChange={() => props.revert.choose(mode)}
              />
              <span>
                <b>{label}</b>
                <small>{blocked() ? "需要文件恢复权限" : text}</small>
              </span>
            </label>
          );
        }}
      </For>
    </div>
  );
}
