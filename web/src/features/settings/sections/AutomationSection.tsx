import { Show } from "solid-js";
import { SettingsCard } from "../../../components/SettingsCard.tsx";
import type { ProviderStatus } from "../../../rpc/wire.ts";
import type { ModelPoolItem } from "../../../types.ts";
import { AutomationsCard } from "../../automations/AutomationsCard.tsx";
import type { Automations } from "../../automations/createAutomations.ts";
import { DecisionCard } from "../cards/DecisionCard.tsx";
import { QuotaAutomationSettings } from "../cards/QuotaAutomationCard.tsx";
import type { DecisionDraft } from "../drafts/createDecisionDraft.ts";
import type { QuotaDraft } from "../drafts/createQuotaDraft.ts";

/** What happens without being asked: scheduled tasks, wrapping up before a quota is used up, and the decision service. */
export function AutomationSection(props: {
  automations?: Automations;
  /** The folder that a new task starts with. */
  workspaceRoot?: string;
  providers: ProviderStatus[];
  pool: ModelPoolItem[];
  quota: QuotaDraft;
  decision: DecisionDraft;
  saving: boolean;
  onConfigureProviders: () => void;
  onRecheckProvider: (id: string) => Promise<void>;
}) {
  return (
    <div class="settings-v2-stack">
      <Show when={props.automations}>
        {(tasks) => (
          <AutomationsCard
            tasks={tasks()}
            workspaceRoot={props.workspaceRoot}
            providers={props.providers}
            pool={props.pool}
            onConfigureProviders={props.onConfigureProviders}
            onRecheckProvider={props.onRecheckProvider}
          />
        )}
      </Show>
      <Show when={props.quota.available()}>
        <section class="sv2-card sv2-card-embed">
          <QuotaAutomationSettings state={props.quota} saving={props.saving} />
        </section>
      </Show>
      <SettingsCard
        title="智能选档、自动续跑与预取决策"
        sub="按请求自动调整思考强度或模型档位，并在提前停止时按阈值自动续跑。"
        embed
      >
        <Show when={props.decision.available()} fallback={<p class="muted">当前连接不提供智能决策设置。</p>}>
          <DecisionCard decision={props.decision} saving={props.saving} />
        </Show>
      </SettingsCard>
    </div>
  );
}
