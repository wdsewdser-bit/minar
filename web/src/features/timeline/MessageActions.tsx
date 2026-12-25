import { Index, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { type MenuItem, MoreMenu } from "../../components/MoreMenu.tsx";
import { showTimePref } from "../../lib/prefs.ts";
import type { TimelineMessage } from "../../types.ts";
import type { MessageCommands } from "./commands.ts";
import { MessageTime } from "./MessageTime.tsx";

export function PinnedMark() {
  return (
    <span class="ac-text">
      <Icon name="pin" size={12} /> 已钉住
    </span>
  );
}

/** What can be done with a message: a row of buttons on hover, a menu on touch. */
export function MessageActions(props: {
  msg: TimelineMessage;
  commands: MessageCommands;
  footer?: boolean;
  turn?: number;
  pinned: boolean;
  running: boolean;
  onCopy: () => void;
}) {
  const m = () => props.msg;
  const isUser = () => m().role === "user";
  const revertReason = () =>
    props.commands.unsupported("session.revert")
      ? "当前服务不支持回退"
      : props.running
        ? "回合运行中，请先停止"
        : undefined;
  const actions = (): MenuItem[] => {
    const { commands, pinned, turn } = props;
    const items: MenuItem[] = [{ label: "复制", icon: "copy", onSelect: props.onCopy }];
    if (!commands.unsupported("pin.toggle")) {
      items.push({
        label: pinned ? "取消钉住" : "钉住",
        icon: "pin",
        onSelect: () => commands.onPin(m().message_id, !pinned),
      });
    }
    if (commands.onFork && !commands.unsupported("session.fork")) {
      items.push({ label: "从此节点 Fork 分支", icon: "fork", onSelect: () => commands.onFork?.(m()) });
    }
    if (isUser() && turn) {
      items.push({
        label: "回退到此轮之前…",
        icon: "undo",
        disabled: !!revertReason(),
        hint: revertReason(),
        onSelect: () => commands.onRevert(m(), turn),
      });
    }
    return items;
  };
  return (
    <div class="msg-actions" hidden={m().role === "tool"}>
      <Show when={props.footer && (m().actualModel || props.pinned || (showTimePref() && m().at_ms))}>
        <span class="msg-foot-meta">
          <Show when={m().actualModel}>
            <span title="实际响应的模型">{m().actualModel}</span>
          </Show>
          <MessageTime at={m().at_ms} />
          <Show when={props.pinned}>
            <PinnedMark />
          </Show>
        </span>
      </Show>
      <div class="hover-ops" role="toolbar" aria-label="消息操作">
        {/* actions() builds new objects each time; reusing the buttons by position keeps the row while text streams in. */}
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
      <Show when={isUser()}>
        <MessageTime at={m().at_ms} />
      </Show>
      <MoreMenu
        ariaLabel="消息操作"
        triggerClass="icon-btn more-btn touch-ops"
        placement={isUser() ? "bottom-end" : "bottom-start"}
        items={actions()}
      />
    </div>
  );
}
