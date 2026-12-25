import { Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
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
    return `${formatCountdown(perm.expires_at_ms - props.nowMs)} 后过期`;
  };
  return (
    <Show when={props.items[0]}>
      {(perm) => (
        <div
          class="approvals"
          role="group"
          tabindex={-1}
          aria-label={`${props.items.length} 项等你批准`}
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
            需要你批准{permissionActionLabel(perm().action)}：{perm().resources.join(", ")}
          </p>
          <div class="approval">
            <div class="approval-head">
              <Icon name="shield" size={15} />
              <strong>需要你批准</strong>
              <span class="approval-kind" title={`${perm().action} · 请求 ${perm().permission_id}`}>
                {permissionActionLabel(perm().action)}
              </span>
              <span class="spacer" />
              <Show when={expiresIn(perm())}>
                <span class="approval-timer">{expiresIn(perm())}</span>
              </Show>
              <Show when={props.items.length > 1}>
                <span class="approval-count" title={`还有 ${props.items.length - 1} 项排在后面`}>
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
                允许一次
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
                  title="本会话里同类操作不再询问"
                  onClick={() => props.onReply(perm().permission_id, "always")}
                >
                  {perm().suggested_rule ? `总是允许${permissionActionLabel(perm().action)}` : "本会话总是允许"}
                </button>
              </Show>
              <button
                type="button"
                class="btn-danger-ghost btn-sm"
                disabled={busy(perm())}
                onClick={() => props.onReply(perm().permission_id, "reject")}
              >
                拒绝
              </button>
            </div>
          </div>
        </div>
      )}
    </Show>
  );
}
