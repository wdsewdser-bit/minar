// Use the original provider and account controls in the alternate settings
// shell. Only adapt the local controller, leaving all drafts and confirmation
// flows in stock Settings.
import type { SettingsProps } from '../../../../web/src/features/settings/Settings.tsx'
import type { MinarController } from '../../kernel/store.ts'
import { t } from '../../protocol/i18n/translate.ts'
import { providerReason } from '../../protocol/lib/text.ts'
import type { RpcMethod } from '../../protocol/rpc/methods.ts'

type ProviderProps = Pick<
  SettingsProps,
  | 'providers'
  | 'onRecheck'
  | 'onSaveProvider'
  | 'deleteProvider'
  | 'accountAction'
  | 'onAccountsChanged'
  | 'loadClaudeChannel'
  | 'saveClaudeChannel'
>

type ProviderController = Pick<
  MinarController,
  | 'providers'
  | 'canCall'
  | 'checkProvider'
  | 'saveProvider'
  | 'deleteProvider'
  | 'accountAction'
  | 'refreshProviders'
  | 'loadClaudeChannel'
  | 'saveClaudeChannel'
>

export function createProviderProps(controller: ProviderController): ProviderProps {
  // The server is authoritative. A stale form cannot dispatch a privileged
  // operation after reconnecting without the manage scope or advertised method.
  const manage = (method: RpcMethod) => controller.canCall(method, 'manage')
  const requireMethod = (method: RpcMethod) => {
    if (!manage(method)) throw new Error('FORBIDDEN_OR_UNSUPPORTED_METHOD')
  }

  const deleteProvider: NonNullable<ProviderProps['deleteProvider']> = async (providerId, force) => {
    requireMethod('provider.delete')
    return controller.deleteProvider(providerId, force)
  }

  const accountAction: NonNullable<ProviderProps['accountAction']> = async (method, params) => {
    requireMethod(method)
    return controller.accountAction(method, params)
  }

  const loadClaudeChannel = () => controller.loadClaudeChannel()
  const saveClaudeChannel: NonNullable<ProviderProps['saveClaudeChannel']> = async channel => {
    requireMethod('claude.channel.set')
    return controller.saveClaudeChannel(channel)
  }

  return {
    get providers() {
      return [...controller.providers()]
    },
    onRecheck: async (id) => {
      requireMethod('provider.check')
      await controller.checkProvider(id)
    },
    onSaveProvider: async (provider) => {
      requireMethod('provider.save')
      const previousCatalog = controller.providers()
      const secret = provider.api_key
      const redact = (value: string) => secret ? value.replaceAll(secret, '[redacted]') : value
      try {
        await controller.saveProvider(provider)
      } catch (error) {
        // Never surface the write-only credential, even if a proxy echoes it.
        const message = error instanceof Error ? error.message : String(error)
        if (secret && message.includes(secret)) throw new Error(redact(message))
        throw error
      }
      // The controller refreshes the catalog on success, but a failed refresh
      // must not make an old check look like a fresh result.
      const catalog = controller.providers()
      const p = catalog === previousCatalog ? undefined : catalog.find((item) => item.provider_id === provider.id)
      return p
        ? redact(t('Saved. Check: {state} ({reason}), {models} models', {
            state: p.available ? t('reachable') : t('not available'),
            reason: providerReason(p.reason, p.available),
            models: p.models.length,
          }))
        : t('Saved. There is no result of a check yet')
    },
    get deleteProvider() {
      return manage('provider.delete') ? deleteProvider : undefined
    },
    get accountAction() {
      return controller.canCall('chatgpt.status') || controller.canCall('agy.status') ? accountAction : undefined
    },
    onAccountsChanged: () => controller.refreshProviders(),
    get loadClaudeChannel() {
      return controller.canCall('claude.channel.get', 'read') ? loadClaudeChannel : undefined
    },
    get saveClaudeChannel() {
      return manage('claude.channel.set') ? saveClaudeChannel : undefined
    },
  }
}
