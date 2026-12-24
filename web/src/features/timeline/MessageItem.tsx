import { createSignal, Index, Show } from "solid-js";
import { ErrorNote } from "../../components/ErrorNote.tsx";
import { Fold } from "../../components/Fold.tsx";
import { Markdown } from "../../components/Markdown.tsx";
import { Icon, type MenuItem, MoreMenu } from "../../components/ui.tsx";
import { copyText } from "../../lib/clipboard.ts";
import { roleLabel } from "../../lib/labels.ts";
import { showTimePref } from "../../lib/prefs.ts";
import type { TimelineMessage, TurnUsageSummary } from "../../types.ts";
import { MessageAttachments } from "../attachments/AttachmentPicker.tsx";
import { modelMismatch } from "../providers/providerStatus.ts";
import { copyMessageText } from "./copyMessage.ts";
import type { MessageListProps } from "./MessageList.tsx";
import { MessageTime } from "./MessageTime.tsx";
import { squashInfo, squashLabel } from "./squash.ts";
import { Thinking, thinkingFoldId } from "./Thinking.tsx";
import { TurnUsageLine } from "./TurnUsageLine.tsx";
import { INPUT_WITHDRAWN_LABEL, type InputWithdrawal } from "./withdrawInput.ts";

export function MessageItem(props: {
  footer?: boolean;
  msg: TimelineMessage;
  thinkingScroll: Map<string, number>;
  turn?: number;
  deliveryLabel?: string;
  cancelInputId?: string;
  onCancelInput?: MessageListProps["onCancelInput"];
  onRestoreWithdrawn?: MessageListProps["onRestoreWithdrawn"];
  onRestoreFailed?: MessageListProps["onRestoreFailed"];
  pinned: boolean;
  running: boolean;
  turnUsage?: TurnUsageSummary;
  turnQuota?: string[];
  onShowReceipt?: () => void;
  unsupported: (method: string) => boolean;
  onPin: (messageId: string, pinned: boolean) => void;
  onFork?: (msg: TimelineMessage) => void;
  onRevert: (msg: TimelineMessage, turn: number) => void;
  onLoadFull: (msg: TimelineMessage) => Promise<unknown> | void;
  onLoadReasoning?: (msg: TimelineMessage) => Promise<{ ok: boolean }>;
  onFeedback: (text: string) => void;
}) {
  const m = () => props.msg;
  const isUser = () => m().role === "user";
  const [withdrawal, setWithdrawal] = createSignal<InputWithdrawal | "busy">();
  const withdraw = async () => {
    const cancel = props.onCancelInput,
      inputId = props.cancelInputId;
    if (
      !cancel ||
      !inputId ||
      withdrawal() === "busy" ||
      withdrawal() === "cancelled" ||
      withdrawal() === "not_pending"
    )
      return;
    setWithdrawal("busy");
    setWithdrawal(await cancel(m().session_id, inputId));
  };
  const deliveryText = () => {
    if (props.deliveryLabel === INPUT_WITHDRAWN_LABEL || withdrawal() === "cancelled") return INPUT_WITHDRAWN_LABEL;
    if (withdrawal() === "not_pending") return "已开始准备或不在待发队列，未撤回";
    if (withdrawal() === "unconfirmed") return "撤回未确认，请查看此条消息的投递状态";
    return props.deliveryLabel;
  };
  const failed = () => m().status === "failed" || m().status === "uncertain";
  const copy = async () => {
    if (m().contentDeferred) props.onFeedback("正在读取完整正文…");
    props.onFeedback(
      await copyMessageText({
        deferred: () => !!m().contentDeferred,
        text: () => m().text,
        loadFull: () => props.onLoadFull(m()),
        write: copyText,
      }),
    );
  };
  const revertReason = () =>
    props.unsupported("session.revert") ? "当前服务不支持回退" : props.running ? "回合运行中，请先停止" : "";
  const actions = (): MenuItem[] => {
    const items: MenuItem[] = [{ label: "复制", icon: "copy", onSelect: () => void copy() }];
    if (!props.unsupported("pin.toggle")) {
      items.push({
        label: props.pinned ? "取消钉住" : "钉住",
        icon: "pin",
        onSelect: () => props.onPin(m().message_id, !props.pinned),
      });
    }
    if (props.onFork && !props.unsupported("session.fork")) {
      items.push({ label: "从此节点 Fork 分支", icon: "fork", onSelect: () => props.onFork?.(m()) });
    }
    if (isUser() && props.turn) {
      items.push({
        label: "回退到此轮之前…",
        icon: "undo",
        disabled: !!revertReason(),
        hint: revertReason() || undefined,
        onSelect: () => props.onRevert(m(), props.turn!),
      });
    }
    return items;
  };

  return (
    <article
      class={`msg msg-${isUser() ? "user" : "assistant"}${failed() ? " is-failed" : ""}${props.footer ? " msg-footer" : ""}`}
      data-message-id={m().message_id}
    >
      <Show when={failed()}>
        <ErrorNote
          lead={m().status === "uncertain" ? "执行结果未确认，请先核对记录，勿重复发送。" : "本轮失败："}
          message={m().failureReason ?? ""}
          label="原因"
        >
          <Show
            when={
              props.onRestoreFailed &&
              !props.running &&
              m().status === "failed" &&
              isUser() &&
              !m().contentDeferred &&
              !m().attachments?.length &&
              m().text.trim()
            }
          >
            <button type="button" class="btn-link" onClick={() => props.onRestoreFailed?.(m())}>
              恢复到草稿后重试（不自动发送）
            </button>
          </Show>
        </ErrorNote>
      </Show>
      <Show when={m().status === "partial"}>
        <ErrorNote lead="已收到回复，但后续步骤失败：" message={m().failureReason ?? ""} label="原因" />
      </Show>
      <Show when={m().failureReason !== "quota_paused" && (m().status === "interrupted" || m().status === "cancelled")}>
        <div class="inline-note">已中断</div>
      </Show>
      <Show when={isUser() && deliveryText()}>
        <div class="inline-note queue-cancel-row">
          <span role="status">{deliveryText()}</span>
          <Show
            when={
              props.cancelInputId &&
              props.onCancelInput &&
              withdrawal() !== "cancelled" &&
              withdrawal() !== "not_pending"
            }
          >
            <button
              type="button"
              class="btn-link queue-cancel-button"
              disabled={withdrawal() === "busy"}
              onClick={() => void withdraw()}
            >
              {withdrawal() === "busy" ? "正在撤回…" : "撤回待发消息"}
            </button>
          </Show>
          {/* Only the device that just received the exact cancellation ACK can
              offer this shortcut; durable replay alone never populates a draft. */}
          <Show when={withdrawal() === "cancelled"}>
            <Show when={props.onRestoreWithdrawn && !m().contentDeferred}>
              <button
                type="button"
                class="btn-link queue-cancel-button"
                onClick={() => props.onRestoreWithdrawn?.(m())}
              >
                恢复到草稿
              </button>
            </Show>
            <button type="button" class="btn-link queue-cancel-button" onClick={() => void copy()}>
              复制原文
            </button>
          </Show>
        </div>
      </Show>
      <Show when={m().role === "tool"}>
        <Fold
          class="fold act tool-result"
          id={`msg:${m().message_id}`}
          summary={
            <>
              <span class="act-dot is-done" aria-hidden="true" />
              <span class="chev" aria-hidden="true" />
              <span class="k">工具结果</span>{" "}
              <span class="s">
                {m()
                  .text.split(/\r?\n/)
                  .find((l) => l.trim()) ?? ""}
              </span>
            </>
          }
        >
          <pre class="fold-body">{m().text}</pre>
        </Fold>
      </Show>
      <Show
        when={!isUser() && m().role !== "tool"}
        fallback={
          <Show when={isUser()}>
            <div class="bubble">
              <span class="sr-only">你：</span>
              <Markdown text={m().text} />
              <MessageAttachments items={m().attachments} delivery={m().attachmentDelivery} />
            </div>
            <MessageTime at={m().at_ms} />
          </Show>
        }
      >
        <Show
          when={!props.footer}
          fallback={
            <Show when={!m().reasoning}>
              <Thinking
                tokens={m().rawThinkingTokens}
                backend={m().backend}
                model={m().actualModel}
                status={m().thinkingStatus ?? "unknown"}
              />
            </Show>
          }
        >
          <div class="msg-meta">
            <span class="role" classList={{ "sr-only": (m().role ?? "assistant") === "assistant" }}>
              {roleLabel(m().role)}
            </span>
            <Show when={m().actualModel}>
              <span class="muted" title="实际响应的模型">
                {m().actualModel}
              </span>
            </Show>
            <MessageTime at={m().at_ms} />
            <Show when={props.pinned}>
              <span class="ac-text">
                <Icon name="pin" size={12} /> 已钉住
              </span>
            </Show>
          </div>
          <Thinking
            reasoning={m().reasoning}
            deferred={m().reasoningDeferred}
            onLoadFull={props.onLoadReasoning ? () => props.onLoadReasoning!(m()) : undefined}
            tokens={m().rawThinkingTokens}
            backend={m().backend}
            model={m().actualModel}
            status={m().thinkingStatus}
            foldId={thinkingFoldId(m().message_id)}
            scrollPositions={props.thinkingScroll}
          />
        </Show>
        <Show when={modelMismatch(m().selectedModel, m().actualModel)}>
          <div class="inline-alert" role="alert">
            <Icon name="alert" size={15} />
            <div>
              所选模型与实际模型不一致：{m().selectedModel} → {m().actualModel}
            </div>
          </div>
        </Show>
        <Show when={!props.footer}>
          <Show
            when={squashInfo(m())}
            fallback={
              <div class="msg-body">
                <Markdown text={m().text} />
              </div>
            }
          >
            {(info) => (
              <Fold
                class="fold act squash-summary"
                id={`msg:${m().message_id}`}
                summary={
                  <>
                    <span class="act-dot is-done" aria-hidden="true" />
                    <span class="chev" aria-hidden="true" />
                    <span class="k">{squashLabel(info())}</span>
                  </>
                }
              >
                <pre class="fold-body">{m().text}</pre>
              </Fold>
            )}
          </Show>
        </Show>
      </Show>
      <Show when={m().contentDeferred}>
        <button type="button" class="btn-link" onClick={() => void props.onLoadFull(m())}>
          加载完整正文
        </button>
      </Show>
      <Show when={props.turnUsage || props.turnQuota || props.onShowReceipt}>
        <TurnUsageLine usage={props.turnUsage} quota={props.turnQuota} onShowReceipt={props.onShowReceipt} />
      </Show>
      <div class="msg-actions" hidden={m().role === "tool"}>
        <Show when={props.footer && (m().actualModel || props.pinned || (showTimePref() && m().at_ms))}>
          <span class="msg-foot-meta">
            <Show when={m().actualModel}>
              <span title="实际响应的模型">{m().actualModel}</span>
            </Show>
            <MessageTime at={m().at_ms} />
            <Show when={props.pinned}>
              <span class="ac-text">
                <Icon name="pin" size={12} /> 已钉住
              </span>
            </Show>
          </span>
        </Show>
        <div class="hover-ops" role="toolbar" aria-label="消息操作">
          {/* actions() 每次重算都是新对象；按位置复用按钮，流式输出时不再整排重建 / Reuse buttons by position so streaming does not rebuild them. */}
          <Index each={actions()}>
            {(a) => (
              <button
                type="button"
                class="op"
                disabled={a().disabled}
                title={a().hint ?? a().label}
                onClick={() => a().onSelect?.()}
              >
                <Icon name={a().icon!} size={14} />
                <span>{a().label.replace("…", "")}</span>
              </button>
            )}
          </Index>
        </div>
        <MoreMenu
          ariaLabel="消息操作"
          triggerClass="icon-btn more-btn touch-ops"
          placement={isUser() ? "bottom-end" : "bottom-start"}
          items={actions()}
        />
      </div>
    </article>
  );
}
