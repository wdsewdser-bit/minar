import { For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { t } from "../../i18n/translate.ts";
import { PATH_LABELS, prefetchReasonLabel, prefetchStages, prefetchSummary } from "./prefetch.ts";
import type { ToolData } from "./toolCalls.ts";

export function PrefetchBody(props: { tool: ToolData }) {
  const final = () => props.tool.final as ToolData | undefined;
  const slices = () => (Array.isArray(final()?.slices) ? (final()!.slices as ToolData[]) : []);
  const stages = () => prefetchStages(props.tool);
  const cost = () => props.tool.cost as ToolData | undefined;
  const autoOff = () => props.tool.auto_off as ToolData | undefined;
  return (
    <div class="fold-body prefetch-body">
      <Show
        when={slices().length > 0}
        fallback={
          <p class="muted">
            {final()
              ? final()!.action === "prefetch"
                ? t("Evidence was added, its code is not listed")
                : t("No code was added")
              : t("Locating…")}
          </p>
        }
      >
        <ul class="prefetch-slices">
          <For each={slices()}>
            {(sl) => (
              <li>
                <Icon name="file" size={13} />
                <span class="mono">{String(sl.path ?? "")}</span>
                <span class="muted mono">
                  {sl.start_line != null
                    ? t("lines {from}–{to}", { from: String(sl.start_line), to: String(sl.end_line ?? sl.start_line) })
                    : ""}
                </span>
                <Show when={sl.reason && /[\u4e00-\u9fff]/.test(String(sl.reason))}>
                  <span class="muted">{String(sl.reason)}</span>
                </Show>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <dl class="facts">
        <For each={stages()}>
          {(stage) => (
            <>
              <dt>{stage.label}</dt>
              <dd>{stage.text}</dd>
            </>
          )}
        </For>
        <Show when={final()}>
          <dt>{t("Result")}</dt>
          <dd>{prefetchSummary({ ...props.tool, decision_api_ms: undefined })}</dd>
        </Show>
        <Show when={final()?.reason_code === "precise_local" && prefetchReasonLabel(final())}>
          <dt>{t("Reason")}</dt>
          <dd>{prefetchReasonLabel(final())}</dd>
        </Show>
        <Show when={autoOff()}>
          <dt>{t("Switched off")}</dt>
          <dd>
            {serverText(
              String(
                autoOff()!.reason ??
                  prefetchReasonLabel(autoOff()) ??
                  t("It cost more than it saved, so the decision API was switched off"),
              ),
            )}
          </dd>
        </Show>
        <Show when={typeof props.tool.resolved_path === "string"}>
          <dt>{t("Path")}</dt>
          <dd>{PATH_LABELS[String(props.tool.resolved_path)] ?? t("Other")}</dd>
        </Show>
        <Show when={cost() && prefetchReasonLabel(cost())}>
          <dt>{t("Cost")}</dt>
          <dd>{prefetchReasonLabel(cost())}</dd>
        </Show>
        <Show when={typeof props.tool.decision_api_ms === "number" && Number(props.tool.decision_api_ms) > 0}>
          <dt>{t("Decision time")}</dt>
          <dd>{String(props.tool.decision_api_ms)} ms</dd>
        </Show>
      </dl>
    </div>
  );
}
