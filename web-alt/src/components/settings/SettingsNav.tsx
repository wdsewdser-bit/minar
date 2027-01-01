import { createEffect, For, type JSX, Show } from 'solid-js'
import { bi } from '../../theme/i18n.ts'
import { Icon } from '../Icon.tsx'
import {
  ADVANCED_SECTIONS,
  BASIC_SECTIONS,
  type SettingsSection,
  type SettingsSectionMeta,
} from './types.ts'

export interface SettingsNavProps {
  readonly section: SettingsSection
  readonly onSection: (next: SettingsSection) => void
  readonly compact?: boolean
}

function RailNavItem(props: {
  readonly item: SettingsSectionMeta
  readonly active: boolean
  readonly onPress: () => void
}): JSX.Element {
  return (
    <button
      type="button"
      role="tab"
      aria-selected={props.active}
      data-testid={`settings-nav-${props.item.id}`}
      onClick={() => props.onPress()}
      class={`flex h-8 w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 text-left text-[13px] transition-colors ${
        props.active
          ? 'bg-press-frame font-medium text-title'
          : 'text-ink hover:bg-hover-frame hover:text-title'
      }`}
    >
      <Icon name={props.item.icon} size={15} class={props.active ? 'text-title' : 'text-muted'} />
      <span class="truncate">{props.item.title}</span>
    </button>
  )
}

function CompactPillItem(props: {
  readonly item: SettingsSectionMeta
  readonly active: boolean
  readonly onPress: () => void
}): JSX.Element {
  return (
    <button
      type="button"
      role="tab"
      aria-selected={props.active}
      data-testid={`settings-nav-${props.item.id}`}
      onClick={() => props.onPress()}
      class={`inline-flex h-11 shrink-0 cursor-pointer items-center gap-1.5 rounded-full border px-2.5 text-[12px] transition-colors ${
        props.active
          ? 'border-line bg-press-paper font-medium text-title'
          : 'border-transparent text-ink hover:bg-hover-paper hover:text-title'
      }`}
    >
      <Icon name={props.item.icon} size={14} class={props.active ? 'text-title' : 'text-muted'} />
      <span>{props.item.title}</span>
    </button>
  )
}

export function SettingsNav(props: SettingsNavProps): JSX.Element {
  return (
    <Show
      when={props.compact}
      fallback={
        <div
          role="tablist"
          aria-label={bi('Settings navigation', '设置导航')}
          class="flex w-full flex-col gap-0.5"
        >
          <For each={BASIC_SECTIONS}>
            {(item) => (
              <RailNavItem
                item={item}
                active={props.section === item.id}
                onPress={() => props.onSection(item.id)}
              />
            )}
          </For>
          <div class="px-2.5 pt-3.5 pb-1 text-[11px] font-medium text-muted">
            {bi('Advanced', '高级')}
          </div>
          <For each={ADVANCED_SECTIONS}>
            {(item) => (
              <RailNavItem
                item={item}
                active={props.section === item.id}
                onPress={() => props.onSection(item.id)}
              />
            )}
          </For>
        </div>
      }
    >
      <div
        role="tablist"
        aria-label={bi('Settings navigation', '设置导航')}
        class="flex w-full min-w-0 max-w-full shrink-0 items-center gap-1 overflow-x-auto px-3 py-1"
        ref={(el) =>
          createEffect(() => {
            const key = props.section
            requestAnimationFrame(() =>
              el
                .querySelector(`[data-testid="settings-nav-${key}"]`)
                ?.scrollIntoView({ block: 'nearest', inline: 'nearest' }),
            )
          })
        }
      >
        <For each={BASIC_SECTIONS}>
          {(item) => (
            <CompactPillItem
              item={item}
              active={props.section === item.id}
              onPress={() => props.onSection(item.id)}
            />
          )}
        </For>
        <div class="mx-1 h-4 w-px shrink-0 bg-line" />
        <For each={ADVANCED_SECTIONS}>
          {(item) => (
            <CompactPillItem
              item={item}
              active={props.section === item.id}
              onPress={() => props.onSection(item.id)}
            />
          )}
        </For>
      </div>
    </Show>
  )
}
