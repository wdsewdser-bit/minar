import { createEffect, createSignal, type JSX, Show } from "solid-js";
import { SettingsRow } from "../../components/SettingsCard.tsx";
import { language, t } from "../../i18n/translate.ts";
import { createFieldDrafts } from "../../lib/fieldDrafts.ts";
import { parseContextWindowInput, parseOutputLimitInput } from "../../lib/format/tokens.ts";
import { languagePref } from "../../lib/prefs.ts";
import type { ProviderSave, ProviderStatus } from "../../rpc/wire.ts";
import type { ModelListResponse, ModelPoolItem, ProviderDeleteResult } from "../../types.ts";
import type { DevicesProps } from "../auth/Devices.tsx";
import type { Automations } from "../automations/createAutomations.ts";
import type { AccountAction, AccountCardProps } from "../providers/AccountPool.tsx";
import type { SystemHealthInfo } from "../usage/systemHealth.ts";
import { createSaveBar } from "./createSaveBar.ts";
import { type AppearanceSource, createAppearanceDraft } from "./drafts/createAppearanceDraft.ts";
import { type ChannelSource, createChannelDraft } from "./drafts/createChannelDraft.ts";
import { createDecisionDraft, type DecisionSource } from "./drafts/createDecisionDraft.ts";
import { createFeatureDraft, type FeatureSource } from "./drafts/createFeatureDraft.ts";
import { createKeepaliveDraft, type KeepaliveSource } from "./drafts/createKeepaliveDraft.ts";
import { createMcpDraft, type McpSource } from "./drafts/createMcpDraft.ts";
import { createQuotaDraft, type QuotaSource } from "./drafts/createQuotaDraft.ts";
import { createSessionOverrideDraft, type SessionOverrideSource } from "./drafts/createSessionOverrideDraft.ts";
import { createTierDraft, type TierSource } from "./drafts/createTierDraft.ts";
import { createTokenLimitDraft } from "./drafts/createTokenLimitDraft.ts";
import { createUltraDraft, type UltraSource } from "./drafts/createUltraDraft.ts";
import { SaveBar } from "./SaveBar.tsx";
import { SettingsHeader, SettingsSearchResults } from "./SettingsHeader.tsx";
import { SettingsNav } from "./SettingsNav.tsx";
import { AppearanceSection } from "./sections/AppearanceSection.tsx";
import { AutomationSection } from "./sections/AutomationSection.tsx";
import { DevicesSection } from "./sections/DevicesSection.tsx";
import { FeaturesSection } from "./sections/FeaturesSection.tsx";
import { McpSection } from "./sections/McpSection.tsx";
import { ModelsSection } from "./sections/ModelsSection.tsx";
import { PresetsSection } from "./sections/PresetsSection.tsx";
import { ProvidersSection } from "./sections/ProvidersSection.tsx";
import type { SettingsSection } from "./settingsIndex.ts";
import type { DraftGroup, OpenForm } from "./settingsSave.ts";

/** Each draft names what it reads and writes; the rest is for sections that save on their own. */
export interface SettingsProps
  extends AppearanceSource,
    ChannelSource,
    DecisionSource,
    FeatureSource,
    KeepaliveSource,
    McpSource,
    QuotaSource,
    SessionOverrideSource,
    TierSource,
    UltraSource {
  /** Embedded presentation keeps the native draft/controller but lets another shell own navigation and appearance. */
  presentation?: {
    header: (query: () => string, setQuery: (value: string) => void) => JSX.Element;
    appearance: () => JSX.Element;
  };
  section: SettingsSection;
  onSection: (section: SettingsSection) => void;
  onDirtyChange?: (dirty: boolean) => void;
  systemHealth?: SystemHealthInfo | null;
  automations?: Automations;
  /** The folder that a new automation starts with. */
  defaultWorkspaceRoot?: string;
  providers: ProviderStatus[];
  onRecheck: (id: string) => Promise<void>;
  onSaveProvider: (provider: ProviderSave) => Promise<string>;
  deleteProvider?: (providerId: string, force: boolean) => Promise<ProviderDeleteResult>;
  accountAction?: AccountAction;
  onAccountsChanged?: AccountCardProps["onChanged"];
  /** The models that are offered in the chat and for a tier. */
  availableModels: ModelPoolItem[];
  listModels?: () => Promise<ModelPoolItem[] | ModelListResponse>;
  setModelEnabled?: (providerId: string, modelId: string, enabled: boolean) => Promise<void>;
  setProviderContextWindow?: (providerId: string, contextWindow: number | null) => Promise<void>;
  setModelContextWindow?: (providerId: string, modelId: string, contextWindow: number | null) => Promise<void>;
  setModelMaxOutput?: (providerId: string, modelId: string, tokens: number | null) => Promise<void>;
  globalMaxOutputTokens?: number | null;
  setGlobalMaxOutput?: (tokens: number | null) => Promise<void>;
  globalContextWindow?: number;
  onSaveGlobalContextWindow?: (tokens: number | null) => Promise<void>;
  devices?: DevicesProps & { canManage: boolean; deviceId?: string; scopes: string[] };
  logout?: JSX.Element;
}

function formGroup(label: string, form: () => OpenForm | undefined): DraftGroup {
  const run = async () => {
    throw new Error(t("This form is saved on its own: use “Save and check” in the form"));
  };
  return {
    dirtyLabels: () => (form() ? [label] : []),
    saveItems: () => (form() ? [{ key: "form", label, run }] : []),
    discard: () => form()?.close(),
  };
}

