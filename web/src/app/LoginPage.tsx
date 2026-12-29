import { Show } from "solid-js";
import { Icon } from "../components/Icon.tsx";
import { isLanEntry } from "../features/auth/pairing.ts";
import { serverText } from "../i18n/serverText.ts";
import { t } from "../i18n/translate.ts";
import { Banners } from "./Banners.tsx";
import { useApp } from "./context.ts";

/** The page a phone or another computer sees until it is paired. */
export function LoginPage() {
  const { actionFeedback, currentHostname, handlePair, pairBusy, pairCode, pairError, setPairCode } = useApp();
  return (
    <div class="login-page">
      <Banners />
      <form class="login-card" onSubmit={handlePair}>
        <div class="brand">
          <span class="logo" aria-hidden="true">
            <Icon name="tower" size={16} />
          </span>
          Minar
        </div>
        <h1>{t("Connect to Minar")}</h1>
        <p class="muted">
          {t(
            "On the phone, scan the QR code that the computer shows under Devices and pairing. Once is enough. You can also enter the pairing code here.",
          )}
        </p>
        <Show when={pairError()}>
          <p role="alert" class="pair-error">
            {serverText(pairError())}
          </p>
        </Show>
        <input
          type="text"
          inputmode="text"
          autocapitalize="characters"
          autocomplete="one-time-code"
          spellcheck={false}
          aria-label={t("Pairing code")}
          placeholder={isLanEntry(currentHostname()) ? t("Pairing code XXXX-XXXX") : t("Master key or pairing code")}
          value={pairCode()}
          onInput={(e) => setPairCode(e.currentTarget.value)}
        />
        <button type="submit" class="btn-primary" disabled={pairBusy()}>
          {pairBusy() ? t("Pairing…") : t("Pair and connect")}
        </button>
        <Show when={actionFeedback()}>
          <p role="status" class="muted">
            {serverText(actionFeedback())}
          </p>
        </Show>
      </form>
    </div>
  );
}
