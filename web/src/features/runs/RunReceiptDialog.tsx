import { createSignal, For, onCleanup, onMount, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { locale, t } from "../../i18n/translate.ts";
import { errorText } from "../../lib/errors.ts";
import { formatTime } from "../../lib/format/time.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { ReceiptAttempt, RunReceipt } from "../../rpc/wire.ts";
import { RunDiagnostics } from "./RunDiagnostics.tsx";
import { RECEIPT_TOKEN_FIELDS, readRunReceipt, receiptBillingProfile, receiptTokens, runElapsedMs } from "./receipt.ts";

const STATUS = { complete: t("Complete record"), partial: t("Partial record"), unknown: t("Unknown") } as const;

const RUN_STATE: Record<string, string> = {
  starting: t("Starting up"),
  running: t("Running"),
  gated: t("Waiting for approval"),
  stopping: t("Stopping"),
  succeeded: t("Completed"),
  failed: t("Failed"),
  cancelled: t("Stopped"),
  uncertain: t("Not confirmed"),
  interrupted: t("Interrupted"),
  quota_ended: t("Quota used up"),
};

function Attempt(props: { row: ReceiptAttempt }) {
  const row = () => props.row;
  return (
    <details class="fold receipt-attempt">
      <summary>
        <span>{row().effective_route ? row().effective_route!.model_id : t("Model unknown")}</span>
        <span class="muted"> · {STATUS[row().status]}</span>
        <Show when={row().observed_at_ms != null}>
          <span class="muted"> · {formatTime(row().observed_at_ms!)}</span>
        </Show>
      </summary>
      <dl>
        <dt>{t("Request")}</dt>
        <dd class="mono wrap">{row().request_key}</dd>
        <dt>{t("Chosen provider / model")}</dt>
        <dd>
          {row().requested_route
            ? `${row().requested_route!.provider_id} / ${row().requested_route!.model_id}`
            : t("Unknown")}
        </dd>
        <dt>{t("Provider / model that answered")}</dt>
        <dd>
          {row().effective_route
            ? `${row().effective_route!.provider_id} / ${row().effective_route!.model_id}`
            : t("Unknown")}
        </dd>
        <dt>{t("Billing")}</dt>
        <dd>{receiptBillingProfile(row().effective_route?.billing_profile)}</dd>
        <Show when={row().requested_service_tier || row().service_tier}>
          <dt>{t("Service tier (asked for / given)")}</dt>
          <dd>
            {row().requested_service_tier ?? t("Unknown")} / {row().service_tier ?? t("Unknown")}
          </dd>
        </Show>
        <For each={RECEIPT_TOKEN_FIELDS}>
          {([key, label]) => (
            <>
              <dt>{label}</dt>
              <dd>{receiptTokens(row().tokens[key])}</dd>
            </>
          )}
        </For>
      </dl>
    </details>
  );
}

export function RunReceiptDialog(props: {
  sessionId: string;
  runId: string;
  client: Pick<HarnessRpcClient, "call">;
  onClose: () => void;
}) {
  const [receipt, setReceipt] = createSignal<RunReceipt>();
  const [busy, setBusy] = createSignal(true);
  const [error, setError] = createSignal("");
  let generation = 0;
  onCleanup(() => {
    generation++;
  });
  const load = async () => {
    const request = ++generation;
    setBusy(true);
    setError("");
    try {
      const reply = await readRunReceipt(props.client, props.sessionId, props.runId);
      if (generation === request) setReceipt(reply);
    } catch (err) {
      if (generation === request) setError(errorText(err));
    } finally {
      if (generation === request) setBusy(false);
    }
  };
  onMount(() => void load());

  return (
    <Dialog
      title={t("Usage of this turn")}
      wide
      onClose={props.onClose}
      footer={
        <>
          <button type="button" class="btn-secondary" disabled={busy()} onClick={() => void load()}>
            {t("Refresh the details")}
          </button>
          <button type="button" class="btn-secondary" onClick={props.onClose}>
            {t("Close")}
          </button>
        </>
      }
    >
      <p class="muted">
        {t(
          "Only the records of the main model, without subagents, prefetch and keeping the cache warm. With a subscription, one record can stand for several calls of the model. The numbers were not compared with a bill or with the quota of the subscription. Unknown does not mean zero.",
        )}
      </p>
      <Show when={busy()}>
        <p role="status">{t("Reading the usage details…")}</p>
      </Show>
      <Show when={error()}>
        <p class="warn-text" role="alert">
          {error()}
        </p>
      </Show>
      <Show when={receipt()}>
        {(snapshot) => {
          const elapsed = () => runElapsedMs(snapshot());
          return (
            <div class="receipt-content">
              <p>
                {t("State of the turn: {state}", { state: RUN_STATE[snapshot().state] ?? t("Unknown") })}
                <Show when={elapsed() != null}>
                  {t(" · the turn took {seconds} s", {
                    seconds: (elapsed()! / 1000).toLocaleString(locale, { maximumFractionDigits: 2 }),
                  })}
                </Show>
              </p>
              <p>
                {t("Usage records: {n} · complete: {complete} · partial: ", {
                  n: snapshot().coverage.total,
                  complete: snapshot().coverage.complete,
                })}
                {t("{partial} · unknown: {unknown}", {
                  partial: snapshot().coverage.partial,
                  unknown: snapshot().coverage.unknown,
                })}
              </p>
              <RunDiagnostics receipt={snapshot()} client={props.client} />
              <h4>{t("Recorded tokens")}</h4>
              <dl class="receipt-totals">
                <For each={RECEIPT_TOKEN_FIELDS}>
                  {([key, label]) => {
                    const amount = () => snapshot().totals[key];
                    return (
                      <>
                        <dt>{label}</dt>
                        <dd>
                          {receiptTokens(amount()?.tokens)}
                          <small class="muted">
                            {t(" · in {n} of {total} records", {
                              n: amount()?.reported_attempts ?? 0,
                              total: snapshot().coverage.total,
                            })}
                          </small>
                        </dd>
                      </>
                    );
                  }}
                </For>
              </dl>
              <h4>{t("Usage records")}</h4>
              <Show when={snapshot().attempts_truncated}>
                <p class="muted">
                  {t(
                    "Only the last 100 are listed below. The numbers above cover all records of the main model in this turn.",
                  )}
                </p>
              </Show>
              <For
                each={snapshot().attempts}
                fallback={<p class="muted">{t("This turn has no usage records of the main model.")}</p>}
              >
                {(row) => <Attempt row={row} />}
              </For>
            </div>
          );
        }}
      </Show>
    </Dialog>
  );
}
