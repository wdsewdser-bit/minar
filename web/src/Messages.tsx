import {MessageAttachments} from "./AttachmentPicker.tsx";
import { For, Show, createMemo } from "solid-js";
import { Markdown } from "./Markdown.tsx";
import { Thinking } from "./Thinking.tsx";
import { ToolActivity } from "./ToolActivity.tsx";
import { toolEventsForMessage } from "./toolTimeline.ts";
import { explainError, modelMismatch } from "./providerCore.ts";
import { backendNotices } from "./state.tsx";
import { zhOnly } from "./prefs.ts";
import { isFoldOpen, setFoldOpen } from "./uiCore.ts";
import type { LiveBlock, SessionView, TimelineMessage } from "./types.ts";
import { Icon, MoreMenu, type MenuItem } from "./ui.tsx";

const ROLE_LABELS: Record<string, string> = { user: "你", assistant: "助手", system: "系统", tool: "工具" };
export const roleLabel = (role: string | undefined) => ROLE_LABELS[role ?? "assistant"] ?? role ?? "助手";

export interface MessageListProps {
  session: SessionView | null;
  live: LiveBlock[];
  noProvider: boolean;
  waiting: { seconds: number; phase: string | null } | null;
  unsupported: (method: string) => boolean;
  onConfigure: () => void;
  onPin: (messageId: string, pinned: boolean) => void;
  onRevert: (msg: TimelineMessage, turn: number) => void;
  onLoadFull: (msg: TimelineMessage) => void;
  onSkipPrefetch: (sessionId: string, callId: string) => Promise<unknown>;
  onFeedback: (text: string) => void;
}

const NOTABLE_STATUS = new Set(["failed", "uncertain", "partial", "interrupted", "cancelled"]);
/**
 * 只有工具调用、没有正文的中间步骤不单独占一块（工具折叠行已在本轮下方显示）/
 * Tool-call-only steps with no text are not rendered as empty blocks; the turn's tool rows cover them.
 */
export function hasVisibleContent(m: TimelineMessage): boolean {
  return m.role === "user" || !!m.text.trim() || !!m.reasoning || (m.rawThinkingTokens ?? 0) > 0 || !!m.contentDeferred || NOTABLE_STATUS.has(m.status ?? "") || modelMismatch(m.selectedModel, m.actualModel);
}

/** 消息时间线：按 message_id 渲染，流式更新不重建已有节点 / Timeline keyed by message_id. */
export function MessageList(props: MessageListProps) {
  const messages = () => props.session?.messages ?? [];
  const byId = createMemo(() => new Map(messages().map((m) => [m.message_id, m])));
  const ids = createMemo(() => messages().filter(hasVisibleContent).map((m) => m.message_id), [], { equals: (a, b) => a.length === b.length && a.every((v, i) => v === b[i]) });
  const userTurn = createMemo(() => {
    const turns = new Map<string, number>();
    let n = 0;
    for (const m of messages()) if (m.role === "user") turns.set(m.message_id, ++n);
    return turns;
  });
  const pinned = createMemo(() => new Set((props.session?.pinnedItems ?? []).filter((p) => p.target_kind === "message").map((p) => p.target_id)));

  return (
    <>
      <Show when={props.noProvider}>
        <div class="empty-state">
          <Icon name="server" size={22} />
          <p>还没有可用的供应商，暂时无法发起对话。</p>
          <button type="button" class="btn-primary" onClick={props.onConfigure}>去配置供应商</button>
        </div>
      </Show>
      <For each={backendNotices(props.session?.events ?? [])}>
        {(message) => (
          <div class="inline-alert" role="alert">
            <Icon name="alert" size={15} />
            <div>{zhOnly(explainError(message))}<details class="raw"><summary>原始信息</summary><pre>{message}</pre></details></div>
          </div>
        )}
      </For>
      <Show
        when={ids().length > 0 || props.live.length > 0}
        fallback={
          <Show when={!props.noProvider}>
            <div class="empty-state">
              <p class="empty-title">{props.session ? "开始对话" : "未选择会话"}</p>
              <p class="muted">{props.session ? "在下方输入问题后发送。" : "选择一个会话，或直接输入消息自动新建。"}</p>
            </div>
          </Show>
        }
      >
        <For each={ids()}>
          {(id) => (
            <Show when={byId().get(id)}>
              {(msg) => (
                <>
                  <MessageItem
                    msg={msg()}
                    turn={userTurn().get(id)}
                    pinned={pinned().has(id)}
                    running={!!props.session?.activeRunId}
                    unsupported={props.unsupported}
                    onPin={props.onPin}
                    onRevert={props.onRevert}
                    onLoadFull={props.onLoadFull}
                    onFeedback={props.onFeedback}
                  />
                  <Show when={msg().role === "user"}>
                    <ToolActivity
                      events={toolEventsForMessage(props.session?.events ?? [], id)}
                      onSkipPrefetch={(callId) => props.onSkipPrefetch(msg().session_id, callId)}
                    />
                  </Show>
                </>
              )}
            </Show>
          )}
        </For>
        <For each={props.live}>
          {(block) => (
            <article class={`msg msg-${block.role === "user" ? "user" : "assistant"} live`} aria-live="polite" title={`流式块 rev ${block.rev}`}>
              <div class="msg-meta">
                <span class="role">{roleLabel(block.role)}</span>
                <span class="live-tag"><span class="pulse" aria-hidden="true" />正在生成</span>
              </div>
              <Show when={block.reasoning}><Thinking reasoning={block.reasoning} live foldId={`think:${block.message_id}`} /></Show>
              <div class="msg-body"><Markdown text={block.text} /></div>
            </article>
          )}
        </For>
      </Show>
      <Show when={props.waiting}>
        {(w) => (
          <div class="run-status" role="status">
            <span class="spinner" aria-hidden="true" />
            <span>正在思考{w().phase ? ` · ${zhOnly(w().phase!)}` : ""}</span>
            <span class="t">已等待 {w().seconds} 秒</span>
          </div>
        )}
      </Show>
    </>
  );
}

