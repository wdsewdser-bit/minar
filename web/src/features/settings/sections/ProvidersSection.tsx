import { For, Show } from "solid-js";
import { SettingsCard } from "../../../components/SettingsCard.tsx";
import type { createFieldDrafts } from "../../../lib/fieldDrafts.ts";
import type { ProviderSave, ProviderStatus } from "../../../rpc/wire.ts";
import type { ProviderDeleteResult } from "../../../types.ts";
import type { AccountAction, AccountCardProps } from "../../providers/AccountPool.tsx";
import { AgyLogin } from "../../providers/AgyLogin.tsx";
import { ChatGptLogin } from "../../providers/ChatGptLogin.tsx";
import { ProvidersSection } from "../../providers/Providers.tsx";
import { ClaudeChannelSettings } from "../cards/ClaudeChannelCard.tsx";
import type { createChannelDraft } from "../drafts/createChannelDraft.ts";

export function ProvidersSettingsSection(props: {
  providers: ProviderStatus[];
  accountAction?: AccountAction;
  onAccountsChanged?: AccountCardProps["onChanged"];
  fields: ReturnType<typeof createFieldDrafts>;
  channel: ReturnType<typeof createChannelDraft>;
  hasClaudeChannel: boolean;
  canManage: boolean;
  saving: boolean;
  checkBusy: string;
  checkError: string;
  onRecheck: (id: string) => void;
  onDirtyChange: (dirty: boolean) => void;
  onSaveProvider: (provider: ProviderSave) => Promise<string>;
  onDeleteProvider?: (providerId: string, force: boolean) => Promise<ProviderDeleteResult>;
}) {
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
      <Show when={props.hasClaudeChannel}>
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
          onRecheck={props.onRecheck}
          busyId={props.checkBusy}
          checkError={props.checkError}
          canManage={props.canManage}
          onDirtyChange={props.onDirtyChange}
          onSave={props.onSaveProvider}
          onDelete={props.onDeleteProvider}
        />
      </SettingsCard>
    </div>
  );
}
