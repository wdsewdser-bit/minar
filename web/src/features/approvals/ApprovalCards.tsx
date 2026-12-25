import { Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { count, t } from "../../i18n/translate.ts";
import { formatCountdown } from "../../lib/format/time.ts";
import type { PendingPermission, PermissionDecision, PermissionRule } from "../../types.ts";
import { permissionActionLabel, ruleLabel } from "./approvals.ts";

/**
 * Approval card on the upper edge of the composer, one at a time; the next follows when it is answered. It
 * never takes the focus, so Enter approves nothing for someone who is typing. With the focus on the card
 * itself Enter allows once and Escape rejects.
 */
export function ApprovalCards(props: {
  items: PendingPermission[];
  submitting: Record<string, boolean>;
  unsupported: boolean;
  nowMs?: number;
  /** Only a managing device may set lasting rules. */
  canManage: boolean;
  onReply: (id: string, decision: PermissionDecision, rule?: PermissionRule) => void;
}) {
  const busy = (perm: PendingPermission) => props.unsupported || !!props.submitting[perm.permission_id];
  const expiresIn = (perm: PendingPermission) => {
    if (!props.nowMs || !perm.expires_at_ms) return "";
    return t("expires in {time}", { time: formatCountdown(perm.expires_at_ms - props.nowMs) });
  };
  return (
    <Show when={props.items[0]}>
      {(perm) => (
        <div
          class="approvals"
          role="group"
          tabindex={-1}
          aria-label={count(
            props.items.length,
            "{n} request waits for your approval",
            "{n} requests wait for your approval",
          )}
          onKeyDown={(e) => {
            // A held key counts once, or it would answer the queued cards too.
            if (e.repeat && (e.key === "Enter" || e.key === "Escape")) {
              e.preventDefault();
              e.stopPropagation();
              return;
            }
            if (e.target !== e.currentTarget || busy(perm()) || e.isComposing) return;
            if (e.key === "Enter") {
              e.preventDefault();
              props.onReply(perm().permission_id, "once");
            }
            if (e.key === "Escape") {
              e.preventDefault();
              e.stopPropagation();
              props.onReply(perm().permission_id, "reject");
            }
          }}
        >
          {/* Read out once per request; the card around it changes with every second of its deadline. */}
          <p class="sr-only" role="alert">
            {t("Your approval is needed. {action}: {resources}", {
              action: permissionActionLabel(perm().action),
              resources: perm().resources.join(", "),
            })}
          </p>
          <div class="approval">
            <div class="approval-head">
              <Icon name="shield" size={15} />
              <strong>{t("Your approval is needed")}</strong>
              <span
                class="approval-kind"
                title={t("{action} · request {id}", { action: perm().action, id: perm().permission_id })}
              >
                {permissionActionLabel(perm().action)}
              </span>
              <span class="spacer" />
              <Show when={expiresIn(perm())}>
                <span class="approval-timer">{expiresIn(perm())}</span>
              </Show>
              <Show when={props.items.length > 1}>
                <span
                  class="approval-count"
                  title={count(props.items.length - 1, "{n} more request waits", "{n} more requests wait")}
                >
                  1 / {props.items.length}
                </span>
              </Show>
            </div>
            <Show
              when={perm().resources.length > 0 && perm().resources.join(", ").trim() !== (perm().preview ?? "").trim()}
            >
              <div class="approval-what mono wrap">{perm().resources.join(", ")}</div>
            </Show>
            <Show when={perm().preview}>
              <pre class="approval-preview">{perm().preview}</pre>
            </Show>
            <div class="approval-actions">
              <button
                type="button"
                class="btn-primary btn-sm"
                disabled={busy(perm())}
                onClick={() => props.onReply(perm().permission_id, "once")}
              >
                {t("Allow once")}
              </button>
              <Show when={props.canManage}>
                <Show when={perm().suggested_rule}>
                  {(rule) => (
                    <button
                      type="button"
                      class="btn-secondary btn-sm approval-rule"
                      disabled={busy(perm())}
                      title={ruleLabel(rule(), perm().action).title}
                      onClick={() => props.onReply(perm().permission_id, "always", rule())}
                    >
                      <span>{ruleLabel(rule(), perm().action).text}</span>
                    </button>
                  )}
                </Show>
                <button
                  type="button"
                  class="btn-secondary btn-sm"
                  disabled={busy(perm())}
                  title={t("Actions of this kind are not asked about again in this session")}
                  onClick={() => props.onReply(perm().permission_id, "always")}
                >
                  {perm().suggested_rule
                    ? t("Always allow: {action}", { action: permissionActionLabel(perm().action) })
                    : t("Always allow in this session")}
                </button>
              </Show>
              <button
                type="button"
                class="btn-danger-ghost btn-sm"
                disabled={busy(perm())}
                onClick={() => props.onReply(perm().permission_id, "reject")}
              >
                {t("Reject")}
              </button>
            </div>
          </div>
        </div>
      )}
    </Show>
  );
}
