import { createEffect, type JSX, onCleanup, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { pasteHandling } from "../attachments/attachments.ts";
import { DeliveryToggle } from "./DeliveryToggle.tsx";

/**
 * 输入框：Enter 发送（输入法组字中不发送）；上沿只可能有审批卡；底栏左侧附件、权限、运行中的排队 | 插话，
 * 右侧 Ultra、模型·思考、停止与发送。上下文用量、额度和运行状态在输入框下面的状态行。/
 * Composer: only an approval card may sit on top; the bar holds attachments, policy, queue|steer, Ultra, model, stop and send.
 */
export function Composer(props: {
  /** 贴在输入框上沿的审批卡 / Approval card docked on top. */
  approval?: JSX.Element;
  attachments?: JSX.Element;
  attachButton?: JSX.Element;
  hasAttachments?: boolean;
  attachmentsReady?: boolean;
  onFiles?: (files: File[]) => void;
  text: string;
  onText: (v: string) => void;
  onCompositionChange?: (composing: boolean) => void;
  onSubmit: (e: Event) => void;
  onFocus: () => void;
  onBlur?: () => void;
  sending?: boolean;
  retrySend?: boolean;
  disconnected?: boolean;
  onBlockedSend?: (reason: "sending" | "disconnected" | "unsupported" | "route") => void;
  routeChecking?: boolean;
  sendUnsupported: boolean;
  running: boolean;
  delivery: "queue" | "steer";
  onDelivery: (v: "queue" | "steer") => void;
  stopping: boolean;
  stopUnsupported: boolean;
  onStop: () => void;
  ultra?: {
    enabled: boolean;
    disabled: boolean;
    onToggle: () => void;
  };
  left?: JSX.Element;
  right?: JSX.Element;
}) {
  // 拖放由整个窗口接收（App 里的整窗拖放），表单不再单独处理，免得加两次 / Drops are handled window-wide in App.
  let area: HTMLTextAreaElement | undefined;
  let form: HTMLFormElement | undefined;
  onCleanup(() => props.onCompositionChange?.(false));
  const grow = () => {
    if (!area) return;
    area.style.height = "auto";
    area.style.height = `${Math.min(area.scrollHeight, 240)}px`;
  };
  createEffect(() => {
    props.text;
    queueMicrotask(grow);
  });
  const onKey = (e: KeyboardEvent) => {
    if (e.key !== "Enter" || e.shiftKey || e.isComposing || (e as KeyboardEvent & { keyCode?: number }).keyCode === 229)
      return;
    if (typeof matchMedia === "function" && matchMedia("(pointer: coarse)").matches) return;
    e.preventDefault();
    if (props.sending) {
      props.onBlockedSend?.("sending");
      return;
    }
    if (props.sendUnsupported) {
      props.onBlockedSend?.(props.disconnected ? "disconnected" : "unsupported");
      return;
    }
    if (props.routeChecking) {
      props.onBlockedSend?.("route");
      return;
    }
    form?.requestSubmit();
  };
  const coarse = typeof matchMedia === "function" && matchMedia("(pointer: coarse)").matches;
  const sendLabel = () => (props.sending ? "发送中" : props.retrySend ? "重试确认上一条" : "发送");
  const stopTitle = () =>
    props.stopUnsupported ? "当前服务不支持停止" : props.running ? "停止当前回合" : "当前没有运行中的回合";
  return (
    <form ref={form} class="composer" onSubmit={props.onSubmit}>
      {props.approval}
      {props.attachments}
      <textarea
        ref={area}
        rows={1}
        aria-label="消息输入框"
        placeholder={
          props.running
            ? props.delivery === "steer"
              ? coarse
                ? "插话：打断当前输出立即送达"
                : "回合运行中，发送的消息会打断当前输出并立即送达"
              : coarse
                ? "排队：当前工具结束后送达"
                : "回合运行中，发送的消息会在当前工具结束后送达"
            : coarse
              ? "输入消息"
              : "输入消息，Enter 发送，Shift+Enter 换行"
        }
        value={props.text}
        onInput={(e) => {
          props.onText(e.currentTarget.value);
          grow();
        }}
        onCompositionStart={() => props.onCompositionChange?.(true)}
        onCompositionEnd={() => props.onCompositionChange?.(false)}
        onFocus={props.onFocus}
        onBlur={props.onBlur}
        onKeyDown={onKey}
        onPaste={(e) => {
          const files = Array.from(e.clipboardData?.files ?? []);
          const plan = pasteHandling(files.length, e.clipboardData?.getData("text/plain") ?? "");
          if (plan.attach) {
            if (!plan.keepDefault) e.preventDefault();
            props.onFiles?.(files);
          }
        }}
      />
      <div class={`composer-bar${props.running || props.stopping ? " has-stop" : ""}`}>
        <div class="bar-left">
          {props.attachButton}
          {props.left}
          <Show when={props.running}>
            <DeliveryToggle value={props.delivery} onChange={props.onDelivery} />
          </Show>
        </div>
        <div class="composer-actions">
          <Show when={props.ultra}>
            {(ultra) => (
              <div class="ultra-controls">
                <button
                  type="button"
                  class="ultra-toggle"
                  aria-pressed={ultra().enabled}
                  title="不计成本打磨：并发子代理审查，直到收敛"
                  disabled={ultra().disabled}
                  onClick={() => ultra().onToggle()}
                >
                  <Show when={ultra().enabled}>
                    <span class="ultra-mark" aria-hidden="true" />
                  </Show>
                  Ultra
                </button>
              </div>
            )}
          </Show>
          {props.right}
          <div class="composer-go">
            <Show when={props.running || props.stopping}>
              <button
                type="button"
                class="stop-btn active"
                disabled={props.disconnected || props.stopping || !props.running || props.stopUnsupported}
                aria-label={props.stopping ? "正在停止" : "停止"}
                title={props.disconnected ? "连接已断开，等待重新连接" : stopTitle()}
                onClick={props.onStop}
              >
                <Icon name="stop" size={14} />
                <span class="stop-text">
                  {props.stopping ? "正在停止…" : props.stopUnsupported ? "停止不可用" : "停止"}
                </span>
              </button>
            </Show>
            <button
              type="submit"
              class={`send-btn${props.sending ? " is-sending" : ""}`}
              aria-label={sendLabel()}
              title={
                props.disconnected
                  ? "连接已断开，等待重新连接"
                  : props.sendUnsupported
                    ? "当前服务不支持发送"
                    : props.routeChecking
                      ? "正在检查当前模型"
                      : sendLabel()
              }
              disabled={
                props.sending ||
                props.sendUnsupported ||
                props.routeChecking ||
                (!props.retrySend &&
                  ((!props.text.trim() && !props.hasAttachments) || props.attachmentsReady === false))
              }
            >
              <Show
                when={props.sending}
                fallback={props.retrySend ? <span class="send-text">重试确认</span> : <Icon name="send" size={16} />}
              >
                <span class="spinner sm" aria-hidden="true" />
                <span class="send-text">发送中</span>
              </Show>
            </button>
          </div>
        </div>
      </div>
    </form>
  );
}
