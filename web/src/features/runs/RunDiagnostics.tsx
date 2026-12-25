import { createMemo, createSignal, For, Show } from "solid-js";
import { locale, t } from "../../i18n/translate.ts";
import type { RunReceipt } from "../../rpc/wire.ts";
import { CLASSES, compareRuns, inspectRun, MARKS, METRICS } from "./diagnostics.ts";
import { receiptTokens } from "./receipt.ts";

// Ephemeral, client-scoped numeric data only. Do not put comparison state in
// the account, the project, localStorage or the next logged-in client.
type Baseline = { run: string; result: ReturnType<typeof inspectRun> };
const pinned = new WeakMap<object, Baseline>();
const ms = (n: number | null) =>
  n == null
    ? t("Unknown")
    : t("{seconds} s", { seconds: (n / 1e3).toLocaleString(locale, { maximumFractionDigits: 3 }) });
const usd = (n: number | null) => (n == null ? t("Unknown") : "$" + n.toFixed(5));
const value = (key: string, n: number | null) =>
  n == null ? t("Unknown") : key === "usd" ? n.toFixed(5) : n.toLocaleString(locale);

export function RunDiagnostics(props: { receipt: RunReceipt; client: object }) {
  const current = createMemo(() => inspectRun(props.receipt));
  const [baseline, setBaseline] = createSignal(pinned.get(props.client));
  const [index, setIndex] = createSignal(0);
  const selected = () => current().cells[index()] ?? current().cells[0];
  const elapsed = (at: number) =>
    props.receipt.started_at_ms == null ? t("Unknown") : "+" + ms(at - props.receipt.started_at_ms);
  const pin = () => {
    const row = { run: props.receipt.run_id, result: current() };
    pinned.set(props.client, row);
    setBaseline(row);
  };
  return (
    <section class="run-diagnostics" aria-label={t("Check of the run")}>
      <div class="run-diag-head">
        <h4>{t("Check of the run")}</h4>
        <button type="button" class="btn-secondary" disabled={props.receipt.ended_at_ms == null} onClick={pin}>
          {t("Use as baseline")}
        </button>
        <Show when={baseline()}>
          <button
            type="button"
            class="btn-secondary"
            onClick={() => {
              pinned.delete(props.client);
              setBaseline(undefined);
            }}
          >
            {t("Clear the baseline")}
          </button>
        </Show>
      </div>
      <Show when={baseline()}>
        {(base) => (
          <Show
            when={base().run !== props.receipt.run_id}
            fallback={
              <p class="muted">{t("This turn is the baseline. Open the usage details of another turn to compare.")}</p>
            }
          >
            <details open>
              <summary>{t("Compared with the baseline")}</summary>
              <table>
                <thead>
                  <tr>
                    <th>{t("Measure")}</th>
                    <th>{t("Baseline")}</th>
                    <th>{t("This one")}</th>
                    <th>{t("Difference")}</th>
                  </tr>
                </thead>
                <tbody>
                  <For each={compareRuns(base().result, current())}>
                    {(row) => (
                      <tr>
                        <th>{METRICS[row.key]}</th>
                        <td>{value(row.key, row.a)}</td>
                        <td>{value(row.key, row.b)}</td>
                        <td>
                          {row.delta != null && row.delta > 0 ? "+" : ""}
                          {value(row.key, row.delta)}
                        </td>
                      </tr>
                    )}
                  </For>
                </tbody>
              </table>
              <small class="muted">
                {t(
                  "This turn minus the baseline. There is no difference where prices or times were measured in another way, or where records are missing. A difference between two turns does not prove a cause.",
                )}
              </small>
            </details>
          </Show>
        )}
      </Show>
      <Show
        when={current().cells.length}
        fallback={
          <p class="muted">
            {t(
              "There are no response IDs, so the number of responses is unknown. It is not guessed from the usage records.",
            )}
          </p>
        }
      >
        <p>
          {t("Responses: {n} · new windows: {windows} · estimated cost: ", {
            n: current().cells.length,
            windows: receiptTokens(current().metrics.windows),
          })}
          {usd(current().metrics.usd)}
        </p>
        <p>
          {t("Single calls: {single} · batches: {multiple} · no tool: {none} · unknown: ", {
            single: current().batch.single,
            multiple: current().batch.multiple,
            none: current().batch.noTool,
          })}
          {t("{unknown} · longest run of single calls: {longest}", {
            unknown: current().batch.unknown,
            longest: current().batch.longest,
          })}
        </p>
        <small class="muted">
          {t(
            "Counts only the tool calls that the model made itself, not the steps inside a script. Responses are told apart by the ID that the provider gives them. This is not the number of HTTP requests or of charges.",
          )}
        </small>
        <Show when={!current().balanced}>
          <p class="warn-text">
            {t(
              "Only what was seen is listed. The turn is still running, its details were cut or the usage does not add up, so there is no estimate for the whole turn.",
            )}
          </p>
        </Show>
        <div class="diag-timeline" role="group" aria-label={t("Responses of the model in order of time")}>
          <For each={current().cells}>
            {(cell) => (
              <>
                <For each={cell.before}>
                  {(m) => (
                    <span class={"diag-mark mark-" + m.kind} title={MARKS[m.kind] + " " + elapsed(m.at_ms)}>
                      {MARKS[m.kind]}
                    </span>
                  )}
                </For>
                <button
                  type="button"
                  class={"diag-cell cell-" + cell.kind}
                  classList={{ streak: cell.streak >= 2 }}
                  aria-label={t("No. {n} · {kind} · {time}", {
                    n: cell.index + 1,
                    kind: CLASSES[cell.kind],
                    time: elapsed(cell.sample.at_ms),
                  })}
                  aria-pressed={selected()?.index === cell.index}
                  onClick={() => setIndex(cell.index)}
                />
              </>
            )}
          </For>
          <For each={current().trailing}>
            {(m) => (
              <span class="diag-mark">
                {MARKS[m.kind]} {elapsed(m.at_ms)}
              </span>
            )}
          </For>
        </div>
        <Show when={selected()}>
          {(cell) => {
            const s = () => cell().sample;
            return (
              <p class="diag-focus">
                {t("#{n} · {time} · {kind} · tool calls: {calls} · {duration} · {cost}", {
                  n: cell().index + 1,
                  time: elapsed(s().at_ms),
                  kind: CLASSES[cell().kind],
                  calls: receiptTokens(s().batch),
                  duration: ms(s().duration_ms),
                  cost: usd(s().estimated_usd),
                })}
                <br />
                {t("Not cached {input} · read {read} · written {written} · output ", {
                  input: receiptTokens(s().input),
                  read: receiptTokens(s().read),
                  written: receiptTokens(s().write),
                })}
                {receiptTokens(s().output)}
              </p>
            );
          }}
        </Show>
        <table>
          <thead>
            <tr>
              <th>{t("Kind")}</th>
              <th>{t("Responses")}</th>
              <th>{t("Time")}</th>
              <th>{t("Estimated cost")}</th>
            </tr>
          </thead>
          <tbody>
            <For each={current().classes}>
              {(row) => (
                <tr>
                  <th>
                    <i class={"diag-key cell-" + row.kind} />
                    {CLASSES[row.kind]}
                  </th>
                  <td>{row.count}</td>
                  <td>{ms(row.duration)}</td>
                  <td>{usd(row.cost)}</td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
        <details>
          <summary>{t("Marks and how it is counted · {n}", { n: current().marks.length })}</summary>
          <For each={current().marks}>
            {(m) => (
              <p>
                {elapsed(m.at_ms)} · {MARKS[m.kind]}
              </p>
            )}
          </For>
          <small class="muted">
            {t(
              "An orange line marks single calls in a row. For direct channels the time starts with the request, for the SDK with the first frame, without the wait for the first word. Marks about a large context count only the hints that a batch of the bridge kept. Estimates use the reference prices of the models. For Claude subscriptions, both cache times are counted at the price of the short one, for the API separately. This is not a bill, and not what a subscription is charged.",
            )}
          </small>
        </details>
      </Show>
    </section>
  );
}
