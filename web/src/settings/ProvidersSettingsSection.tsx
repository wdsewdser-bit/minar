import { Show } from "solid-js";
import { AgyLogin, type AgyAction } from "../AgyLogin.tsx";
import { ChatGptLogin, type ChatGptAction } from "../ChatGptLogin.tsx";
import { ClaudeChannelSettings, type createChannelDraft } from "../ClaudeChannelSettings.tsx";
import { ProvidersSection } from "../Providers.tsx";
import type { ProviderStatus } from "../providerCore.ts";
import type { createFieldDrafts } from "../settingsDraft.ts";
import type { ProviderSave } from "../settingsSave.ts";
import type { ProviderDeleteResult } from "../types.ts";

export function ProvidersSettingsSection(props: {
  providers: ProviderStatus[];
  chatgptAction?: ChatGptAction;
  agyAction?: AgyAction;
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
      <Show when={props.chatgptAction}>
        {(action) => (
          <section class="sv2-card sv2-card-embed">
            <ChatGptLogin fields={props.fields} saving={props.saving} action={action()} canManage={props.canManage} />
          </section>
        )}
      </Show>
      <Show when={props.agyAction}>
        {(action) => (
          <section class="sv2-card sv2-card-embed">
            <AgyLogin action={action()} canManage={props.canManage} />
          </section>
        )}
      </Show>
      <Show when={props.hasClaudeChannel}>
        <section class="sv2-card sv2-card-embed">
          <ClaudeChannelSettings state={props.channel} saving={props.saving} canManage={props.canManage} />
        </section>
      </Show>
      <section class="sv2-card sv2-card-embed">
        <div class="sv2-card-head">
          <div>
            <h3 class="sv2-card-title">模型供应商与自定义渠道</h3>
            <p class="sv2-card-sub">检测连通性、配置环境变量或加密凭据、管理手动模型列表与请求参数。</p>
          </div>
        </div>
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
      </section>
    </div>
  );
}