/** The drafts belong to the page, so that a change of the section keeps them. One bar saves them all. */
export function Settings(props: SettingsProps) {
  const [query, setQuery] = createSignal("");
  const appearance = createAppearanceDraft(props, !!props.presentation);
  const decision = createDecisionDraft(props);
  const tiers = createTierDraft(props);
  const ultra = createUltraDraft(props);
  const features = createFeatureDraft(props);
  const contextWindow = createTokenLimitDraft({
    key: "global_context_window",
    label: t("Global default of the context limit"),
    parse: parseContextWindowInput,
    standard: 256_000,
    saved: () => props.globalContextWindow,
    save: () => props.onSaveGlobalContextWindow,
  });
  const maxOutput = createTokenLimitDraft({
    key: "default_max_output_tokens",
    label: t("Global default of the output limit"),
    parse: parseOutputLimitInput,
    saved: () => props.globalMaxOutputTokens,
    save: () => props.setGlobalMaxOutput,
  });
  const overrides = createSessionOverrideDraft(props);
  /** Single fields: the limits of the models and the switches of the account pools. */
  const fields = createFieldDrafts();
  const mcp = createMcpDraft(props);
  const channel = createChannelDraft(props);
  const keepalive = createKeepaliveDraft(props);
  const quota = createQuotaDraft(props);
  const [providerForm, setProviderForm] = createSignal<OpenForm>();

  const bar = createSaveBar([
    appearance,
    decision,
    tiers,
    ultra,
    features,
    contextWindow,
    maxOutput,
    overrides,
    fields,
    mcp,
    channel,
    keepalive,
    quota,
    formGroup(t("Form of the provider"), providerForm),
  ]);
  createEffect(() => props.onDirtyChange?.(bar.dirtyLabels().length > 0));

  const { saving } = bar;
  // Another language needs a new start of the page. That waits until every draft is saved.
  createEffect(() => {
    if (languagePref() !== language && !saving() && !bar.dirtyLabels().length) window.location.reload();
  });
  const openProviders = () => props.onSection("providers");
  return (
    <div class="settings">
      <Show when={!props.presentation}>
        <SettingsNav section={props.section} onSection={props.onSection} mobile />
      </Show>
      <div class="settings-body">
        <div
          class="settings-scroll"
          ref={(el) =>
            createEffect(() => {
              if (props.section) el.scrollTop = 0;
            })
          }
        >
          <div class="settings-inner">
            <Show
              when={props.presentation}
              fallback={<SettingsHeader section={props.section} query={query()} onQuery={setQuery} />}
            >
              {(presentation) => presentation().header(query, setQuery)}
            </Show>
            <Show when={!props.presentation}>
              <SettingsSearchResults
                section={props.section}
                query={query()}
                onQuery={setQuery}
                onSection={props.onSection}
              />
            </Show>
            <Show when={props.section === "features"}>
              <PresetsSection
                features={features}
                systemHealth={props.systemHealth}
                onOpenAdvanced={() => props.onSection("advanced")}
              />
            </Show>
            <Show when={props.section === "advanced"}>
              <FeaturesSection
                query={query()}
                features={features}
                contextWindow={contextWindow}
                maxOutput={maxOutput}
                overrides={overrides}
                keepalive={keepalive}
                models={props.availableModels}
                saving={saving()}
              />
            </Show>
            <Show when={props.section === "tiers"}>
              <ModelsSection
                tiers={tiers}
                savedTiers={props.tiers}
                ultra={ultra}
                ultraLocked={saving() || features.unsupported() || !ultra.canSave()}
                providers={props.providers}
                pool={props.availableModels}
                saving={saving()}
                onConfigureProviders={openProviders}
                onRecheckProvider={props.onRecheck}
                listModels={props.listModels}
                setModelEnabled={props.setModelEnabled}
                setProviderContextWindow={props.setProviderContextWindow}
                setModelContextWindow={props.setModelContextWindow}
                setModelMaxOutput={props.setModelMaxOutput}
                keepalive={keepalive}
                fields={fields}
              />
            </Show>
            <Show when={props.section === "decision"}>
              <AutomationSection
                automations={props.automations}
                workspaceRoot={props.defaultWorkspaceRoot}
                providers={props.providers}
                pool={props.availableModels}
                quota={quota}
                decision={decision}
                saving={saving()}
                onConfigureProviders={openProviders}
                onRecheckProvider={props.onRecheck}
              />
            </Show>
            <Show when={props.section === "providers"}>
              <ProvidersSection
                providers={props.providers}
                accountAction={props.accountAction}
                onAccountsChanged={props.onAccountsChanged}
                fields={fields}
                channel={channel}
                canManage={props.canManage ?? false}
                saving={saving()}
                onRecheck={props.onRecheck}
                onUnsavedForm={setProviderForm}
                onSaveProvider={props.onSaveProvider}
                onDeleteProvider={props.deleteProvider}
              />
            </Show>
            <Show when={props.section === "mcp"}>
              <McpSection canManage={props.canManage ?? false} mcp={mcp} saving={saving()} />
            </Show>
            <Show when={props.section === "devices" && props.devices}>
              {(devices) => (
                <DevicesSection
                  devices={devices()}
                  logoutSlot={
                    <Show when={props.logout}>
                      <SettingsRow
                        title={t("Log out on this device")}
                        desc={t(
                          "Revoke the login of this device and disconnect it. To use it again, log in or pair it again.",
                        )}
                      >
                        {props.logout}
                      </SettingsRow>
                    </Show>
                  }
                />
              )}
            </Show>
            <Show when={props.section === "appearance"}>
              <AppearanceSection
                appearance={appearance}
                externalTheme={!!props.presentation}
                externalAppearance={props.presentation?.appearance}
              />
            </Show>
          </div>
        </div>
        <SaveBar bar={bar} />
      </div>
    </div>
  );
}
