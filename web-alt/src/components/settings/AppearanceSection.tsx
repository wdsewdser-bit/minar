import { createEffect, createMemo, createSignal, For, type JSX, Show } from 'solid-js'
import {
  auditThemeContrast,
  CUSTOM_THEME_LAYERS,
  CUSTOM_THEME_STARTERS,
  type CustomThemeLayerMeta,
  compileThemeTokens,
  exportCustomThemeJson,
  hasAnySlotOverrides,
  normalizeHexColor,
  parseCustomThemeJson,
} from '../../theme/customTheme.ts'
import { bi } from '../../theme/i18n.ts'
import {
  type Appearance,
  getPaletteTokens,
  MODES,
  PALETTES,
  PROSE_FONTS,
} from '../../theme/tokens.ts'
import { STATUSLINE_DENSITIES, useTheme } from '../../theme/useTheme.tsx'
import type { WallpaperFit } from '../../theme/wallpaperStore.ts'
import { Icon } from '../Icon.tsx'
import {
  Badge,
  Btn,
  ErrorAlert,
  IconBtn,
  SegmentedControl,
  SettingCard,
  SettingRow,
  ToggleSwitch,
} from '../Primitives.tsx'
import { errorMessage, formatBytes, type SettingsSectionProps } from './types.ts'

const EDIT_SLOT_OPTIONS = [
  { id: 'light', name: bi('Light variant', '浅色槽位') },
  { id: 'dark', name: bi('Dark variant', '深色槽位') },
] as const

const WALLPAPER_FIT_OPTIONS: readonly { readonly id: WallpaperFit; readonly name: string }[] = [
  { id: 'cover', name: bi('Cover', '铺满') },
  { id: 'contain', name: bi('Contain', '包含') },
] as const

function ColorLayerField(props: {
  readonly layer: CustomThemeLayerMeta
  readonly effectiveHex: string
  readonly isOverridden: boolean
  readonly onCommit: (hex: string | null) => void
}): JSX.Element {
  const [draft, setDraft] = createSignal(props.effectiveHex)
  const [invalid, setInvalid] = createSignal(false)

  createEffect(() => {
    setDraft(props.effectiveHex)
    setInvalid(false)
  })

  const commitText = (raw: string): void => {
    const trimmed = raw.trim()
    if (!trimmed) {
      setInvalid(false)
      props.onCommit(null)
      return
    }
    const normalized = normalizeHexColor(trimmed)
    if (normalized) {
      setInvalid(false)
      setDraft(normalized)
      props.onCommit(normalized)
    } else {
      setInvalid(true)
    }
  }

  return (
    <div class="flex items-center justify-between gap-2.5 rounded-[8px] border border-line bg-raised px-2.5 py-2">
      <div class="min-w-0 flex-1">
        <div class="flex items-center gap-1.5">
          <span class="truncate text-[12.5px] font-medium text-title">{props.layer.label}</span>
          <Show when={props.isOverridden}>
            <span
              class="h-1.5 w-1.5 shrink-0 rounded-full bg-accent"
              title={bi('Customized', '已自定义')}
            />
          </Show>
        </div>
        <div class="truncate text-[11px] text-muted">{props.layer.hint}</div>
      </div>

      <div class="flex shrink-0 items-center gap-1.5">
        <label
          title={bi(`Choose ${props.layer.label} color`, `选择${props.layer.label}颜色`)}
          class="relative flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center overflow-hidden rounded-[6px] border border-edge"
          style={{ 'background-color': props.effectiveHex }}
        >
          <input
            type="color"
            data-testid={`custom-color-picker-${props.layer.key}`}
            aria-label={bi(`${props.layer.label} color picker`, `${props.layer.label}取色器`)}
            value={props.effectiveHex}
            onInput={(e) => {
              const val = normalizeHexColor(e.currentTarget.value)
              if (val) {
                setDraft(val)
                setInvalid(false)
                props.onCommit(val)
              }
            }}
            class="absolute inset-0 h-full w-full cursor-pointer opacity-0"
          />
        </label>

        <input
          type="text"
          spellcheck={false}
          data-testid={`custom-color-input-${props.layer.key}`}
          aria-label={bi(`${props.layer.label} hex color`, `${props.layer.label}十六进制色值`)}
          value={draft()}
          onInput={(e) => {
            const raw = e.currentTarget.value
            setDraft(raw)
            const normalized = normalizeHexColor(raw)
            if (normalized) {
              setInvalid(false)
              props.onCommit(normalized)
            }
          }}
          onBlur={(e) => commitText(e.currentTarget.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') {
              commitText(e.currentTarget.value)
              e.currentTarget.blur()
            }
          }}
          class={`h-7 w-[80px] rounded-[6px] border bg-paper px-2 font-mono text-[11.5px] text-title tabular-nums outline-none transition-colors ${
            invalid() ? 'border-bad text-bad' : 'border-edge focus:border-accent'
          }`}
        />

        <div class="w-6 shrink-0">
          <Show when={props.isOverridden}>
            <IconBtn
              iconName="undo"
              size="sm"
              surface="raised"
              tooltip={bi(
                `Restore default ${props.layer.label} color`,
                `恢复${props.layer.label}默认色`,
              )}
              accessibilityLabel={bi(
                `Restore default ${props.layer.label} color`,
                `恢复${props.layer.label}默认色`,
              )}
              testID={`custom-color-reset-${props.layer.key}`}
              onPress={() => props.onCommit(null)}
            />
          </Show>
        </div>
      </div>
    </div>
  )
}

