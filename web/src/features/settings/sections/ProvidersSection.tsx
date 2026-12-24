import { createSignal, For, Show } from "solid-js";
import { SettingsCard } from "../../../components/SettingsCard.tsx";
import { errorText } from "../../../lib/errors.ts";
import type { FieldDrafts } from "../../../lib/fieldDrafts.ts";
import type { ProviderSave, ProviderStatus } from "../../../rpc/wire.ts";
import type { ProviderDeleteResult } from "../../../types.ts";
import type { AccountAction, AccountCardProps } from "../../providers/AccountPool.tsx";
import { AgyLogin } from "../../providers/AgyLogin.tsx";
import { ChatGptLogin } from "../../providers/ChatGptLogin.tsx";
import { ProvidersSection } from "../../providers/Providers.tsx";
import { ClaudeChannelSettings } from "../cards/ClaudeChannelCard.tsx";
import type { ChannelDraft } from "../drafts/createChannelDraft.ts";
import { type OpenForm, saveSetting } from "../settingsSave.ts";

export function ProvidersSettingsSection(props: {
  providers: ProviderStatus[];
  accountAction?: AccountAction;
  onAccountsChanged?: AccountCardProps["onChanged"];
  fields: FieldDrafts;
  channel: ChannelDraft;
  canManage: boolean;
  saving: boolean;
  onRecheck: (id: string) => Promise<void>;
  onUnsavedForm: (form?: OpenForm) => void;
  onSaveProvider: (provider: ProviderSave) => Promise<string>;
  onDeleteProvider?: (providerId: string, force: boolean) => Promise<ProviderDeleteResult>;
}) {
  const [checking, setChecking] = createSignal("");
  const [checkError, setCheckError] = createSignal("");
  const recheck = async (id: string) => {
    setChecking(id);
    setCheckError("");
    try {
      await props.onRecheck(id);
    } catch (error) {
      setCheckError(errorText(error));
    } finally {
      setChecking("");
    }
  };
  return (
    <div class="settings-v2-stack">
      <Show when={props.accountAction}>
        {(action) => (
          <For each={[ChatGptLogin, AgyLogin]}>
            {(Card) => (
              <Card
                action={action()}
                onChanged={props.onAccountsChanged}
                fields={props.fields}
                saving={props.saving}
                canManage={props.canManage}
              />
            )}
          </For>
        )}
      </Show>
      <Show when={props.channel.available()}>
        <section class="sv2-card sv2-card-embed">
          <ClaudeChannelSettings state={props.channel} saving={props.saving} canManage={props.canManage} />
        </section>
      </Show>
      <SettingsCard
        title="模型供应商与自定义渠道"
        sub="检测连通性、配置环境变量或加密凭据、管理手动模型列表与请求参数。"
        embed
      >
        <ProvidersSection
          items={props.providers}
          onRecheck={(id) => void recheck(id)}
          busyId={checking()}
          checkError={checkError()}
          canManage={props.canManage}
          onUnsavedForm={props.onUnsavedForm}
          onSave={(provider) => saveSetting("provider", () => props.onSaveProvider(provider))}
          onDelete={props.onDeleteProvider}
        />
      </SettingsCard>
    </div>
  );
}
