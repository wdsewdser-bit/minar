import { createSignal, Show } from "solid-js";
import { t } from "../../i18n/translate.ts";

export function WindowSwitchCard(props: { detail: string }) {
  const [open, setOpen] = createSignal(false);
  return (
    <div class="window-switch handoff-sep" role="note">
      <div class="handoff-line">
        <button type="button" class="handoff-pill" aria-expanded={open()} onClick={() => setOpen((v) => !v)}>
          <b>{t("New context window")}</b>
          <Show when={props.detail}>
            <span class="muted">{props.detail}</span>
          </Show>
          <span class="handoff-caret">{open() ? t("Hide ▴") : t("Details ▾")}</span>
        </button>
      </div>
      <Show when={open()}>
        <div class="handoff-detail open">
          <div>
            <div class="hd-k">{t("What happened")}</div>
            <div class="hd-v">
              {props.detail || t("The earlier context was folded. The task and the ledger were carried over")}
            </div>
          </div>
          <div>
            <div class="hd-k">{t("Earlier messages")}</div>
            <div class="hd-v">
              {t("They all stay on this page. The context tab on the right shows what is in the window now")}
            </div>
          </div>
        </div>
      </Show>
    </div>
  );
}
