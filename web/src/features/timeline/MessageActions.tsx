import { Index, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { type MenuItem, MoreMenu } from "../../components/MoreMenu.tsx";
import { rich, t } from "../../i18n/translate.ts";
import { showTimePref } from "../../lib/prefs.ts";
import type { TimelineMessage } from "../../types.ts";
import type { MessageCommands } from "./commands.ts";
import { MessageTime } from "./MessageTime.tsx";

export function PinnedMark() {
  return <span class="ac-text">{rich("{icon} Pinned", { icon: <Icon name="pin" size={12} /> })}</span>;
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
      ? t("This server cannot go back")
      : props.running
        ? t("A turn is running. Stop it first")
        : undefined;
  const actions = (): MenuItem[] => {
    const { commands, pinned, turn } = props;
    const items: MenuItem[] = [{ label: t("Copy"), icon: "copy", onSelect: props.onCopy }];
    if (!commands.unsupported("pin.toggle")) {
      items.push({
        label: pinned ? t("Unpin") : t("Pin"),
        icon: "pin",
        onSelect: () => commands.onPin(m().message_id, !pinned),
      });
    }
    if (commands.onFork && !commands.unsupported("session.fork")) {
      items.push({ label: t("Fork from this point"), icon: "fork", onSelect: () => commands.onFork?.(m()) });
    }
    if (isUser() && turn) {
      items.push({
        label: t("Go back to before this turn…"),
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
            <span title={t("Model that answered")}>{m().actualModel}</span>
          </Show>
          <MessageTime at={m().at_ms} />
          <Show when={props.pinned}>
            <PinnedMark />
          </Show>
        </span>
      </Show>
      <div class="hover-ops" role="toolbar" aria-label={t("Message actions")}>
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
        ariaLabel={t("Message actions")}
        triggerClass="icon-btn more-btn touch-ops"
        placement={isUser() ? "bottom-end" : "bottom-start"}
        items={actions()}
      />
    </div>
  );
}
