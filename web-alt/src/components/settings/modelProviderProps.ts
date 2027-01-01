import type { SettingsProps } from '../../../../web/src/features/settings/Settings.tsx'
import type { MinarController } from '../../kernel/store.ts'
import { buildTierSetParams } from '../../protocol/state/features.ts'

/** Live bridge to the stock draft controller; settings retain alt's own presentation shell. */
export type ModelSettingsProps = Pick<
  SettingsProps,
  | 'tiers'
  | 'workspaceId'
  | 'loadProjectTiers'
  | 'onSaveTier'
  | 'advertisedMethods'
  | 'unsupportedMethods'
  | 'availableModels'
  | 'listModels'
  | 'setModelEnabled'
  | 'setProviderContextWindow'
  | 'setModelContextWindow'
  | 'setModelMaxOutput'
  | 'globalMaxOutputTokens'
  | 'setGlobalMaxOutput'
  | 'globalContextWindow'
  | 'onSaveGlobalContextWindow'
  | 'ultraDefaultTiers'
  | 'onSaveUltraDefaultTiers'
  | 'loadCacheKeepalive'
  | 'saveCacheKeepalive'
>

/** Don't copy the store snapshot when creating this adapter: every read is reactive. */
export function createModelProps(controller: MinarController): ModelSettingsProps {
  const canRead = (method: Parameters<MinarController['canCall']>[0]) => controller.canCall(method, 'read')
  const canManage = (method: Parameters<MinarController['canCall']>[0]) => controller.canCall(method, 'manage')
  return {
    get tiers() {
      return [...controller.store.tiers()]
    },
    get workspaceId() {
      const sid = controller.store.activeSessionId()
      return sid ? controller.store.getRawSession(sid)?.workspaceId : undefined
    },
    get advertisedMethods() {
      return [...controller.store.connection().advertisedMethods]
    },
    get unsupportedMethods() {
      const unsupported = controller.store.connection().unsupportedMethods
      return canManage('tier.set') ? unsupported : { ...unsupported, 'tier.set': true }
    },
    get loadProjectTiers(): ModelSettingsProps['loadProjectTiers'] {
      return canRead('tier.list') ? (id) => controller.listProjectTiers(id) : undefined
    },
    onSaveTier: async (scope, binding, id) => {
      if (!canManage('tier.set')) throw new Error('No permission to change tier bindings')
      // Always send null for cleared fallback, including an existing project binding.
      const params = buildTierSetParams(scope, binding, id)
      await controller.saveTier({ ...params, fallback: binding.fallback ?? null })
    },
    get availableModels() {
      return [...controller.store.availableModels()]
    },
    get listModels() {
      return canRead('model.list') ? () => controller.listModels() : undefined
    },
    get setModelEnabled(): ModelSettingsProps['setModelEnabled'] {
      return canManage('model.set_enabled')
        ? (provider_id, model_id, enabled) => controller.setModelEnabled({ provider_id, model_id, enabled })
        : undefined
    },
    get setProviderContextWindow(): ModelSettingsProps['setProviderContextWindow'] {
      return canManage('provider.set_context_window')
        ? (provider, tokens) => controller.setProviderContextWindow(provider, tokens)
        : undefined
    },
    get setModelContextWindow(): ModelSettingsProps['setModelContextWindow'] {
      return canManage('model.set_enabled')
        ? async (provider_id, model_id, context_window) => {
            await controller.setModelEnabled({ provider_id, model_id, override: { context_window } })
            await controller.refreshUsage().catch(() => undefined)
          }
        : undefined
    },
    get setModelMaxOutput(): ModelSettingsProps['setModelMaxOutput'] {
      return canManage('model.set_enabled')
        ? (provider_id, model_id, max_output_tokens) =>
            controller.setModelEnabled({ provider_id, model_id, override: { max_output_tokens } })
        : undefined
    },
    get globalContextWindow() {
      return controller.globalContextWindow()
    },
    get globalMaxOutputTokens() {
      return controller.globalMaxOutputTokens()
    },
    get onSaveGlobalContextWindow(): ModelSettingsProps['onSaveGlobalContextWindow'] {
      return canManage('features.set')
        ? async (global_context_window) => {
            await controller.saveFeatures({ scope: 'machine', global_context_window })
            await controller.refreshUsage().catch(() => undefined)
          }
        : undefined
    },
    get setGlobalMaxOutput(): ModelSettingsProps['setGlobalMaxOutput'] {
      return canManage('features.set')
        ? async (default_max_output_tokens) => {
            await controller.saveFeatures({ scope: 'machine', default_max_output_tokens })
            await controller.refreshProviders().catch(() => undefined)
          }
        : undefined
    },
    get ultraDefaultTiers() {
      return controller.ultraDefaultTiers() ?? undefined
    },
    get onSaveUltraDefaultTiers(): ModelSettingsProps['onSaveUltraDefaultTiers'] {
      return canManage('features.set')
        ? (ultra_default_tiers) => controller.saveFeatures({ scope: 'machine', ultra_default_tiers })
        : undefined
    },
    get loadCacheKeepalive() {
      return canRead('cache.keepalive.get') ? () => controller.loadCacheKeepalive() : undefined
    },
    get saveCacheKeepalive(): ModelSettingsProps['saveCacheKeepalive'] {
      return canManage('cache.keepalive.set') ? (config) => controller.saveCacheKeepalive(config) : undefined
    },
  }
}