export function AppearanceSettingsSection(_props: SettingsSectionProps): JSX.Element {
  const theme = useTheme()
  const [editSlot, setEditSlot] = createSignal<Appearance>(theme.appearance())
  const [copiedJson, setCopiedJson] = createSignal(false)
  const [importOpen, setImportOpen] = createSignal(false)
  const [importDraft, setImportDraft] = createSignal('')
  const [importError, setImportError] = createSignal<string | null>(null)
  const [wallpaperBusy, setWallpaperBusy] = createSignal(false)
  const [wallpaperError, setWallpaperError] = createSignal<string | null>(null)

  let fileInputRef: HTMLInputElement | undefined

  // Keep the editor aligned with live appearance changes when the user switches Light/Dark
  createEffect(() => {
    setEditSlot(theme.appearance())
  })

  const slotOverrides = createMemo(() => theme.customTheme()[editSlot()])
  const slotBaseTokens = createMemo(() => getPaletteTokens(theme.palette(), editSlot()))
  const slotCompiledTokens = createMemo(() =>
    compileThemeTokens(slotBaseTokens(), editSlot(), slotOverrides()),
  )
  const slotAudit = createMemo(() => auditThemeContrast(slotCompiledTokens()))
  const hasSlotOverrides = createMemo(() => hasAnySlotOverrides(slotOverrides()))
  const hasAnyCustomOverrides = createMemo(
    () =>
      hasAnySlotOverrides(theme.customTheme().light) ||
      hasAnySlotOverrides(theme.customTheme().dark),
  )

  const handleCopyJson = async (): Promise<void> => {
    try {
      await navigator.clipboard.writeText(exportCustomThemeJson(theme.customTheme()))
      setCopiedJson(true)
      window.setTimeout(() => setCopiedJson(false), 1800)
    } catch {
      setImportError(
        bi(
          'Could not write to the clipboard. Check browser permissions.',
          '写入剪贴板失败，请检查浏览器权限。',
        ),
      )
    }
  }

  const handleImportJson = (): void => {
    const res = parseCustomThemeJson(importDraft())
    if (!res.ok) {
      setImportError(res.error)
      return
    }
    setImportError(null)
    theme.importCustomTheme(res.config)
    setImportDraft('')
    setImportOpen(false)
  }

  const handleWallpaperPick = async (file: File): Promise<void> => {
    setWallpaperBusy(true)
    setWallpaperError(null)
    try {
      await theme.setWallpaperFile(file)
    } catch (err) {
      setWallpaperError(errorMessage(err))
    } finally {
      setWallpaperBusy(false)
    }
  }

  const handleWallpaperClear = async (): Promise<void> => {
    setWallpaperBusy(true)
    setWallpaperError(null)
    try {
      await theme.clearWallpaper()
    } catch (err) {
      setWallpaperError(errorMessage(err))
    } finally {
      setWallpaperBusy(false)
    }
  }

  const wallpaperMetaText = createMemo(() => {
    const wp = theme.wallpaper()
    if (!wp.hasImage)
      return bi(
        'Images are compressed and saved in local IndexedDB without external links.',
        '图片压缩后保存在本机 IndexedDB，不依赖外部链接',
      )
    const dims = wp.width > 0 && wp.height > 0 ? `${wp.width}×${wp.height}` : ''
    const size = wp.byteSize > 0 ? formatBytes(wp.byteSize) : ''
    return [wp.fileName || bi('Local wallpaper', '本地背景图'), dims, size]
      .filter(Boolean)
      .join('  ')
  })

  return (
    <div class="flex flex-col gap-5">
      {/* 1. Base Preset & Appearance Mode */}
      <SettingCard
        title={bi('Visual style and appearance mode', '视觉风格与外观模式')}
        testID="settings-card-theme-base"
      >
        <div class="grid grid-cols-2 gap-3 py-3">
          <For each={PALETTES}>
            {(item) => {
              const selected = (): boolean => theme.palette() === item.id
              const preview = createMemo(() => getPaletteTokens(item.id, theme.appearance()))
              return (
                <button
                  type="button"
                  data-testid={`settings-palette-${item.id}`}
                  onClick={() => theme.setPalette(item.id)}
                  class={`flex cursor-pointer flex-col gap-2 rounded-[10px] border p-3 text-left transition-colors ${
                    selected()
                      ? 'border-accent bg-picked'
                      : 'border-line bg-paper hover:border-edge'
                  }`}
                >
                  <div
                    style={{
                      'background-color': preview().paper,
                      border: `1px solid ${preview().line}`,
                    }}
                    class="flex h-12 overflow-hidden rounded-[6px]"
                  >
                    <div
                      style={{
                        'background-color': preview().frame,
                        'border-right': `1px solid ${preview().line}`,
                      }}
                      class="w-7"
                    />
                    <div class="flex flex-1 items-end justify-end p-2">
                      <span
                        style={{ 'background-color': preview().solid }}
                        class="h-3 w-3 rounded-full"
                      />
                    </div>
                  </div>
                  <div class="flex items-center justify-between">
                    <span class="text-[13px] font-medium text-title">{item.name}</span>
                    <Show when={selected()}>
                      <Icon name="check" size={14} class="text-accent" />
                    </Show>
                  </div>
                </button>
              )
            }}
          </For>
        </div>

        <SettingRow label={bi('Appearance mode', '外观模式')} divider>
          <SegmentedControl
            options={MODES}
            value={theme.mode()}
            width="md"
            onChange={theme.setMode}
            testIDPrefix="settings-mode"
          />
        </SettingRow>

        <SettingRow
          label={bi('Prose typography', '正文排版')}
          meta={
            theme.palette() === 'claude'
              ? bi(
                  'Claude uses warm editorial Noto Serif.',
                  'Claude 风格采用 Noto Serif 暖石编辑衬线体',
                )
              : bi('ChatGPT uses sans-serif typography.', 'ChatGPT 风格统一使用无衬线体')
          }
          divider
        >
          <SegmentedControl
            options={PROSE_FONTS}
            value={theme.proseFont()}
            width="sm"
            onChange={theme.setProseFont}
            testIDPrefix="settings-prose"
          />
        </SettingRow>
      </SettingCard>

      {/* 2. Multi-Layer Custom Theme Workbench */}
      <SettingCard
        title={bi('Custom theme colors', '自定义主题色调')}
        testID="settings-card-custom-theme"
        headerRight={
          <Show when={theme.customTheme().enabled && hasAnyCustomOverrides()}>
            <Badge label={bi('Enabled', '已启用')} tone="ok" />
          </Show>
        }
      >
        <SettingRow
          label={bi('Enable custom colors', '启用自定义配色')}
          meta={bi(
            'Override canvas, sidebar, surfaces and accent; interaction colors and contrast are derived automatically.',
            '按层级覆盖主画布、侧栏、控件与主色，其余交互态与对比度自动派生',
          )}
        >
          <ToggleSwitch
            checked={theme.customTheme().enabled}
            onChange={theme.setCustomThemeEnabled}
            testID="settings-custom-theme-toggle"
            accessibilityLabel={bi('Enable custom colors', '启用自定义配色')}
          />
        </SettingRow>

        {/* Curated Multi-Layer Starters */}
        <SettingRow
          label={bi('Quick theme presets', '快速灵感预设')}
          meta={bi(
            'Apply coordinated light and dark color schemes, then fine-tune.',
            '一键填入配套的浅色与深色多层次方案，可继续微调',
          )}
          divider
        >
          <div class="flex flex-wrap items-center justify-end gap-1.5">
            <For each={CUSTOM_THEME_STARTERS}>
              {(starter) => {
                const slot = () => starter[theme.appearance()]
                return (
                  <button
                    type="button"
                    data-testid={`custom-starter-${starter.id}`}
                    onClick={() => theme.applyCustomStarter(starter)}
                    class="inline-flex h-8 cursor-pointer items-center gap-1.5 rounded-[7px] border border-edge bg-raised px-2.5 text-[12px] font-medium text-title transition-[background-color,transform] duration-150 hover:bg-hover-raised active:scale-[0.97]"
                  >
                    <span class="inline-flex items-center -space-x-1">
                      <span
                        class="h-3 w-3 rounded-full border border-line"
                        style={{ 'background-color': slot().paper }}
                      />
                      <span
                        class="h-3 w-3 rounded-full border border-line"
                        style={{ 'background-color': slot().frame }}
                      />
                      <span
                        class="h-3 w-3 rounded-full border border-line"
                        style={{ 'background-color': slot().accent }}
                      />
                    </span>
                    <span>{starter.name}</span>
                  </button>
                )
              }}
            </For>
          </div>
        </SettingRow>

        <Show when={theme.customTheme().enabled}>
          <div class="flex flex-col gap-3 border-t border-line py-3">
            {/* Slot Switcher + Live Contrast Audit */}
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex items-center gap-2">
                <SegmentedControl
                  options={EDIT_SLOT_OPTIONS}
                  value={editSlot()}
                  width="sm"
                  size="sm"
                  onChange={setEditSlot}
                  testIDPrefix="custom-slot"
                  accessibilityLabel={bi(
                    'Edit light or dark theme variant',
                    '编辑浅色或深色主题槽位',
                  )}
                />
                <Show when={editSlot() !== theme.appearance()}>
                  <span class="text-[11px] text-muted">
                    {bi('Current:', '当前为')}
                    {theme.appearance() === 'dark' ? bi('Dark', '深色') : bi('Light', '浅色')}
                    {bi('mode', '模式')}
                  </span>
                </Show>
              </div>

              <div class="flex items-center gap-1.5">
                <Badge
                  label={
                    slotAudit().overall === 'pass'
                      ? bi(
                          `AA pass ${slotAudit().inkOnPaper.toFixed(1)}:1`,
                          `AA 通过 ${slotAudit().inkOnPaper.toFixed(1)}:1`,
                        )
                      : bi(
                          `Contrast warning ${slotAudit().inkOnPaper.toFixed(1)}:1`,
                          `对比度预警 ${slotAudit().inkOnPaper.toFixed(1)}:1`,
                        )
                  }
                  tone={
                    slotAudit().overall === 'pass'
                      ? 'ok'
                      : slotAudit().overall === 'warn'
                        ? 'attn'
                        : 'bad'
                  }
                />
                <Show when={slotAudit().overall !== 'pass'}>
                  <Btn
                    label={bi('Auto-calibrate', '自动校准')}
                    size="sm"
                    variant="default"
                    testID="custom-theme-autofix"
                    onPress={() => theme.autoFixCustomContrast(editSlot())}
                  />
                </Show>
              </div>
            </div>

            {/* Live Miniature Surface Hierarchy Preview */}
            <div
              data-testid="custom-theme-preview"
              style={{
                'background-color': slotCompiledTokens().paper,
                'border-color': slotCompiledTokens().line,
              }}
              class="flex h-[76px] overflow-hidden rounded-[9px] border"
            >
              <div
                style={{
                  'background-color': slotCompiledTokens().frame,
                  'border-right': `1px solid ${slotCompiledTokens().line}`,
                }}
                class="flex w-[84px] shrink-0 flex-col justify-between p-2"
              >
                <div class="flex flex-col gap-1">
                  <div
                    style={{
                      'background-color': slotCompiledTokens().picked,
                      color: slotCompiledTokens().title,
                    }}
                    class="rounded-[4px] px-1.5 py-0.5 text-[10px] font-medium"
                  >
                    {bi('This session', '当前会话')}
                  </div>
                  <div style={{ color: slotCompiledTokens().muted }} class="px-1.5 text-[10px]">
                    {bi('History', '历史记录')}
                  </div>
                </div>
                <div
                  style={{ 'background-color': slotCompiledTokens().edge }}
                  class="h-1 w-8 rounded-full"
                />
              </div>

              <div class="flex flex-1 flex-col justify-between p-2.5">
                <div class="flex items-center justify-between gap-2">
                  <span style={{ color: slotCompiledTokens().ink }} class="truncate text-[11.5px]">
                    {bi('Text and surface preview', '正文与层次预览')}
                  </span>
                  <span
                    style={{
                      'background-color': slotCompiledTokens().userBubble,
                      color: slotCompiledTokens().title,
                    }}
                    class="rounded-[6px] px-2 py-0.5 text-[10.5px]"
                  >
                    {bi('User bubble', '用户气泡')}
                  </span>
                </div>

                <div
                  style={{
                    'background-color': slotCompiledTokens().raised,
                    'border-color': slotCompiledTokens().edge,
                  }}
                  class="flex items-center justify-between rounded-[7px] border px-2 py-1"
                >
                  <span style={{ color: slotCompiledTokens().muted }} class="text-[10.5px]">
                    {bi('Raised composer and derived borders', '浮起输入框与派生边框')}
                  </span>
                  <span
                    style={{
                      'background-color': slotCompiledTokens().solid,
                      color: slotCompiledTokens().onSolid,
                    }}
                    class="rounded-[5px] px-2 py-0.5 text-[10px] font-medium"
                  >
                    {bi('Send', '发送')}
                  </span>
                </div>
              </div>
            </div>

            <Show when={slotAudit().issues.length > 0}>
              <div
                data-testid="custom-theme-audit-issues"
                class="rounded-[7px] border border-attn-border bg-attn-bg px-3 py-2 text-[11.5px] leading-[1.5] text-attn-text"
              >
                {slotAudit().issues.join('；')}
              </div>
            </Show>

            {/* 6-Layer Seed Color Inputs */}
            <div class="grid grid-cols-1 gap-2 sm:grid-cols-2">
              <For each={CUSTOM_THEME_LAYERS}>
                {(layer) => (
                  <ColorLayerField
                    layer={layer}
                    effectiveHex={slotCompiledTokens()[layer.key]}
                    isOverridden={Boolean(slotOverrides()[layer.key])}
                    onCommit={(hex) => theme.setCustomLayerColor(editSlot(), layer.key, hex)}
                  />
                )}
              </For>
            </div>

            {/* Import / Export / Reset Controls */}
            <div class="flex flex-wrap items-center justify-between gap-2 pt-1">
              <div class="flex items-center gap-1.5">
                <Btn
                  iconName={copiedJson() ? 'check' : 'copy'}
                  label={
                    copiedJson() ? bi('Copied JSON', '已复制 JSON') : bi('Export JSON', '导出 JSON')
                  }
                  size="sm"
                  variant="ghost"
                  surface="paper"
                  testID="custom-theme-export"
                  onPress={() => void handleCopyJson()}
                />
                <Btn
                  label={
                    importOpen() ? bi('Close import', '收起导入') : bi('Import JSON', '导入 JSON')
                  }
                  size="sm"
                  variant="ghost"
                  surface="paper"
                  testID="custom-theme-import-toggle"
                  onPress={() => {
                    setImportOpen((v) => !v)
                    setImportError(null)
                  }}
                />
              </div>

              <div class="flex items-center gap-1.5">
                <Show when={hasSlotOverrides()}>
                  <Btn
                    label={bi('Clear this variant', '清空此槽位')}
                    size="sm"
                    variant="ghost"
                    surface="paper"
                    testID="custom-theme-reset-slot"
                    onPress={() => theme.resetCustomTheme(editSlot())}
                  />
                </Show>
                <Btn
                  label={bi('Restore default theme', '恢复默认主题')}
                  size="sm"
                  variant="default"
                  testID="custom-theme-reset"
                  disabled={!hasAnyCustomOverrides() && !theme.customTheme().enabled}
                  onPress={() => theme.resetCustomTheme('all')}
                />
              </div>
            </div>

            <Show when={importOpen()}>
              <div class="flex flex-col gap-2 rounded-[8px] border border-line bg-raised p-2.5">
                <ErrorAlert message={importError()} />
                <textarea
                  rows={4}
                  data-testid="custom-theme-import-input"
                  value={importDraft()}
                  onInput={(e) => setImportDraft(e.currentTarget.value)}
                  placeholder={bi(
                    'Paste theme JSON, e.g. {"light":{"paper":"#f6f8fb","accent":"#2c5d8f"}}',
                    '粘贴主题 JSON，例如 {"light":{"paper":"#f6f8fb","accent":"#2c5d8f"}}',
                  )}
                  class="w-full resize-y rounded-[6px] border border-edge bg-paper p-2 font-mono text-[11.5px] text-title outline-none focus:border-accent"
                />
                <div class="flex justify-end gap-1.5">
                  <Btn
                    label={bi('Apply import', '应用导入')}
                    size="sm"
                    variant="solid"
                    testID="custom-theme-import-apply"
                    onPress={handleImportJson}
                  />
                </div>
              </div>
            </Show>
          </div>
        </Show>
      </SettingCard>

      {/* 3. CSP-Safe Local Wallpaper & Readability Stack */}
      <SettingCard
        title={bi('Wallpaper and readability', '背景图片与可读性')}
        testID="settings-card-wallpaper"
      >
        <Show when={wallpaperError()}>
          <div class="pt-3">
            <ErrorAlert message={wallpaperError()} />
          </div>
        </Show>

        <SettingRow label={bi('Local wallpaper', '本地背景图片')} meta={wallpaperMetaText()}>
          <input
            ref={fileInputRef}
            type="file"
            accept="image/*"
            data-testid="wallpaper-file-input"
            class="hidden"
            onChange={(e) => {
              const file = e.currentTarget.files?.[0]
              if (file) void handleWallpaperPick(file)
              e.currentTarget.value = ''
            }}
          />
          <Btn
            label={
              theme.wallpaper().hasImage
                ? bi('Replace image', '更换图片')
                : bi('Choose image', '选择图片')
            }
            size="sm"
            variant="default"
            disabled={wallpaperBusy()}
            testID="wallpaper-upload-btn"
            onPress={() => fileInputRef?.click()}
          />
          <Show when={theme.wallpaper().hasImage}>
            <Btn
              label={bi('Clear', '清除')}
              size="sm"
              variant="ghost"
              surface="paper"
              disabled={wallpaperBusy()}
              testID="wallpaper-clear-btn"
              onPress={() => void handleWallpaperClear()}
            />
          </Show>
        </SettingRow>

        <Show when={theme.wallpaper().hasImage && theme.wallpaperUrl()}>
          {(url) => {
            let dragOrigin: { x: number; y: number; posX: number; posY: number } | null = null
            const onPointerDown = (e: PointerEvent & { currentTarget: HTMLDivElement }): void => {
              if (e.button !== 0 && e.pointerType === 'mouse') return
              e.currentTarget.setPointerCapture(e.pointerId)
              const wp = theme.wallpaper()
              dragOrigin = { x: e.clientX, y: e.clientY, posX: wp.posX, posY: wp.posY }
            }
            const onPointerMove = (e: PointerEvent & { currentTarget: HTMLDivElement }): void => {
              if (!dragOrigin) return
              const rect = e.currentTarget.getBoundingClientRect()
              if (rect.width <= 0 || rect.height <= 0) return
              const dxPct = ((e.clientX - dragOrigin.x) / rect.width) * 100
              const dyPct = ((e.clientY - dragOrigin.y) / rect.height) * 100
              // Natural grab physics: dragging downward reveals the upper part of the image (lower posY).
              const posX = Math.round(Math.min(100, Math.max(0, dragOrigin.posX - dxPct)))
              const posY = Math.round(Math.min(100, Math.max(0, dragOrigin.posY - dyPct)))
              theme.updateWallpaperSettings({ posX, posY })
            }
            const onPointerEnd = (e: PointerEvent & { currentTarget: HTMLDivElement }): void => {
              if (dragOrigin && e.currentTarget.hasPointerCapture(e.pointerId)) {
                e.currentTarget.releasePointerCapture(e.pointerId)
              }
              dragOrigin = null
            }

            return (
              <div class="pb-2">
                <div
                  data-testid="wallpaper-position-preview"
                  onPointerDown={onPointerDown}
                  onPointerMove={onPointerMove}
                  onPointerUp={onPointerEnd}
                  onPointerCancel={onPointerEnd}
                  class="relative h-32 w-full cursor-grab overflow-hidden rounded-[8px] border border-line select-none touch-none active:cursor-grabbing"
                >
                  <div
                    style={{
                      'background-image': `url("${url()}")`,
                      'background-size': theme.wallpaper().fit,
                      'background-position': `${theme.wallpaper().posX}% ${theme.wallpaper().posY}%`,
                      'background-repeat': 'no-repeat',
                      filter:
                        theme.wallpaper().blurPx > 0
                          ? `blur(${theme.wallpaper().blurPx}px)`
                          : undefined,
                      transform: theme.wallpaper().blurPx > 0 ? 'scale(1.04)' : undefined,
                    }}
                    class="absolute inset-0"
                  />
                  <div
                    style={{
                      'background-color': 'var(--ui-paper)',
                      opacity: String(theme.wallpaper().scrimOpacity),
                    }}
                    class="absolute inset-0"
                  />
                  <div class="pointer-events-none relative z-10 flex h-full flex-col justify-between p-3">
                    <div class="flex items-center justify-between gap-2">
                      <span class="rounded-[5px] bg-raised/90 px-2 py-0.5 text-[11px] font-medium text-title">
                        {bi('Drag to adjust the visible region', '拖动画面调整可视区域')}
                      </span>
                      <div class="flex items-center gap-1.5">
                        <Show when={theme.wallpaper().posX !== 50 || theme.wallpaper().posY !== 50}>
                          <button
                            type="button"
                            data-testid="wallpaper-pos-reset"
                            onPointerDown={(e) => e.stopPropagation()}
                            onClick={() => theme.updateWallpaperSettings({ posX: 50, posY: 50 })}
                            class="pointer-events-auto cursor-pointer rounded-[5px] border border-edge bg-raised/95 px-2 py-0.5 text-[11px] font-medium text-title transition-colors hover:bg-hover-raised"
                          >
                            {bi('Reset to center', '居中重置')}
                          </button>
                        </Show>
                        <span class="rounded-[5px] bg-raised/90 px-2 py-0.5 font-mono text-[11px] text-muted tabular-nums">
                          {bi(
                            `Focus ${theme.wallpaper().posX}% / ${theme.wallpaper().posY}%`,
                            `焦点 ${theme.wallpaper().posX}% / ${theme.wallpaper().posY}%`,
                          )}
                        </span>
                      </div>
                    </div>
                    <div class="flex items-center justify-between">
                      <span class="text-[12px] font-medium text-title">
                        {bi('Live wallpaper tint preview', '背景遮罩实时预览')}
                      </span>
                      <span class="rounded-[5px] bg-raised/90 px-2 py-0.5 text-[11px] text-muted tabular-nums">
                        {bi(
                          `Tint ${Math.round(theme.wallpaper().scrimOpacity * 100)}%`,
                          `遮罩 ${Math.round(theme.wallpaper().scrimOpacity * 100)}%`,
                        )}
                      </span>
                    </div>
                  </div>
                </div>
              </div>
            )
          }}
        </Show>

        <Show when={theme.wallpaper().hasImage}>
          <SettingRow
            label={bi('Vertical position', '垂直位置')}
            meta={bi(
              'Move the visible region up or down for tall images in Cover mode.',
              '纵向长图在铺满模式下可上下移动可视区域',
            )}
            divider
          >
            <div class="flex w-[244px] items-center justify-end gap-2.5">
              <input
                type="range"
                min={0}
                max={100}
                step={1}
                data-testid="wallpaper-posy-slider"
                aria-label={bi('Wallpaper vertical position', '背景图垂直位置')}
                value={theme.wallpaper().posY}
                onInput={(e) => {
                  const posY = Number(e.currentTarget.value)
                  if (Number.isFinite(posY)) {
                    theme.updateWallpaperSettings({ posY })
                  }
                }}
                class="ui-range min-w-0 flex-1"
              />
              <span class="w-9 shrink-0 text-right font-mono text-[12px] text-title tabular-nums">
                {`${theme.wallpaper().posY}%`}
              </span>
            </div>
          </SettingRow>

          <SettingRow
            label={bi('Horizontal position', '水平位置')}
            meta={bi(
              'Move the visible region left or right for wide images in Cover mode.',
              '横向宽图在铺满模式下可左右移动可视区域',
            )}
            divider
          >
            <div class="flex w-[244px] items-center justify-end gap-2.5">
              <input
                type="range"
                min={0}
                max={100}
                step={1}
                data-testid="wallpaper-posx-slider"
                aria-label={bi('Wallpaper horizontal position', '背景图水平位置')}
                value={theme.wallpaper().posX}
                onInput={(e) => {
                  const posX = Number(e.currentTarget.value)
                  if (Number.isFinite(posX)) {
                    theme.updateWallpaperSettings({ posX })
                  }
                }}
                class="ui-range min-w-0 flex-1"
              />
              <span class="w-9 shrink-0 text-right font-mono text-[12px] text-title tabular-nums">
                {`${theme.wallpaper().posX}%`}
              </span>
            </div>
          </SettingRow>

          <SettingRow
            label={bi('Reading overlay opacity', '阅读遮罩浓度')}
            meta={bi(
              'Overlay the canvas color; higher values make text clearer.',
              '叠加与主画布同色的保护层，数值越高正文越清晰',
            )}
            divider
          >
            <div class="flex w-[244px] items-center justify-end gap-2.5">
              <input
                type="range"
                min={35}
                max={95}
                step={1}
                data-testid="wallpaper-scrim-slider"
                aria-label={bi('Reading overlay opacity', '阅读遮罩浓度')}
                value={Math.round(theme.wallpaper().scrimOpacity * 100)}
                onInput={(e) => {
                  const pct = Number(e.currentTarget.value)
                  if (Number.isFinite(pct)) {
                    theme.updateWallpaperSettings({ scrimOpacity: pct / 100 })
                  }
                }}
                class="ui-range min-w-0 flex-1"
              />
              <span class="w-9 shrink-0 text-right font-mono text-[12px] text-title tabular-nums">
                {`${Math.round(theme.wallpaper().scrimOpacity * 100)}%`}
              </span>
            </div>
          </SettingRow>

          <SettingRow
            label={bi('Wallpaper blur', '背景模糊度')}
            meta={bi(
              'Soften wallpaper detail for long-form readability.',
              '轻微虚化背景细节，减少长文阅读干扰',
            )}
            divider
          >
            <div class="flex w-[244px] items-center justify-end gap-2.5">
              <input
                type="range"
                min={0}
                max={16}
                step={1}
                data-testid="wallpaper-blur-slider"
                aria-label={bi('Wallpaper blur', '背景模糊度')}
                value={theme.wallpaper().blurPx}
                onInput={(e) => {
                  const px = Number(e.currentTarget.value)
                  if (Number.isFinite(px)) {
                    theme.updateWallpaperSettings({ blurPx: px })
                  }
                }}
                class="ui-range min-w-0 flex-1"
              />
              <span class="w-9 shrink-0 text-right font-mono text-[12px] text-title tabular-nums">
                {`${theme.wallpaper().blurPx}px`}
              </span>
            </div>
          </SettingRow>

          <SettingRow label={bi('Image fit', '填充方式')} divider>
            <SegmentedControl
              options={WALLPAPER_FIT_OPTIONS}
              value={theme.wallpaper().fit}
              width="sm"
              onChange={(fit) => theme.updateWallpaperSettings({ fit })}
              testIDPrefix="wallpaper-fit"
            />
          </SettingRow>

          <SettingRow
            label={bi('Cover entire window', '覆盖整个窗口')}
            meta={bi(
              'Enable to fill the browser window (sidebar and inspector use a subtle frosted layer); otherwise only the chat area.',
              '开启后壁纸铺满整个浏览器窗口（侧边栏与检查器呈柔和磨砂）；关闭则仅作用于中间对话区',
            )}
            divider
          >
            <ToggleSwitch
              checked={theme.wallpaper().applyToSidebar}
              onChange={(applyToSidebar) => theme.updateWallpaperSettings({ applyToSidebar })}
              testID="wallpaper-sidebar-toggle"
              accessibilityLabel={bi('Wallpaper covers entire window', '背景图片覆盖整个窗口')}
            />
          </SettingRow>
        </Show>
      </SettingCard>

      {/* 4. Statusline Visibility & Density */}
      <SettingCard title={bi('Statusline', '状态栏')} testID="settings-card-statusline">
        <SettingRow
          label={bi('Show statusline', '显示状态栏')}
          meta={bi(
            'Display context ring, cache hit rate, tokens and quota above the composer. When hidden, context is accessible from the composer.',
            '在输入框上方展示上下文圆环、缓存命中、Token 与额度；关闭后上下文入口自动回退至输入栏',
          )}
        >
          <ToggleSwitch
            checked={theme.statuslineEnabled()}
            onChange={theme.setStatuslineEnabled}
            testID="settings-statusline-toggle"
            accessibilityLabel={bi('Show statusline', '显示状态栏')}
          />
        </SettingRow>

        <Show when={theme.statuslineEnabled()}>
          <SettingRow
            label={bi('Display density', '显示密度')}
            meta={bi(
              'Full shows all telemetry and reset countdown; compact shows core metrics.',
              '完整模式显示全部遥测与重置倒计时，精简模式仅保留核心指标',
            )}
            divider
          >
            <SegmentedControl
              options={STATUSLINE_DENSITIES}
              value={theme.statuslineDensity()}
              width="sm"
              onChange={theme.setStatuslineDensity}
              testIDPrefix="settings-statusline-density"
            />
          </SettingRow>
        </Show>
      </SettingCard>
    </div>
  )
}
