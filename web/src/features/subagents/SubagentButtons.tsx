import { Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { t } from "../../i18n/translate.ts";

/**
 * Top-bar entry; the badge counts running children only and hides at zero so it always matches the list's
 * "running" group.
 */
export function SubagentButtons(props: { running: number; total: number; active?: boolean; onOpen: () => void }) {
  const label = () => t("Subagents: {running} running, {total} in all", { running: props.running, total: props.total });
  return (
    <>
      <button
        type="button"
        class={`ledger-btn desktop-only${props.active ? " on" : ""}`}
        aria-pressed={props.active === true}
        aria-label={label()}
        title={label()}
        onClick={() => props.onOpen()}
      >
        <Icon name="agents" />
        <span>{t("Subagents")}</span>
        <Show when={props.running > 0}>
          <span class="count">{props.running}</span>
        </Show>
      </button>
      <button
        type="button"
        class="ledger-btn mobile-only subagent-mobile-btn"
        aria-label={label()}
        title={label()}
        onClick={() => props.onOpen()}
      >
        <Icon name="agents" size={17} />
        <Show when={props.running > 0}>
          <span class="subagent-pill">{props.running}</span>
        </Show>
      </button>
    </>
  );
}
