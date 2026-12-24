import { Show } from "solid-js";
import { isLanEntry } from "../features/auth/pairing.ts";
import { zhOnly } from "../lib/text.ts";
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
            M
          </span>
          Minar
        </div>
        <h1>连接到 Minar</h1>
        <p class="muted">手机请扫电脑“手机配对”页上的二维码，配对一次即可；也可以在这里输入配对码。</p>
        <Show when={pairError()}>
          <p role="alert" class="pair-error">
            {zhOnly(pairError())}
          </p>
        </Show>
        <input
          type="text"
          inputmode="text"
          autocapitalize="characters"
          autocomplete="one-time-code"
          spellcheck={false}
          aria-label="配对码"
          placeholder={isLanEntry(currentHostname()) ? "手机配对码 XXXX-XXXX" : "电脑主密钥或配对码"}
          value={pairCode()}
          onInput={(e) => setPairCode(e.currentTarget.value)}
        />
        <button type="submit" class="btn-primary" disabled={pairBusy()}>
          {pairBusy() ? "正在配对…" : "配对并连接"}
        </button>
        <Show when={actionFeedback()}>
          <p role="status" class="muted">
            {zhOnly(actionFeedback())}
          </p>
        </Show>
      </form>
    </div>
  );
}
