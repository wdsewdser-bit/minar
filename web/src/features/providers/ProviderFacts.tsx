import { Show } from "solid-js";
import { count, rich, t } from "../../i18n/translate.ts";
import { formatTime } from "../../lib/format/time.ts";
import type { ProviderStatus } from "../../rpc/wire.ts";
import { isNativeApi } from "./providerDraft.ts";
import { providerAvailability } from "./providerStatus.ts";

const CONNECTIVITY: Record<string, string> = {
  unchecked: t("not checked"),
  reachable: t("reachable"),
  unreachable: t("not reachable"),
};

const CONVERSATION: Record<string, string> = {
  unverified: t("to be confirmed"),
  checking: t("checking"),
  unknown: t("Not confirmed"),
  ready: t("confirmed"),
  auth_invalid: t("login not valid"),
  unavailable: t("not available"),
};

const SOURCE: Record<string, string> = {
  fallback: t("fallback list"),
  discovered: t("found"),
  sdk: "SDK",
  config: t("from the settings"),
  api: t("from the provider"),
};

/** What the server knows about a provider: address, last check, key, login and models. */
export function ProviderFacts(props: { provider: ProviderStatus }) {
  return (
    <dl class="facts">
      <dt>{t("Address")}</dt>
      <dd class="mono wrap">{props.provider.base_url || "—"}</dd>
      <dt>{t("Last check")}</dt>
      <dd>
        {props.provider.checked_at_ms
          ? formatTime(props.provider.checked_at_ms)
          : providerAvailability(props.provider) === "checking"
            ? t("checking")
            : "—"}
      </dd>
      <dt>{t("Connection")}</dt>
      <dd>
        {t("{state} · replies: ", {
          state: CONNECTIVITY[props.provider.connectivity ?? "unchecked"] ?? props.provider.connectivity,
        })}
        {CONVERSATION[props.provider.conversation_status ?? "unverified"] ?? props.provider.conversation_status}
      </dd>
      <Show when={isNativeApi(props.provider.kind)}>
        <dt>{t("Key")}</dt>
        <dd>
          {props.provider.api_key_env
            ? t("environment variable {name}", { name: props.provider.api_key_env })
            : t("typed in directly")}{" "}
          · {props.provider.key_set ? t("set") : <span class="warn-text">{t("not set")}</span>}
        </dd>
      </Show>
      <Show when={props.provider.kind === "agy" || props.provider.kind.startsWith("claude")}>
        <dt>{t("Account")}</dt>
        <dd>{props.provider.account ?? t("Account unknown")}</dd>
        <dt>{t("Login")}</dt>
        <dd>
          {rich("Log in on a terminal of this computer: {command}. Log out: ", {
            command: <code>{props.provider.kind === "agy" ? "agy login" : "claude auth login"}</code>,
          })}
          {rich("{command}, then check again.", {
            command: <code>{props.provider.kind === "agy" ? "agy logout" : "claude auth logout"}</code>,
          })}
        </dd>
      </Show>
      <dt>{t("Source of the models")}</dt>
      <dd>{SOURCE[props.provider.models_source] ?? props.provider.models_source}</dd>
      <dt>{t("Models")}</dt>
      <dd>
        {count(props.provider.models.length, "{n} model", "{n} models")}
        <Show when={props.provider.discover_models === false}>
          <span class="muted">{t(" (fetching is off: only models added by hand)")}</span>
        </Show>
        <span class="muted">{t(" (show and hide them in “Models and tiers · Available models”)")}</span>
      </dd>
      <Show when={props.provider.models_supplemental?.length}>
        <dt>{t("Added")}</dt>
        <dd>
          {rich("{models}: not in the list, added because they are known to work", {
            models: props.provider.models_supplemental?.join(", "),
          })}
        </dd>
      </Show>
    </dl>
  );
}
