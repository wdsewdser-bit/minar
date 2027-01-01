import { createMemo, createSignal, For, type JSX, Show } from 'solid-js'
import type { MinarController } from '../kernel/store.ts'
import { Icon } from './Icon.tsx'
import { EmptyNote, IconBtn } from './Primitives.tsx'
import {
  DecisionAutomationSection,
  FeaturesAdvancedSection,
  McpSettingsSection,
} from './settings/AdvancedSections.tsx'
import {
  AppearanceSettingsSection,
  DevicesSection,
  PresetsSection,
  ProvidersSection,
  TiersSection,
} from './settings/BasicSections.tsx'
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
}

export function SettingsView(props: SettingsViewProps): JSX.Element {
  const [query, setQuery] = createSignal('')
  const searchHits = createMemo(() => searchSettings(query()))
  const hasQuery = createMemo(() => query().trim().length > 0)

  return (
    <section
      data-testid="settings-view"
      aria-label="设置"
      class="ui-workspace-surface flex min-h-0 flex-1 flex-col"
    >
      <Show when={props.isNarrow}>
        <div class="ui-workspace-surface shrink-0 border-b border-line">
          <SettingsNav section={props.section} onSection={props.onSection} compact />
        </div>
      </Show>

      <div class="min-h-0 flex-1 overflow-y-auto px-4 pt-5 pb-8 sm:px-7">
        <div class="mx-auto flex w-full max-w-[720px] flex-col gap-5">
          {/* Quiet Top Search Bar */}
          <div class="flex flex-col gap-2.5">
            <div class="flex h-8 w-full items-center gap-2 rounded-[6px] border border-line bg-raised px-2.5 focus-within:border-accent">
              <Icon name="search" size={14} class="text-muted" />
              <input
                type="text"
                value={query()}
                onInput={(e) => setQuery(e.currentTarget.value)}
                placeholder="搜索设置项…"
                spellcheck={false}
                data-testid="settings-search-input"
                aria-label="搜索设置项"
                class="h-full min-w-0 flex-1 border-0 bg-transparent text-[12px] text-title placeholder:text-muted focus:outline-none"
              />
              <Show when={hasQuery()}>
                <IconBtn
                  iconName="close"
                  iconSize={12}
                  size="sm"
                  surface="raised"
                  tooltip="清除搜索"
                  accessibilityLabel="清除搜索"
                  testID="settings-search-clear"
                  onPress={() => setQuery('')}
                  class="h-[22px] w-[22px]"
                />
              </Show>
            </div>

            <Show when={hasQuery()}>
              <div data-testid="settings-search-results" class="border-b border-line pb-2.5">
                <Show
                  when={searchHits().length > 0}
                  fallback={<EmptyNote label="无匹配设置项" class="py-2" />}
                >
                  <div class="flex flex-wrap gap-1.5">
                    <For each={searchHits()}>
                      {(hit) => (
                        <button
                          type="button"
                          data-testid={`settings-jump-${hit.id}`}
                          onClick={() => {
                            props.onSection(hit.section)
                            setQuery('')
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

          <Show when={props.section === 'features'}>
            <PresetsSection controller={props.controller} />
          </Show>
          <Show when={props.section === 'tiers'}>
            <TiersSection controller={props.controller} />
          </Show>
          <Show when={props.section === 'providers'}>
            <ProvidersSection controller={props.controller} />
          </Show>
          <Show when={props.section === 'devices'}>
            <DevicesSection controller={props.controller} />
          </Show>
          <Show when={props.section === 'appearance'}>
            <AppearanceSettingsSection controller={props.controller} />
          </Show>
          <Show when={props.section === 'advanced'}>
            <FeaturesAdvancedSection controller={props.controller} />
          </Show>
          <Show when={props.section === 'decision'}>
            <DecisionAutomationSection controller={props.controller} />
          </Show>
          <Show when={props.section === 'mcp'}>
            <McpSettingsSection controller={props.controller} />
          </Show>
        </div>
      </div>
    </section>
  )
}
