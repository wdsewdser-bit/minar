import { Show } from "solid-js";
import { SettingsCard } from "../../../components/SettingsCard.tsx";
import { t } from "../../../i18n/translate.ts";
import type { ProviderStatus } from "../../../rpc/wire.ts";
import type { ModelPoolItem } from "../../../types.ts";
import { AutomationsCard } from "../../automations/AutomationsCard.tsx";
import type { Automations } from "../../automations/createAutomations.ts";
import { DecisionCard } from "../cards/DecisionCard.tsx";
import { QuotaAutomationCard } from "../cards/QuotaAutomationCard.tsx";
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
    <div class="settings-stack">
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
        <section class="settings-card settings-card-embed">
          <QuotaAutomationCard state={props.quota} saving={props.saving} />
        </section>
      </Show>
      <SettingsCard
        title={t("Automatic tier, going on by itself and prefetch")}
        sub={t("Changes the effort or the tier to fit each request, and goes on by itself after an early stop.")}
        embed
      >
        <Show
          when={props.decision.available()}
          fallback={<p class="muted">{t("This connection has no settings for automatic decisions.")}</p>}
        >
          <DecisionCard decision={props.decision} saving={props.saving} />
        </Show>
      </SettingsCard>
    </div>
  );
}
