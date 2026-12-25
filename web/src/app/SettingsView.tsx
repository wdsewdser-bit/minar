import { LogoutButton } from "../features/auth/LogoutButton.tsx";
import { Settings } from "../features/settings/Settings.tsx";
import { t } from "../i18n/translate.ts";
import { providerReason } from "../lib/text.ts";
import { buildTierSetParams } from "../state/features.ts";
import { useApp } from "./context.ts";

/** The settings page, joined to the server. */
export function SettingsView() {
  const {
    activeArchived,
    activeSession,
    authSession,
    automations,
    bootstrap,
    canManage,
    client,
    composer,
    composerDrafts,
    createPair,
    dispatch,
    listDevices,
    logoutFromSettings,
    ready,
    recheckProvider,
    revokeDevice,
    running,
    safeRpc,
    scopes,
    setSettingsDirty,
    setSettingsSection,
    settingsDirty,
    settingsSection,
    state,
    systemHealth,
    usage,
  } = useApp();
  return (
    <fieldset
      class="auth-controls"
      disabled={!ready()}
      data-region="settings"
      title={!ready() ? t("No connection. Waiting for it to come back") : ""}
    >
      <Settings
        section={settingsSection()}
        onSection={setSettingsSection}
        systemHealth={systemHealth()}
        providers={bootstrap.providers()}
        accountAction={(method, params) => client.call(method, params)}
        onAccountsChanged={() => safeRpc(bootstrap.refreshProviders)}
        onRecheck={recheckProvider}
        onSaveProvider={async (provider) => {
          await client.call("provider.save", { provider });
          await bootstrap.refreshProviders();
          const p = bootstrap.providers().find((x) => x.provider_id === provider.id);
          return p
            ? t("Saved. Check: {state} ({reason}), {models} models", {
                state: p.available ? t("reachable") : t("not available"),
                reason: providerReason(p.reason, p.available),
                models: p.models.length,
              })
            : t("Saved. There is no result of a check yet");
        }}
        tiers={state().tiers}
        automations={automations}
        defaultWorkspaceRoot={activeSession()?.workspacePath}
        ultraDefaultTiers={bootstrap.ultraDefaultTiers()}
        onSaveUltraDefaultTiers={async (tiers) => {
          await client.mutate("features.set", { scope: "machine", ultra_default_tiers: tiers });
          bootstrap.setUltraDefaultTiers(tiers);
        }}
        availableModels={state().availableModels}
        features={state().features}
        activePreset={state().activePreset}
        advertisedMethods={state().connection.advertisedMethods}
        unsupportedMethods={state().connection.unsupportedMethods}
        loadClaudeChannel={async () => (await client.call("claude.channel.get")).channel}
        saveClaudeChannel={async (channel) => {
          const saved = await client.call("claude.channel.set", { channel });
          void safeRpc(bootstrap.refreshProviders);
          return saved.channel;
        }}
        loadCacheKeepalive={async () => (await client.call("cache.keepalive.get")).config}
        saveCacheKeepalive={async (config) => (await client.call("cache.keepalive.set", { config })).config}
        loadQuotaAutomation={async () => (await client.call("quota.automation.get")).config}
        saveQuotaAutomation={async (config) => (await client.call("quota.automation.set", { config })).config}
        loadMcp={async () => await client.call("mcp.get")}
        saveMcp={async (config) => await client.call("mcp.set", { config })}
        reconnectMcp={async (server) => await client.call("mcp.reconnect", server ? { server } : {})}
        listModels={async () => await client.call("model.list", { include_disabled: true })}
        setModelEnabled={async (provider_id, model_id, enabled) => {
          await client.call("model.set_enabled", { provider_id, model_id, enabled });
          await bootstrap.refreshProviders();
        }}
        setProviderContextWindow={async (provider_id, context_window) => {
          await client.call("provider.set_context_window", { provider_id, context_window });
          await bootstrap.refreshProviders();
          await usage.readUsage();
        }}
        setModelContextWindow={async (provider_id, model_id, context_window) => {
          await client.call("model.set_enabled", { provider_id, model_id, override: { context_window } });
          await bootstrap.refreshProviders();
          await usage.readUsage();
        }}
        setModelMaxOutput={async (provider_id, model_id, max_output_tokens) => {
          await client.call("model.set_enabled", {
            provider_id,
            model_id,
            override: { max_output_tokens },
          });
          await bootstrap.refreshProviders();
        }}
        globalMaxOutputTokens={bootstrap.globalMaxOutputTokens()}
        setGlobalMaxOutput={async (tokens) => {
          await client.mutate("features.set", { scope: "machine", default_max_output_tokens: tokens });
          bootstrap.setGlobalMaxOutputTokens(tokens);
          await bootstrap.refreshProviders();
        }}
        globalContextWindow={bootstrap.globalContextWindow()}
        onSaveGlobalContextWindow={async (tokens) => {
          await client.mutate("features.set", { scope: "machine", global_context_window: tokens });
          bootstrap.setGlobalContextWindow(tokens ?? 256_000);
          void safeRpc(() => usage.readUsage());
        }}
        deleteProvider={async (providerId, force) => {
          const r = await client.call("provider.delete", { provider_id: providerId, force });
          if (r.deleted) await bootstrap.refreshProviders();
          return r;
        }}
        deleteDecisionKey={async (keyId) => {
          const s = await client.call("decision.key.delete", { key_id: keyId });
          bootstrap.setAutoConfig(s);
          return s;
        }}
        loadDecision={async () => {
          const s = await client.call("decision.get");
          bootstrap.setAutoConfig(s);
          return s;
        }}
        saveDecision={async (config, api_key) => {
          const s = await client.call("decision.set", { config, api_key });
          bootstrap.setAutoConfig(s);
          return s;
        }}
        workspaceId={activeSession()?.workspaceId}
        loadProjectTiers={
          ready()
            ? async (workspaceId) => {
                const { project_tiers } = await client.call("tier.list", { workspace_id: workspaceId });
                if (!project_tiers) throw new Error("project tiers unavailable");
                return project_tiers;
              }
            : undefined
        }
        onSaveTier={async (scope, binding, workspaceId) => {
          await client.mutate("tier.set", buildTierSetParams(scope, binding, workspaceId));
          if (scope === "machine")
            dispatch({
              type: "tiers.updated",
              tiers: state().tiers.map((t) => (t.tier === binding.tier ? binding : t)),
            });
        }}
        session={
          activeSession()
            ? {
                id: activeSession()!.session_id,
                title: activeSession()!.title,
                editable:
                  ready() && !activeArchived() && !running() && !composer.sending() && scopes().includes("send"),
              }
            : undefined
        }
        loadSessionOverrides={async (id) => (await client.call("features.get", { scope: "session", id })).features}
        saveSessionOverrides={async (id, patch) => {
          await client.mutate("features.set", { scope: "session", id, patch });
        }}
        onSaveFeatures={async (req, next) => {
          if (req.kind === "preset")
            await client.mutate(
              "features.set",
              { scope: "machine", preset: req.preset },
              { dedupeKey: `features.set:preset:${req.preset}` },
            );
          else await client.mutate("features.set", { scope: "machine", patch: req.patch });
          dispatch(
            req.kind === "preset"
              ? { type: "features.updated", features: next, activePreset: req.preset }
              : { type: "features.updated", features: next },
          );
        }}
        canManage={canManage()}
        onDirtyChange={setSettingsDirty}
        devices={{
          connected: state().connection.status === "connected",
          createPair,
          listDevices,
          revokeDevice,
          onNotice: (message) => dispatch({ type: "notice.push", message }),
          canManage: canManage(),
          deviceId: state().connection.device?.id,
          scopes: scopes(),
        }}
        localDrafts={
          ready()
            ? {
                enabled: composerDrafts.localEnabled(),
                set: (enabled) => composerDrafts.enableLocal(enabled),
              }
            : undefined
        }
        logout={
          authSession() ? (
            <LogoutButton ready={ready()} unsaved={settingsDirty()} onLogout={logoutFromSettings} />
          ) : undefined
        }
      />
    </fieldset>
  );
}
