import { Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { t } from "../../i18n/translate.ts";
import { ledgerStatusLabel } from "./ledgerGroups.ts";
import type { LedgerRecord } from "./ledgerView.ts";

export function StatusChip(props: { status?: string }) {
  return (
    <Show when={props.status}>
      {(status) => <span class={"cs-chip st-" + status()}>{ledgerStatusLabel(status())}</span>}
    </Show>
  );
}

export function Flags(props: { record: LedgerRecord }) {
  return (
    <>
      <Show when={props.record.unverified}>
        <span class="lg-warn">
          <Icon name="alert" size={12} />
          {t("Evidence not checked")}
        </span>
      </Show>
      <Show when={props.record.pinned}>
        <span class="lg-pinned">
          <Icon name="pin" size={12} />
          {t("Pinned")}
        </span>
      </Show>
    </>
  );
}