function MessageItem(props: {
  msg: TimelineMessage;
  turn?: number;
  pinned: boolean;
  running: boolean;
  unsupported: (method: string) => boolean;
  onPin: (messageId: string, pinned: boolean) => void;
  onRevert: (msg: TimelineMessage, turn: number) => void;
  onLoadFull: (msg: TimelineMessage) => void;
  onFeedback: (text: string) => void;
}) {
  const m = () => props.msg;
  const isUser = () => m().role === "user";
  const failed = () => m().status === "failed" || m().status === "uncertain";
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(m().text);
      props.onFeedback("已复制到剪贴板");
    } catch {
      props.onFeedback("复制失败：浏览器未授予剪贴板权限");
    }
  };
  const revertReason = () =>
    props.unsupported("session.revert") ? "当前服务不支持回退" : props.running ? "回合运行中，请先停止" : "";
  const pinReason = () => (props.unsupported("pin.toggle") ? "当前服务不支持钉住" : "");
  const actions = (): MenuItem[] => {
    const items: MenuItem[] = [
      { label: "复制", icon: "copy", onSelect: () => void copy() },
      { label: props.pinned ? "取消钉住" : "钉住", icon: "pin", disabled: !!pinReason(), hint: pinReason() || undefined, onSelect: () => props.onPin(m().message_id, !props.pinned) },
    ];
    if (isUser() && props.turn) {
      items.push({ label: "回退到此轮之前…", icon: "undo", disabled: !!revertReason(), hint: revertReason() || undefined, onSelect: () => props.onRevert(m(), props.turn!) });
    }
    return items;
  };

  return (
    <article class={`msg msg-${isUser() ? "user" : "assistant"}${failed() ? " is-failed" : ""}`} data-message-id={m().message_id}>
      <Show when={failed()}>
        <div class="inline-alert" role="alert"><Icon name="alert" size={15} /><div>发送失败：{zhOnly(explainError(m().failureReason ?? ""))}<details class="raw"><summary>原因</summary><pre>{m().failureReason}</pre></details></div></div>
      </Show>
      <Show when={m().status === "partial"}>
        <div class="inline-alert" role="alert"><Icon name="alert" size={15} /><div>已收到回复，但后续步骤失败：{zhOnly(explainError(m().failureReason ?? ""))}<details class="raw"><summary>原因</summary><pre>{m().failureReason}</pre></details></div></div>
      </Show>
      <Show when={m().status === "interrupted" || m().status === "cancelled"}><div class="inline-note">已中断</div></Show>
      <Show when={m().role === "tool"}>
        <details class="fold tool-result" open={isFoldOpen(`msg:${m().message_id}`)} onToggle={(e) => setFoldOpen(`msg:${m().message_id}`, e.currentTarget.open)}>
          <summary><span class="chev" aria-hidden="true" /><span class="k">工具结果</span> <span class="s">{m().text.split(/\r?\n/).find((l) => l.trim()) ?? ""}</span></summary>
          <pre class="fold-body">{m().text}</pre>
        </details>
      </Show>
      <Show
        when={!isUser() && m().role !== "tool"}
        fallback={<Show when={isUser()}><div class="bubble"><span class="sr-only">你：</span><Markdown text={m().text} /><MessageAttachments items={m().attachments} delivery={m().attachmentDelivery}/></div></Show>}
      >
        <div class="msg-meta">
          <span class="role">{roleLabel(m().role)}</span>
          <Show when={m().actualModel}><span class="muted" title="实际响应的模型">{m().actualModel}</span></Show>
          <Show when={props.pinned}><span class="ac-text"><Icon name="pin" size={12} /> 已钉住</span></Show>
        </div>
        <Thinking reasoning={m().reasoning} tokens={m().rawThinkingTokens} backend={m().backend} model={m().actualModel} foldId={`think:${m().message_id}`} />
        <Show when={modelMismatch(m().selectedModel, m().actualModel)}>
          <div class="inline-alert" role="alert"><Icon name="alert" size={15} /><div>所选模型与实际模型不一致：{m().selectedModel} → {m().actualModel}</div></div>
        </Show>
        <div class="msg-body"><Markdown text={m().text} /></div>
      </Show>
      <Show when={m().contentDeferred}>
        <button type="button" class="btn-link" onClick={() => props.onLoadFull(m())}>加载完整正文</button>
      </Show>
      <div class="msg-actions" hidden={m().role === "tool"}>
        <div class="hover-ops" role="toolbar" aria-label="消息操作">
          <For each={actions()}>
            {(a) => (
              <button type="button" class="op" disabled={a.disabled} title={a.hint ?? a.label} onClick={a.onSelect}>
                <Icon name={a.icon!} size={14} /><span>{a.label.replace("…", "")}</span>
              </button>
            )}
          </For>
        </div>
        <MoreMenu ariaLabel="消息操作" triggerClass="icon-btn more-btn touch-ops" placement={isUser() ? "bottom-end" : "bottom-start"} items={actions()} />
      </div>
    </article>
  );
}
