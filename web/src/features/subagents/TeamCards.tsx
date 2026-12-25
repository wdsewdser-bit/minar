import { createMemo, For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { count, locale, rich, t } from "../../i18n/translate.ts";
import { stateLabel, TIER_LABELS } from "../../lib/labels.ts";
import type { TeamBoard, TeamUsageBucket, TeamUsageTokens, Tier } from "../../types.ts";
import { residentPhaseLabel } from "./subagents.ts";

const cardStateLabel = {
  running: t("In progress"),
  ready_to_verify: t("To be checked"),
  needs_work: t("Needs work"),
  waiting: t("Waits for an answer"),
  accepted: t("Accepted"),
} as const;

const tokenNumber = new Intl.NumberFormat(locale);

const countTokens = (value: number | null) => (value === null ? t("not reported") : tokenNumber.format(value));

const usageTokens = (row: TeamUsageTokens) =>
  t("Not cached {input} · cache read {read} · cache write {write} · output {output}", {
    input: countTokens(row.input),
    read: countTokens(row.cache_read),
    write: countTokens(row.cache_write),
    output: countTokens(row.output),
  });

const costText = (usd: number | null) =>
  usd === null
    ? ""
    : t(" · reported cost {cost}", { cost: "$" + usd.toLocaleString("en-US", { maximumFractionDigits: 6 }) });

function TeamUsage(props: { usage: NonNullable<TeamBoard["usage"]> }) {
  /** The known tiers in their order, then what else the server counts. */
  const buckets = () => {
    const [counted, known] = [Object.keys(props.usage.tiers), Object.keys(TIER_LABELS)];
    return [...known.filter((tier) => counted.includes(tier)), ...counted.filter((tier) => !known.includes(tier))];
  };
  const Bucket = (p: { title: string; bucket: TeamUsageBucket }) => (
    <details class="team-usage-bucket">
      <summary>
        {rich("{title} · attempts: {n}", { title: <b>{p.title}</b>, n: p.bucket.attempts.length })}
        <span>
          {usageTokens(p.bucket)}
          {costText(p.bucket.cost_usd)}
        </span>
      </summary>
      <ul>
        <For each={p.bucket.attempts}>
          {(row) => (
            <li>
              <b>{row.label || row.child}</b> ·{" "}
              {[row.provider, row.model].filter(Boolean).join("/") || t("route not reported")}
              <Show when={row.partial}>{t(" · billing not settled")}</Show>
              <span>
                {usageTokens(row)}
                {costText(row.cost_usd)}
              </span>
            </li>
          )}
        </For>
      </ul>
    </details>
  );
  return (
    <section class="team-usage" aria-label={t("Usage of the team")}>
      <h4>{t("Usage of the team")}</h4>
      <p class="muted">
        {t(
          "The totals add only what was reported. Attempts that are still running count with what they have used so far.",
        )}
      </p>
      <For each={buckets()} fallback={<p class="muted">{t("No usage of members yet.")}</p>}>
        {(tier) => <Bucket title={TIER_LABELS[tier as Tier] ?? tier} bucket={props.usage.tiers[tier]} />}
      </For>
      <Show
        when={props.usage.keeper.attempts.length}
        fallback={<p class="muted">{t("Keeping the cache warm: 0 requests")}</p>}
      >
        <Bucket title={t("Keeping the cache warm")} bucket={props.usage.keeper} />
      </Show>
    </section>
  );
}

export function TeamCards(props: { board?: TeamBoard; sessionId: string }) {
  const cards = createMemo(() => props.board?.cards ?? []);
  const names = createMemo(() => new Map(cards().map((card) => [card.child, card.label])));
  const name = (id: string) => (id === props.sessionId ? t("Main session") : names().get(id) || id);
  return (
    <Show when={cards().length}>
      <section class="team-board" aria-label={t("Board of the Ultra team")}>
        <h3 class="panel-section-title">
          {rich("Board of the team {cards}", {
            cards: <small>{count(cards().length, "· {n} card", "· {n} cards")}</small>,
          })}
        </h3>
        <ul>
          <For each={cards()}>
            {(card) => (
              <li class="team-card">
                <h4>{card.task}</h4>
                <p class="team-assignment">
                  {t("{owner} → done by {child}", {
                    owner:
                      card.owner === props.sessionId ? t("Main session") : t("Lead {name}", { name: name(card.owner) }),
                    child: name(card.child),
                  })}
                </p>
                <p class="team-states">
                  <span class="team-tag" classList={{ "job-running": card.job_state === "running" }}>
                    {t("Job: {state}", { state: stateLabel(card.job_state) })}
                  </span>
                  <span class="team-tag">
                    {t("Process: {state}", {
                      state: card.resident_phase ? residentPhaseLabel[card.resident_phase] : t("none"),
                    })}
                  </span>
                  <strong class={"team-tag card-" + card.card_state}>
                    <Show when={card.card_state === "accepted"}>
                      <Icon name="check" size={12} />
                    </Show>
                    {cardStateLabel[card.card_state]}
                  </strong>
                </p>
                <dl>
                  <dt>{t("To be accepted when")}</dt>
                  <dd>
                    {card.acceptance.kind === "named_test" ? (
                      <>
                        <code>{card.acceptance.command}</code>
                        <br />
                        <span class="muted">
                          {rich("Folder: {path}", { path: <code>{card.acceptance.cwd}</code> })}
                        </span>
                      </>
                    ) : (
                      card.acceptance.criterion || t("The lead reviews the result")
                    )}
                  </dd>
                  <dt>{t("Results")}</dt>
                  <dd>
                    <For each={card.artifacts} fallback={<span class="muted">{t("None yet")}</span>}>
                      {(ref) => <code class="team-artifact">{ref}</code>}
                    </For>
                  </dd>
                  <dt>{t("Open questions")}</dt>
                  <dd>
                    <Show when={card.open_questions.length} fallback={<span class="muted">{t("None")}</span>}>
                      <ul>
                        <For each={card.open_questions}>
                          {(q) => (
                            <li>
                              {q.text}{" "}
                              <span class="muted">
                                {t("(asked by {asker}, decided by {owner})", {
                                  asker: name(q.asker),
                                  owner: name(q.owner),
                                })}
                              </span>
                            </li>
                          )}
                        </For>
                      </ul>
                    </Show>
                  </dd>
                </dl>
              </li>
            )}
          </For>
        </ul>
        <Show when={props.board?.usage}>{(usage) => <TeamUsage usage={usage()} />}</Show>
      </section>
    </Show>
  );
}
