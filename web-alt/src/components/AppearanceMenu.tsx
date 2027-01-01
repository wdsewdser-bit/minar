import { createMemo, createSignal, For, type JSX, Show } from 'solid-js'
import { bi } from '../theme/i18n.ts'
import { getPaletteTokens, MODES, PALETTES, PROSE_FONTS } from '../theme/tokens.ts'
import { STATUSLINE_DENSITIES, useTheme } from '../theme/useTheme.tsx'
import { Icon } from './Icon.tsx'
import { PopoverBox, SegmentedControl, ToggleSwitch, WithTooltip } from './Primitives.tsx'

export function AppearanceMenu(): JSX.Element {
  const theme = useTheme()
  const [open, setOpen] = createSignal(false)

  const currentPaletteName = createMemo(
    () => PALETTES.find((item) => item.id === theme.palette())?.name ?? 'Claude',
  )

  return (
    <PopoverBox
      open={open()}
      onOpenChange={setOpen}
      placement="top-start"
      width={256}
      contentClass="flex flex-col gap-3 p-3"
      trigger={
        <WithTooltip text={open() ? undefined : bi('Appearance', '外观')}>
          <button
            type="button"
            data-testid="appearance-trigger"
            aria-label={bi(`Appearance: ${currentPaletteName()}`, `外观：${currentPaletteName()}`)}
            aria-expanded={open()}
            class={`inline-flex h-7 cursor-pointer items-center gap-1.5 rounded-[7px] px-2 text-[12px] font-medium transition-colors select-none ${
              open()
                ? 'bg-press-frame text-title'
                : 'text-muted hover:bg-hover-frame hover:text-title'
            }`}
          >
            <span class="h-2 w-2 shrink-0 rounded-full bg-solid" />
            <span>{currentPaletteName()}</span>
          </button>
        </WithTooltip>
      }
    >
      <div class="flex flex-col gap-1.5">
        <span class="text-[12px] font-medium text-muted">{bi('Visual style', '视觉风格')}</span>
        <fieldset
          aria-label={bi('Visual style', '视觉风格')}
          class="m-0 grid grid-cols-2 gap-2 border-0 p-0"
        >
          <For each={PALETTES}>
            {(item) => {
              const selected = (): boolean => theme.palette() === item.id
              const preview = createMemo(() => getPaletteTokens(item.id, theme.appearance()))
              return (
                <button
                  type="button"
                  aria-pressed={selected()}
                  data-testid={`palette-${item.id}`}
                  onClick={() => theme.setPalette(item.id)}
                  class="flex cursor-pointer flex-col gap-1.5 text-left"
                >
                  <div
                    style={{
                      'background-color': preview().paper,
                      'border-color': selected() ? 'var(--ui-accent)' : 'var(--ui-line)',
                    }}
                    class={`flex h-[58px] w-full overflow-hidden rounded-[8px] transition-colors ${
                      selected() ? 'border-2' : 'border hover:border-edge'
                    }`}
                  >
                    <div
                      style={{
                        'background-color': preview().frame,
                        'border-right': `1px solid ${preview().line}`,
                      }}
                      class="flex w-[22px] flex-col gap-1 px-1 py-2.5"
                    >
                      <div
                        style={{ 'background-color': preview().edge }}
                        class="h-1 w-full rounded-sm"
                      />
                      <div
                        style={{ 'background-color': preview().line }}
                        class="h-1 w-3/4 rounded-sm"
                      />
                    </div>
                    <div class="flex flex-1 flex-col justify-between px-2 py-2">
                      <div class="flex justify-end">
                        <div
                          style={{ 'background-color': preview().userBubble }}
                          class="h-2.5 w-3/5 rounded-[4px]"
                        />
                      </div>
                      <div class="flex flex-col gap-1">
                        <div
                          style={{ 'background-color': preview().ink }}
                          class="h-1 w-5/6 rounded-sm"
                        />
                        <div class="flex items-center justify-between">
                          <div
                            style={{ 'background-color': preview().box }}
                            class="h-1 w-1/2 rounded-sm"
                          />
                          <div
                            style={{ 'background-color': preview().solid }}
                            class="h-2.5 w-2.5 rounded-full"
                          />
                        </div>
                      </div>
                    </div>
                  </div>
                  <div class="flex items-center justify-between gap-1">
                    <span
                      class={`truncate text-[13px] ${
                        selected() ? 'font-medium text-title' : 'text-muted'
                      }`}
                    >
                      {item.name}
                    </span>
                    <Show when={selected()}>
                      <Icon name="check" size={12} class="text-accent" />
                    </Show>
                  </div>
                </button>
              )
            }}
          </For>
        </fieldset>
      </div>

      <div class="flex flex-col gap-1.5">
        <span class="text-[12px] font-medium text-muted">{bi('Appearance mode', '外观模式')}</span>
        <SegmentedControl
          options={MODES}
          value={theme.mode()}
          onChange={theme.setMode}
          testIDPrefix="mode"
          accessibilityLabel={bi('Appearance mode', '外观模式')}
        />
      </div>

      <div class="flex flex-col gap-1.5">
        <div class="flex items-center justify-between gap-2">
          <span class="text-[12px] font-medium text-muted">
            {bi('Prose typography', '正文排版')}
          </span>
          <Show when={theme.palette() !== 'claude'}>
            <span class="text-[11px] text-muted">{bi('Claude only', '仅 Claude 生效')}</span>
          </Show>
        </div>
        <SegmentedControl
          options={PROSE_FONTS}
          value={theme.proseFont()}
          onChange={theme.setProseFont}
          testIDPrefix="prose"
          accessibilityLabel={bi('Prose typography', '正文排版')}
        />
      </div>
      <div class="flex flex-col gap-1.5">
        <div class="flex items-center justify-between gap-2">
          <span class="text-[12px] font-medium text-muted">
            {bi('Show statusline', '显示状态栏')}
          </span>
          <ToggleSwitch
            checked={theme.statuslineEnabled()}
            onChange={theme.setStatuslineEnabled}
            testID="statusline-toggle"
            accessibilityLabel={bi('Show statusline', '显示状态栏')}
          />
        </div>
        <Show when={theme.statuslineEnabled()}>
          <SegmentedControl
            options={STATUSLINE_DENSITIES}
            value={theme.statuslineDensity()}
            onChange={theme.setStatuslineDensity}
            testIDPrefix="statusline"
            accessibilityLabel={bi('Statusline density', '状态栏显示密度')}
          />
        </Show>
      </div>
    </PopoverBox>
  )
}
