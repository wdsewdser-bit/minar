import { createSignal } from 'solid-js'
import type { MinarController } from '../../kernel/store.ts'
import type { SettingsProps } from '../../../../web/src/features/settings/Settings.tsx'
import type { Automations } from '../../../../web/src/features/automations/createAutomations.ts'
import { createBusy } from '../../../../web/src/lib/busy.ts'
import { normalizeSystemHealth } from '../../../../web/src/features/usage/systemHealth.ts'
import { errorMessage } from './types.ts'

// Use the existing alt controller; no second RPC client, no independent settings state.
function automationBridge(c: MinarController): Automations {
  const [loading, setLoading] = createSignal(false)
  const [error, setError] = createSignal('')
  const { busy, runBusy } = createBusy()
  const notice = (message: string) => c.store.dispatch({ type: 'notice.push', message })
  const available = () =>
    c.store.connection().status === 'connected' && c.canCall('automation.list')
  const refresh = async () => {
    if (!available() || loading()) return
    setLoading(true)
    try {
      await c.refreshAutomations()
      setError('')
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setLoading(false)
    }
  }
  const items = () => [...c.automations()]
  return {
    available,
    items,
    enabledCount: () => items().filter((item) => item.enabled).length,
    loading,
    error,
    busy,
    can: (action) => c.canCall(`automation.${action}`, 'manage'),
    load: () => {
      void refresh()
    },
    refresh,
    save: async (input) =>
      (await runBusy(`save:${input.id ?? 'new'}`, async () => {
        try {
          await c.saveAutomation(input)
          notice('Scheduled task saved')
          return true
        } catch (err) {
          setError(errorMessage(err))
          return false
        }
      })) ?? false,
    remove: (id) =>
      runBusy(`delete:${id}`, async () => {
        try {
          await c.deleteAutomation(id)
          notice('Scheduled task deleted')
        } catch (err) {
          setError(errorMessage(err))
        }
      }),
    run: (id) =>
      runBusy(`run:${id}`, async () => {
        try {
          const r = await c.runAutomation(id)
          notice(`Started: ${r.session_id}`)
        } catch (err) {
          setError(errorMessage(err))
        }
      }),
  }
}
export function createAdvancedProps(
  c: MinarController,
): Pick<
  SettingsProps,
  | 'systemHealth'
  | 'automations'
  | 'defaultWorkspaceRoot'
  | 'features'
  | 'activePreset'
  | 'advertisedMethods'
  | 'unsupportedMethods'
  | 'onSaveFeatures'
  | 'session'
  | 'loadSessionOverrides'
  | 'saveSessionOverrides'
  | 'loadDecision'
  | 'saveDecision'
  | 'deleteDecisionKey'
  | 'loadQuotaAutomation'
  | 'saveQuotaAutomation'
  | 'loadMcp'
  | 'saveMcp'
  | 'reconnectMcp'
  | 'canManage'
  | 'devices'
> {
  const manage = (method: Parameters<MinarController['canCall']>[0]) => c.canCall(method, 'manage')
  const read = (method: Parameters<MinarController['canCall']>[0]) => c.canCall(method, 'read')
  const active = () => {
    const id = c.store.activeSessionId()
    return id ? c.store.session(id).meta() : undefined
  }
  return {
    get systemHealth() {
      return normalizeSystemHealth(c.systemHealth())
    },
    automations: automationBridge(c),
    get defaultWorkspaceRoot() {
      return active()?.workspacePath
    },
    get features() {
      return c.store.features()
    },
    get activePreset() {
      return c.store.activePreset() ?? null
    },
    get advertisedMethods() {
      return c.store.connection().advertisedMethods
    },
    get unsupportedMethods() {
      return {
        ...c.store.connection().unsupportedMethods,
        ...(!manage('features.set') ? { 'features.set': true } : {}),
        ...(!manage('tier.set') ? { 'tier.set': true } : {}),
      }
    },
    onSaveFeatures: async (req) => {
      if (!manage('features.set')) throw new Error('FORBIDDEN_OR_UNSUPPORTED_METHOD')
      await c.saveFeatures(
        req.kind === 'preset'
          ? { scope: 'machine', preset: req.preset }
          : { scope: 'machine', patch: req.patch },
      )
    },
    get session() {
      const s = active()
      return s
        ? {
            id: s.session_id,
            title: s.title,
            editable:
              c.store.connection().status === 'connected' &&
              !s.archived &&
              !s.activeRunId &&
              !c.sending() &&
              !!c.store.connection().device?.scopes.includes('send'),
          }
        : undefined
    },
    get loadSessionOverrides() {
      return read('features.get')
        ? async (id: string) => (await c.loadFeatures('session', id)).features
        : undefined
    },
    get saveSessionOverrides(): SettingsProps['saveSessionOverrides'] {
      return c.canCall('features.set', 'send')
        ? (id, patch) => c.saveFeatures({ scope: 'session', id, patch })
        : undefined
    },
    get loadDecision() {
      return read('decision.get') ? () => c.loadDecision() : undefined
    },
    get saveDecision(): SettingsProps['saveDecision'] {
      return manage('decision.set') ? (config, key) => c.saveDecision(config, key) : undefined
    },
    get deleteDecisionKey() {
      return manage('decision.key.delete') ? (id: string) => c.deleteDecisionKey(id) : undefined
    },
    get loadQuotaAutomation() {
      return read('quota.automation.get') ? () => c.loadQuotaAutomation() : undefined
    },
    get saveQuotaAutomation(): SettingsProps['saveQuotaAutomation'] {
      return manage('quota.automation.set') ? (config) => c.saveQuotaAutomation(config) : undefined
    },
    get loadMcp() {
      return read('mcp.get') ? () => c.loadMcp() : undefined
    },
    get saveMcp(): SettingsProps['saveMcp'] {
      return manage('mcp.set') ? (config) => c.saveMcp(config) : undefined
    },
    get reconnectMcp(): SettingsProps['reconnectMcp'] {
      return manage('mcp.reconnect') ? (server) => c.reconnectMcp(server) : undefined
    },
    get canManage() {
      return c.canManage()
    },
    get devices() {
      return {
        connected: c.store.connection().status === 'connected',
        canManage: c.canManage(),
        deviceId: c.store.connection().device?.id,
        scopes: c.store.connection().device?.scopes ?? [],
        createPair: () => c.createPair('Phone', ['read', 'send', 'approve', 'exec']),
        listDevices: () => c.listDevices(),
        revokeDevice: (id: string) => c.revokeDevice(id),
        onNotice: (message: string) => c.store.dispatch({ type: 'notice.push', message }),
      }
    },
  }
}
