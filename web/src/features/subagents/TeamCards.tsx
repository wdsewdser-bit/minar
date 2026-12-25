import { createMemo, For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { stateLabel, TIER_LABELS } from "../../lib/labels.ts";
import type { TeamBoard, TeamUsageBucket, TeamUsageTokens, Tier } from "../../types.ts";
import { residentPhaseLabel } from "./subagents.ts";

const cardStateLabel = {
  running: "进行中",
  ready_to_verify: "待验收",
  needs_work: "需修改",
  waiting: "等待回复",
  accepted: "已验收",
} as const;

const tokenNumber = new Intl.NumberFormat("zh-CN");

const countTokens = (value: number | null) => (value === null ? "未报告" : tokenNumber.format(value));

const usageTokens = (row: TeamUsageTokens) =>
  `未缓存输入 ${countTokens(row.input)} · 缓存读 ${countTokens(row.cache_read)} · 缓存写 ${countTokens(row.cache_write)} · 输出 ${countTokens(row.output)}`;

const costText = (usd: number | null) =>
  usd === null ? "" : ` · 已报告费用 $${usd.toLocaleString("en-US", { maximumFractionDigits: 6 })}`;

function TeamUsage(props: { usage: NonNullable<TeamBoard["usage"]> }) {
  /** The known tiers in their order, then what else the server counts. */
  const buckets = () => {
    const [counted, known] = [Object.keys(props.usage.tiers), Object.keys(TIER_LABELS)];
    return [...known.filter((tier) => counted.includes(tier)), ...counted.filter((tier) => !known.includes(tier))];
  };
  const Bucket = (p: { title: string; bucket: TeamUsageBucket }) => (
    <details class="team-usage-bucket">
      <summary>
        <b>{p.title}</b> · {p.bucket.attempts.length} 次
        <span>
          {usageTokens(p.bucket)}
          {costText(p.bucket.cost_usd)}
        </span>
      </summary>
      <ul>
        <For each={p.bucket.attempts}>
          {(row) => (
            <li>
              <b>{row.label || row.child}</b> · {[row.provider, row.model].filter(Boolean).join("/") || "路由未报告"}
              <Show when={row.partial}> · 计费未结清</Show>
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
    <section class="team-usage" aria-label="团队用量">
      <h4>团队用量</h4>
      <p class="muted">小计只加已报告的数据，进行中的尝试按当前用量计。</p>
      <For each={buckets()} fallback={<p class="muted">暂无成员计费记录。</p>}>
        {(tier) => <Bucket title={TIER_LABELS[tier as Tier] ?? tier} bucket={props.usage.tiers[tier]} />}
      </For>
      <Show when={props.usage.keeper.attempts.length} fallback={<p class="muted">缓存保活 keeper：0 次</p>}>
        <Bucket title="缓存保活 keeper" bucket={props.usage.keeper} />
      </Show>
    </section>
  );
}

export function TeamCards(props: { board?: TeamBoard; sessionId: string }) {
  const cards = createMemo(() => props.board?.cards ?? []);
  const names = createMemo(() => new Map(cards().map((card) => [card.child, card.label])));
  const name = (id: string) => (id === props.sessionId ? "主会话" : names().get(id) || id);
  return (
    <Show when={cards().length}>
      <section class="team-board" aria-label="Ultra 团队看板">
        <h3 class="panel-section-title">
          团队看板 <small>· {cards().length} 张卡</small>
        </h3>
        <ul>
          <For each={cards()}>
            {(card) => (
              <li class="team-card">
                <h4>{card.task}</h4>
                <p class="team-assignment">
                  {card.owner === props.sessionId ? "主会话" : "组长 " + name(card.owner)} → 执行 {name(card.child)}
                </p>
                <p class="team-states">
                  <span class="team-tag" classList={{ "job-running": card.job_state === "running" }}>
                    作业：{stateLabel(card.job_state)}
                  </span>
                  <span class="team-tag">
                    驻留：{card.resident_phase ? residentPhaseLabel[card.resident_phase] : "未驻留"}
                  </span>
                  <strong class={"team-tag card-" + card.card_state}>
                    <Show when={card.card_state === "accepted"}>
                      <Icon name="check" size={12} />
                    </Show>
                    {cardStateLabel[card.card_state]}
                  </strong>
                </p>
                <dl>
                  <dt>验收条件</dt>
                  <dd>
                    {card.acceptance.kind === "named_test" ? (
                      <>
                        <code>{card.acceptance.command}</code>
                        <br />
                        <span class="muted">
                          目录：<code>{card.acceptance.cwd}</code>
                        </span>
                      </>
                    ) : (
                      card.acceptance.criterion || "由负责人审阅交付物"
                    )}
                  </dd>
                  <dt>产物</dt>
                  <dd>
                    <For each={card.artifacts} fallback={<span class="muted">暂无</span>}>
                      {(ref) => <code class="team-artifact">{ref}</code>}
                    </For>
                  </dd>
                  <dt>待决问题</dt>
                  <dd>
                    <Show when={card.open_questions.length} fallback={<span class="muted">无</span>}>
                      <ul>
                        <For each={card.open_questions}>
                          {(q) => (
                            <li>
                              {q.text}{" "}
                              <span class="muted">
                                （{name(q.asker)} 提问，{name(q.owner)} 决定）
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
