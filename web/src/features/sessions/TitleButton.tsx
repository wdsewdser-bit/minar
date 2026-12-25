import { For, type JSX, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { Popover } from "../../components/Popover.tsx";
import { t } from "../../i18n/translate.ts";

/** The title in the top bar; it opens the details of the session: workspace, tier and model in use. */
export function TitleButton(props: { title: string; details?: Array<[string, JSX.Element]> }) {
  return (
    <Show when={props.details && props.details.length > 0} fallback={<span class="top-title">{props.title}</span>}>
      <Popover
        ariaLabel={t("Session details")}
        value={props.title}
        title={t("Session details")}
        triggerClass="top-title as-button"
        placement="bottom-start"
        width={340}
        label={
          <>
            <span class="truncate">{props.title}</span>
            <Icon name="down" size={13} class="muted" />
          </>
        }
      >
        {() => (
          <div class="quota-details">
            <div class="pop-h">{t("Session details")}</div>
            <For each={props.details}>
              {([k, v]) => (
                <div class="kv">
                  <span>{k}</span>
                  <b class="kv-v wrap">{v}</b>
                </div>
              )}
            </For>
          </div>
        )}
      </Popover>
    </Show>
  );
}
