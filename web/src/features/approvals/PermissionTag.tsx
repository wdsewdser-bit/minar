import { For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { Popover } from "../../components/Popover.tsx";
import { t } from "../../i18n/translate.ts";
import { POLICY_OPTIONS, policyLabel } from "./approvals.ts";

/** Permission tag at the composer's bottom-left. */
export function PermissionTag(props: { policyId?: string; disabled?: boolean; onPolicy: (id: string) => void }) {
  const id = () => props.policyId ?? "default";
  return (
    <Popover
      role="menu"
      ariaLabel={t("Permission mode")}
      value={policyLabel(id())}
      title={POLICY_OPTIONS.find((p) => p[0] === id())?.[2]}
      triggerClass={`perm-tag${id() === "auto_approve" ? " danger" : ""}`}
      placement="top-start"
      width={260}
      disabled={props.disabled}
      label={
        <>
          <Icon name={id() === "default" ? "shield" : "lock"} size={13} />
          <span>{policyLabel(id())}</span>
          <Icon name="down" size={11} class="select-caret" />
        </>
      }
    >
      {(close) => (
        <div class="menu" role="menu" aria-label={t("Permission mode")}>
          <For each={POLICY_OPTIONS}>
            {([pid, label, desc]) => (
              <button
                type="button"
                role="menuitemradio"
                aria-checked={pid === id()}
                class={`menu-item perm-item${pid === id() ? " on" : ""}${pid === "auto_approve" ? " danger" : ""}`}
                onClick={() => {
                  close();
                  if (pid !== id()) props.onPolicy(pid);
                }}
              >
                <span class="perm-text">
                  <b>{label}</b>
                  <small>{desc}</small>
                </span>
                <Show when={pid === id()}>
                  <Icon name="check" size={14} class="select-check" />
                </Show>
              </button>
            )}
          </For>
        </div>
      )}
    </Popover>
  );
}
