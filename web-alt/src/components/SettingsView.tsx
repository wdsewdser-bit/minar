import { createMemo, createSignal, For, type JSX, mergeProps, Show } from 'solid-js'
import { ConfirmHost } from '../../../web/src/components/ConfirmDialog.tsx'
import { LogoutButton } from '../../../web/src/features/auth/LogoutButton.tsx'
import { Settings, type SettingsProps } from '../../../web/src/features/settings/Settings.tsx'
import { searchSettings as searchStockSettings } from '../../../web/src/features/settings/settingsIndex.ts'
import type { MinarController } from '../kernel/store.ts'
import { bi } from '../theme/i18n.ts'
import { Icon } from './Icon.tsx'
import { EmptyNote, IconBtn } from './Primitives.tsx'
import { createModelProps } from './settings/modelProviderProps.ts'
import { createProviderProps } from './settings/providerProps.ts'
import { createAdvancedProps } from './settings/settingsBridge.ts'
import 'virtual:stock-settings.css'
import './settings/stockSettings.css'
import { AppearanceSettingsSection } from './settings/BasicSections.tsx'
import { SettingsNav, type SettingsNavProps } from './settings/SettingsNav.tsx'
import {
  SETTINGS_SECTIONS,
  type SettingsSection,
  type SettingsSectionMeta,
  searchSettings,
} from './settings/types.ts'

export {
  SETTINGS_SECTIONS,
  SettingsNav,
  type SettingsNavProps,
  type SettingsSection,
  type SettingsSectionMeta,
}

export interface SettingsViewProps {
  readonly controller: MinarController
  readonly section: SettingsSection
  readonly onSection: (s: SettingsSection) => void
  readonly isNarrow?: boolean
  readonly onDirtyChange?: (dirty: boolean) => void
  readonly localDrafts?: SettingsProps['localDrafts']
}

export function SettingsView(props: SettingsViewProps): JSX.Element {
  const [dirty, setDirty] = createSignal(false)
  const controller = props.controller
  const bridge = mergeProps(
    createModelProps(controller),
    createProviderProps(controller),
    createAdvancedProps(controller),
  )
  return (
    <section
      data-testid="settings-view"
      aria-label={bi('Settings', '设置')}
      class="ui-workspace-surface flex min-h-0 flex-1 flex-col"
    >
      <Show when={props.isNarrow}>
        <div class="ui-workspace-surface shrink-0 border-b border-line">
          <SettingsNav section={props.section} onSection={props.onSection} compact />
        </div>
      </Show>
      <div class="alt-stock-settings flex min-h-0 flex-1 flex-col">
        <Settings
          {...bridge}
          section={props.section}
          onSection={props.onSection}
          onDirtyChange={(value) => {
            setDirty(value)
            props.onDirtyChange?.(value)
          }}
          localDrafts={props.localDrafts}
          logout={
            <LogoutButton
              ready={controller.store.connection().status === 'connected'}
              unsaved={dirty()}
              onLogout={() => controller.logout()}
            />
          }
          presentation={{
            header: (query, setQuery) => {
              const hits = createMemo(() => {
                const native = searchSettings(query()).map((hit) => ({ ...hit, keepQuery: false }))
                const stock = searchStockSettings(query()).map((hit, index) => ({
                  id: `stock-${index}`,
                  section: hit.section,
                  label: hit.label,
                  sectionTitle: hit.sub,
                  keepQuery: hit.section === 'advanced',
                }))
                const seen = new Set<string>()
                return [...native, ...stock]
                  .filter((hit) => {
                    const id = `${hit.section}:${hit.label}`
                    if (seen.has(id)) return false
                    seen.add(id)
                    return true
                  })
                  .slice(0, 16)
              })
              return (
                <div class="flex flex-col gap-2.5">
                  <div class="alt-settings-search flex h-8 w-full items-center gap-2 rounded-[6px] border border-line bg-raised px-2.5 focus-within:border-accent">
                    <Icon name="search" size={14} class="text-muted" />
                    <input
                      type="text"
                      value={query()}
                      onInput={(e) => setQuery(e.currentTarget.value)}
                      placeholder={bi('Search settings…', '搜索设置项…')}
                      spellcheck={false}
                      data-testid="settings-search-input"
                      aria-label={bi('Search settings', '搜索设置项')}
                      class="h-full min-w-0 flex-1 border-0 bg-transparent text-[12px] text-title placeholder:text-muted focus:outline-none"
                    />
                    <Show when={query().trim()}>
                      <IconBtn
                        iconName="close"
                        iconSize={12}
                        size="sm"
                        surface="raised"
                        tooltip={bi('Clear search', '清除搜索')}
                        accessibilityLabel={bi('Clear search', '清除搜索')}
                        testID="settings-search-clear"
                        onPress={() => setQuery('')}
                        class="h-[22px] w-[22px]"
                      />
                    </Show>
                  </div>
                  <Show when={query().trim()}>
                    <div data-testid="settings-search-results" class="border-b border-line pb-2.5">
                      <Show
                        when={hits().length}
                        fallback={
                          <EmptyNote
                            label={bi('No matching settings', '无匹配的设置项')}
                            class="py-2"
                          />
                        }
                      >
                        <div class="flex flex-wrap gap-1.5">
                          <For each={hits()}>
                            {(hit) => (
                              <button
                                type="button"
                                data-testid={`settings-jump-${hit.id}`}
                                onClick={() => {
                                  props.onSection(hit.section)
                                  if (!hit.keepQuery) setQuery('')
                                }}
                                class="inline-flex h-[26px] cursor-pointer items-center gap-1.5 rounded-full border border-line bg-raised px-2.5 text-[12px] transition-colors hover:border-accent hover:bg-hover-raised"
                              >
                                <span class="font-medium text-title">{hit.label}</span>
                                <span class="text-[11px] text-muted">{hit.sectionTitle}</span>
                              </button>
                            )}
                          </For>
                        </div>
                      </Show>
                    </div>
                  </Show>
                </div>
              )
            },
            appearance: () => (
              <div class="alt-native-appearance">
                <AppearanceSettingsSection controller={controller} />
              </div>
            ),
          }}
        />
        <ConfirmHost />
      </div>
    </section>
  )
}
