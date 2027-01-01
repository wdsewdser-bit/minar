import {
  type Accessor,
  batch,
  createContext,
  createEffect,
  createMemo,
  createSignal,
  type JSX,
  onCleanup,
  useContext,
} from 'solid-js'
import {
  auditThemeContrast,
  autoFixThemeSlot,
  type ContrastAuditReport,
  CUSTOM_CSS_VAR_MAP,
  type CustomThemeConfig,
  type CustomThemeLayerKey,
  type CustomThemeSlot,
  type CustomThemeStarter,
  compileThemeTokens,
  EMPTY_CUSTOM_THEME,
  hasAnySlotOverrides,
  normalizeHexColor,
  sanitizeCustomThemeConfig,
} from './customTheme.ts'
import { bi } from './i18n.ts'
import {
  type Appearance,
  FONT_SANS,
  FONT_SERIF,
  getPaletteTokens,
  getShadows,
  isModeId,
  isPaletteId,
  isProseFontId,
  type ModeId,
  type PaletteId,
  type PaletteTokens,
  type ProseFontId,
  type ShadowScale,
  WEIGHTS,
  type WeightScale,
} from './tokens.ts'
import {
  clearWallpaperBlob,
  DEFAULT_WALLPAPER_SETTINGS,
  loadWallpaperBlob,
  prepareWallpaperFile,
  sanitizeWallpaperSettings,
  saveWallpaperBlob,
  type WallpaperSettings,
} from './wallpaperStore.ts'

export const STORAGE_KEY_PALETTE = 'minar.ui.palette'
export const STORAGE_KEY_MODE = 'minar.ui.mode'
export const STORAGE_KEY_PROSE_FONT = 'minar.ui.proseFont'
export const STORAGE_KEY_STATUSLINE = 'minar.ui.statusline'
export const STORAGE_KEY_STATUSLINE_DENSITY = 'minar.ui.statuslineDensity'
export const STORAGE_KEY_CUSTOM_THEME = 'minar.ui.customTheme'
export const STORAGE_KEY_WALLPAPER = 'minar.ui.wallpaper'

export const STATUSLINE_MODES = [
  { id: 'full', name: bi('Full', '完整') },
  { id: 'compact', name: bi('Compact', '精简') },
  { id: 'hidden', name: bi('Hidden', '隐藏') },
] as const

export const STATUSLINE_DENSITIES = [
  { id: 'full', name: bi('Full', '完整') },
  { id: 'compact', name: bi('Compact', '精简') },
] as const

export type StatuslineMode = (typeof STATUSLINE_MODES)[number]['id']
export type StatuslineDensity = (typeof STATUSLINE_DENSITIES)[number]['id']

export function isStatuslineMode(value: unknown): value is StatuslineMode {
  return value === 'full' || value === 'compact' || value === 'hidden'
}

export function isStatuslineDensity(value: unknown): value is StatuslineDensity {
  return value === 'full' || value === 'compact'
}

export interface ThemeController {
  readonly palette: Accessor<PaletteId>
  readonly mode: Accessor<ModeId>
  readonly proseFont: Accessor<ProseFontId>
  readonly statuslineMode: Accessor<StatuslineMode>
  readonly statuslineEnabled: Accessor<boolean>
  readonly statuslineDensity: Accessor<StatuslineDensity>
  readonly proseFontFamily: Accessor<string>
  readonly appearance: Accessor<Appearance>
  readonly isDark: Accessor<boolean>
  readonly baseTokens: Accessor<PaletteTokens>
  readonly tokens: Accessor<PaletteTokens>
  readonly weights: Accessor<WeightScale>
  readonly shadows: Accessor<ShadowScale>
  readonly customTheme: Accessor<CustomThemeConfig>
  readonly activeCustomSlot: Accessor<CustomThemeSlot>
  readonly contrastAudit: Accessor<ContrastAuditReport>
  readonly wallpaper: Accessor<WallpaperSettings>
  readonly wallpaperUrl: Accessor<string | null>
  readonly setPalette: (id: PaletteId) => void
  readonly setMode: (nextMode: ModeId) => void
  readonly setProseFont: (nextFont: ProseFontId) => void
  readonly setStatuslineMode: (nextMode: StatuslineMode) => void
  readonly setStatuslineEnabled: (enabled: boolean) => void
  readonly setStatuslineDensity: (density: StatuslineDensity) => void
  readonly setCustomThemeEnabled: (enabled: boolean) => void
  readonly setCustomLayerColor: (
    targetAppearance: Appearance,
    layer: CustomThemeLayerKey,
    hex: string | null,
  ) => void
  readonly applyCustomStarter: (starter: CustomThemeStarter) => void
  readonly autoFixCustomContrast: (targetAppearance: Appearance) => void
  readonly resetCustomTheme: (target?: Appearance | 'all') => void
  readonly importCustomTheme: (config: CustomThemeConfig) => void
  readonly setWallpaperFile: (file: File) => Promise<void>
  readonly updateWallpaperSettings: (
    patch: Partial<
      Pick<
        WallpaperSettings,
        'scrimOpacity' | 'blurPx' | 'fit' | 'posX' | 'posY' | 'applyToSidebar'
      >
    >,
  ) => void
  readonly clearWallpaper: () => Promise<void>
  readonly dispose: () => void
}

export interface CreateThemeControllerOptions {
  readonly initialPalette?: PaletteId
  readonly initialMode?: ModeId
  readonly initialProseFont?: ProseFontId
  readonly initialStatuslineMode?: StatuslineMode
  readonly persist?: boolean
}

function readLocalStorage(key: string): string | null {
  if (typeof localStorage === 'undefined') return null
  try {
    return localStorage.getItem(key)
  } catch {
    return null
  }
}

function writeLocalStorage(key: string, value: string): void {
  if (typeof localStorage === 'undefined') return
  try {
    localStorage.setItem(key, value)
  } catch {
    // Ignore restricted storage environments.
  }
}

function readJsonStorage<T>(key: string, sanitize: (raw: unknown) => T, fallback: T): T {
  const raw = readLocalStorage(key)
  if (!raw) return fallback
  try {
    return sanitize(JSON.parse(raw))
  } catch {
    return fallback
  }
}

function readSystemAppearance(): Appearance {
  if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') {
    return 'light'
  }
  return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light'
}

function applyDocumentTheme(
  palette: PaletteId,
  appearance: Appearance,
  proseFont: ProseFontId,
  tokens: PaletteTokens,
  customActive: boolean,
  hasWallpaper: boolean,
  wallpaperSidebar: boolean,
): void {
  if (typeof document === 'undefined') return
  const root = document.documentElement
  root.dataset.palette = palette
  root.dataset.appearance = appearance
  root.dataset.prose = palette === 'claude' ? proseFont : 'sans'
  root.dataset.customTheme = customActive ? 'on' : 'off'
  root.dataset.wallpaper = hasWallpaper ? 'on' : 'off'
  root.dataset.wallpaperSidebar = hasWallpaper && wallpaperSidebar ? 'on' : 'off'
  root.style.colorScheme = appearance

  if (customActive) {
    for (const [cssVar, tokenKey] of CUSTOM_CSS_VAR_MAP) {
      root.style.setProperty(cssVar, tokens[tokenKey])
    }
  } else {
    for (const [cssVar] of CUSTOM_CSS_VAR_MAP) {
      root.style.removeProperty(cssVar)
    }
  }
}

interface InitialThemeState {
  readonly palette: PaletteId
  readonly mode: ModeId
  readonly proseFont: ProseFontId
  readonly statuslineMode: StatuslineMode
  readonly statuslineDensity: StatuslineDensity
  readonly customTheme: CustomThemeConfig
  readonly wallpaper: WallpaperSettings
}

function loadInitialThemeState(
  options: CreateThemeControllerOptions,
  persist: boolean,
): InitialThemeState {
  const storedPalette = persist ? readLocalStorage(STORAGE_KEY_PALETTE) : null
  const storedMode = persist ? readLocalStorage(STORAGE_KEY_MODE) : null
  const storedProse = persist ? readLocalStorage(STORAGE_KEY_PROSE_FONT) : null
  const storedStatusline = persist ? readLocalStorage(STORAGE_KEY_STATUSLINE) : null
  const storedDensity = persist ? readLocalStorage(STORAGE_KEY_STATUSLINE_DENSITY) : null

  const statuslineMode: StatuslineMode =
    options.initialStatuslineMode ??
    (isStatuslineMode(storedStatusline) ? storedStatusline : 'full')

  const statuslineDensity: StatuslineDensity = isStatuslineDensity(storedDensity)
    ? storedDensity
    : statuslineMode === 'compact'
      ? 'compact'
      : 'full'

  return {
    palette: options.initialPalette ?? (isPaletteId(storedPalette) ? storedPalette : 'claude'),
    mode: options.initialMode ?? (isModeId(storedMode) ? storedMode : 'system'),
    proseFont: options.initialProseFont ?? (isProseFontId(storedProse) ? storedProse : 'serif'),
    statuslineMode,
    statuslineDensity,
    customTheme: persist
      ? readJsonStorage(STORAGE_KEY_CUSTOM_THEME, sanitizeCustomThemeConfig, EMPTY_CUSTOM_THEME)
      : EMPTY_CUSTOM_THEME,
    wallpaper: persist
      ? readJsonStorage(
          STORAGE_KEY_WALLPAPER,
          sanitizeWallpaperSettings,
          DEFAULT_WALLPAPER_SETTINGS,
        )
      : DEFAULT_WALLPAPER_SETTINGS,
  }
}

export function createThemeController(options: CreateThemeControllerOptions = {}): ThemeController {
  const persist = options.persist ?? true
  const init = loadInitialThemeState(options, persist)

  const [palette, setPaletteRaw] = createSignal<PaletteId>(init.palette)
  const [mode, setModeRaw] = createSignal<ModeId>(init.mode)
  const [proseFont, setProseFontRaw] = createSignal<ProseFontId>(init.proseFont)
  const [statuslineMode, setStatuslineModeRaw] = createSignal<StatuslineMode>(init.statuslineMode)
  const [statuslineDensity, setStatuslineDensityRaw] = createSignal<StatuslineDensity>(
    init.statuslineDensity,
  )
  const [systemAppearance, setSystemAppearance] = createSignal<Appearance>(readSystemAppearance())
  const [customTheme, setCustomThemeRaw] = createSignal<CustomThemeConfig>(init.customTheme)
  const [wallpaper, setWallpaperRaw] = createSignal<WallpaperSettings>(init.wallpaper)
  const [wallpaperUrl, setWallpaperUrlRaw] = createSignal<string | null>(null)

  let activeObjectUrl: string | null = null
  let disposed = false

  const swapObjectUrl = (nextBlob: Blob | null): void => {
    if (activeObjectUrl) {
      URL.revokeObjectURL(activeObjectUrl)
      activeObjectUrl = null
    }
    if (nextBlob && typeof URL !== 'undefined' && typeof URL.createObjectURL === 'function') {
      activeObjectUrl = URL.createObjectURL(nextBlob)
      setWallpaperUrlRaw(activeObjectUrl)
    } else {
      setWallpaperUrlRaw(null)
    }
  }

  const appearance = createMemo<Appearance>(() => {
    const m = mode()
    return m === 'system' ? systemAppearance() : m
  })

  const isDark = createMemo(() => appearance() === 'dark')
  const statuslineEnabled = createMemo(() => statuslineMode() !== 'hidden')
  const baseTokens = createMemo<PaletteTokens>(() => getPaletteTokens(palette(), appearance()))
  const activeCustomSlot = createMemo<CustomThemeSlot>(() => customTheme()[appearance()])
  const isCustomActive = createMemo(
    () => customTheme().enabled && hasAnySlotOverrides(activeCustomSlot()),
  )
  const tokens = createMemo<PaletteTokens>(() =>
    isCustomActive()
      ? compileThemeTokens(baseTokens(), appearance(), activeCustomSlot())
      : baseTokens(),
  )
  const contrastAudit = createMemo<ContrastAuditReport>(() => auditThemeContrast(tokens()))
  const weights = createMemo<WeightScale>(() => WEIGHTS[appearance()])
  const shadows = createMemo<ShadowScale>(() => getShadows(palette(), appearance()))
  const proseFontFamily = createMemo(() =>
    palette() === 'claude' && proseFont() === 'serif' ? FONT_SERIF : FONT_SANS,
  )

  const syncDom = (): void => {
    const wp = wallpaper()
    applyDocumentTheme(
      palette(),
      appearance(),
      proseFont(),
      tokens(),
      isCustomActive(),
      Boolean(wallpaperUrl()),
      wp.applyToSidebar,
    )
  }

  syncDom()

  const persistCustomTheme = (next: CustomThemeConfig): void => {
    if (persist) writeLocalStorage(STORAGE_KEY_CUSTOM_THEME, JSON.stringify(next))
  }

  const persistWallpaperMeta = (next: WallpaperSettings): void => {
    if (persist) writeLocalStorage(STORAGE_KEY_WALLPAPER, JSON.stringify(next))
  }

  // Hydrate wallpaper blob from IndexedDB on startup when metadata indicates one is stored
  if (persist && init.wallpaper.hasImage) {
    void loadWallpaperBlob().then((blob) => {
      if (disposed) return
      if (blob) {
        swapObjectUrl(blob)
        syncDom()
        return
      }
      const cleared: WallpaperSettings = {
        ...wallpaper(),
        hasImage: false,
        fileName: '',
        byteSize: 0,
        width: 0,
        height: 0,
      }
      setWallpaperRaw(cleared)
      persistWallpaperMeta(cleared)
      syncDom()
    })
  }

  const cleanups: Array<() => void> = []

  if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
    const mq = window.matchMedia('(prefers-color-scheme: dark)')
    const onChange = (ev: MediaQueryListEvent): void => {
      setSystemAppearance(ev.matches ? 'dark' : 'light')
      syncDom()
    }
    mq.addEventListener('change', onChange)
    cleanups.push(() => mq.removeEventListener('change', onChange))
  }

  const resetAllFromStorageClear = (): void => {
    batch(() => {
      setPaletteRaw('claude')
      setModeRaw('system')
      setProseFontRaw('serif')
      setStatuslineModeRaw('full')
      setStatuslineDensityRaw('full')
      setCustomThemeRaw(EMPTY_CUSTOM_THEME)
      setWallpaperRaw(DEFAULT_WALLPAPER_SETTINGS)
    })
    swapObjectUrl(null)
    syncDom()
  }

  const syncWallpaperFromStorage = (rawValue: string | null): void => {
    const nextWp = rawValue
      ? readJsonStorage(
          STORAGE_KEY_WALLPAPER,
          sanitizeWallpaperSettings,
          DEFAULT_WALLPAPER_SETTINGS,
        )
      : DEFAULT_WALLPAPER_SETTINGS
    setWallpaperRaw(nextWp)
    if (!nextWp.hasImage) {
      swapObjectUrl(null)
      return
    }
    void loadWallpaperBlob().then((blob) => {
      if (!disposed) {
        swapObjectUrl(blob)
        syncDom()
      }
    })
  }

  const storageHandlers: Readonly<Record<string, (val: string | null) => void>> = {
    [STORAGE_KEY_PALETTE]: (val) => {
      if (isPaletteId(val)) setPaletteRaw(val)
    },
    [STORAGE_KEY_MODE]: (val) => {
      if (isModeId(val)) setModeRaw(val)
    },
    [STORAGE_KEY_PROSE_FONT]: (val) => {
      if (isProseFontId(val)) setProseFontRaw(val)
    },
    [STORAGE_KEY_STATUSLINE]: (val) => {
      if (!isStatuslineMode(val)) return
      setStatuslineModeRaw(val)
      if (val !== 'hidden') setStatuslineDensityRaw(val)
    },
    [STORAGE_KEY_STATUSLINE_DENSITY]: (val) => {
      if (isStatuslineDensity(val)) setStatuslineDensityRaw(val)
    },
    [STORAGE_KEY_CUSTOM_THEME]: (val) => {
      setCustomThemeRaw(
        val
          ? readJsonStorage(STORAGE_KEY_CUSTOM_THEME, sanitizeCustomThemeConfig, EMPTY_CUSTOM_THEME)
          : EMPTY_CUSTOM_THEME,
      )
    },
    [STORAGE_KEY_WALLPAPER]: syncWallpaperFromStorage,
  }

  if (persist && typeof window !== 'undefined') {
    const onStorage = (ev: StorageEvent): void => {
      if (ev.key === null) {
        resetAllFromStorageClear()
        return
      }
      const handler = storageHandlers[ev.key]
      if (handler) {
        handler(ev.newValue)
        syncDom()
      }
    }
    window.addEventListener('storage', onStorage)
    cleanups.push(() => window.removeEventListener('storage', onStorage))
  }

  const setPalette = (id: PaletteId): void => {
    setPaletteRaw(id)
    syncDom()
    if (persist) writeLocalStorage(STORAGE_KEY_PALETTE, id)
  }

  const setMode = (nextMode: ModeId): void => {
    setModeRaw(nextMode)
    syncDom()
    if (persist) writeLocalStorage(STORAGE_KEY_MODE, nextMode)
  }

  const setProseFont = (nextFont: ProseFontId): void => {
    setProseFontRaw(nextFont)
    syncDom()
    if (persist) writeLocalStorage(STORAGE_KEY_PROSE_FONT, nextFont)
  }

  const setStatuslineMode = (nextMode: StatuslineMode): void => {
    setStatuslineModeRaw(nextMode)
    if (persist) writeLocalStorage(STORAGE_KEY_STATUSLINE, nextMode)
    if (nextMode !== 'hidden') {
      setStatuslineDensityRaw(nextMode)
      if (persist) writeLocalStorage(STORAGE_KEY_STATUSLINE_DENSITY, nextMode)
    }
  }

  const setStatuslineEnabled = (enabled: boolean): void => {
    setStatuslineMode(enabled ? statuslineDensity() : 'hidden')
  }

  const setStatuslineDensity = (density: StatuslineDensity): void => {
    setStatuslineDensityRaw(density)
    if (persist) writeLocalStorage(STORAGE_KEY_STATUSLINE_DENSITY, density)
    if (statuslineMode() !== 'hidden') {
      setStatuslineModeRaw(density)
      if (persist) writeLocalStorage(STORAGE_KEY_STATUSLINE, density)
    }
  }

  const setCustomThemeEnabled = (enabled: boolean): void => {
    const next: CustomThemeConfig = { ...customTheme(), enabled }
    setCustomThemeRaw(next)
    persistCustomTheme(next)
    syncDom()
  }

  const setCustomLayerColor = (
    targetAppearance: Appearance,
    layer: CustomThemeLayerKey,
    hex: string | null,
  ): void => {
    const prev = customTheme()
    const slot = { ...prev[targetAppearance] }
    if (hex === null || hex.trim() === '') {
      delete slot[layer]
    } else {
      const normalized = normalizeHexColor(hex)
      if (!normalized) return
      slot[layer] = normalized
    }
    const next: CustomThemeConfig = {
      ...prev,
      enabled: prev.enabled || hasAnySlotOverrides(slot),
      [targetAppearance]: slot,
    }
    setCustomThemeRaw(next)
    persistCustomTheme(next)
    syncDom()
  }

  const applyCustomStarter = (starter: CustomThemeStarter): void => {
    const next: CustomThemeConfig = {
      enabled: true,
      light: { ...starter.light },
      dark: { ...starter.dark },
    }
    setCustomThemeRaw(next)
    persistCustomTheme(next)
    syncDom()
  }

  const autoFixCustomContrast = (targetAppearance: Appearance): void => {
    const prev = customTheme()
    const base = getPaletteTokens(palette(), targetAppearance)
    const fixed = autoFixThemeSlot(base, targetAppearance, prev[targetAppearance])
    const next: CustomThemeConfig = {
      ...prev,
      [targetAppearance]: fixed,
    }
    setCustomThemeRaw(next)
    persistCustomTheme(next)
    syncDom()
  }

  const resetCustomTheme = (target: Appearance | 'all' = 'all'): void => {
    const prev = customTheme()
    const next: CustomThemeConfig =
      target === 'all'
        ? EMPTY_CUSTOM_THEME
        : {
            ...prev,
            [target]: {},
            enabled:
              target === 'light' ? hasAnySlotOverrides(prev.dark) : hasAnySlotOverrides(prev.light),
          }
    setCustomThemeRaw(next)
    persistCustomTheme(next)
    syncDom()
  }

  const importCustomTheme = (config: CustomThemeConfig): void => {
    const sanitized = sanitizeCustomThemeConfig(config)
    setCustomThemeRaw(sanitized)
    persistCustomTheme(sanitized)
    syncDom()
  }

  const setWallpaperFile = async (file: File): Promise<void> => {
    const prepared = await prepareWallpaperFile(file)
    if (persist) {
      await saveWallpaperBlob(prepared.blob)
    }
    if (disposed) return
    const next: WallpaperSettings = {
      ...wallpaper(),
      hasImage: true,
      fileName: prepared.fileName,
      byteSize: prepared.byteSize,
      width: prepared.width,
      height: prepared.height,
    }
    swapObjectUrl(prepared.blob)
    setWallpaperRaw(next)
    persistWallpaperMeta(next)
    syncDom()
  }

  const updateWallpaperSettings = (
    patch: Partial<
      Pick<
        WallpaperSettings,
        'scrimOpacity' | 'blurPx' | 'fit' | 'posX' | 'posY' | 'applyToSidebar'
      >
    >,
  ): void => {
    const next = sanitizeWallpaperSettings({ ...wallpaper(), ...patch })
    setWallpaperRaw(next)
    persistWallpaperMeta(next)
    syncDom()
  }

  const clearWallpaper = async (): Promise<void> => {
    if (persist) {
      await clearWallpaperBlob()
    }
    if (disposed) return
    swapObjectUrl(null)
    const next: WallpaperSettings = {
      ...wallpaper(),
      hasImage: false,
      fileName: '',
      byteSize: 0,
      width: 0,
      height: 0,
    }
    setWallpaperRaw(next)
    persistWallpaperMeta(next)
    syncDom()
  }

  const dispose = (): void => {
    disposed = true
    swapObjectUrl(null)
    for (const fn of cleanups.splice(0)) {
      fn()
    }
  }

  return {
    palette,
    mode,
    proseFont,
    statuslineMode,
    statuslineEnabled,
    statuslineDensity,
    proseFontFamily,
    appearance,
    isDark,
    baseTokens,
    tokens,
    weights,
    shadows,
    customTheme,
    activeCustomSlot,
    contrastAudit,
    wallpaper,
    wallpaperUrl,
    setPalette,
    setMode,
    setProseFont,
    setStatuslineMode,
    setStatuslineEnabled,
    setStatuslineDensity,
    setCustomThemeEnabled,
    setCustomLayerColor,
    applyCustomStarter,
    autoFixCustomContrast,
    resetCustomTheme,
    importCustomTheme,
    setWallpaperFile,
    updateWallpaperSettings,
    clearWallpaper,
    dispose,
  }
}

const ThemeContext = createContext<ThemeController | null>(null)
let singletonController: ThemeController | null = null

function getSingletonController(): ThemeController {
  if (!singletonController) {
    singletonController = createThemeController()
  }
  return singletonController
}

export interface ThemeProviderProps {
  readonly controller?: ThemeController
  readonly initialPalette?: PaletteId
  readonly initialMode?: ModeId
  readonly initialProseFont?: ProseFontId
  readonly persist?: boolean
  readonly children?: JSX.Element
}

export function ThemeProvider(props: ThemeProviderProps): JSX.Element {
  const controller =
    props.controller ??
    createThemeController({
      initialPalette: props.initialPalette,
      initialMode: props.initialMode,
      initialProseFont: props.initialProseFont,
      persist: props.persist,
    })

  createEffect(() => {
    const wp = controller.wallpaper()
    const active =
      controller.customTheme().enabled && hasAnySlotOverrides(controller.activeCustomSlot())
    applyDocumentTheme(
      controller.palette(),
      controller.appearance(),
      controller.proseFont(),
      controller.tokens(),
      active,
      Boolean(controller.wallpaperUrl()),
      wp.applyToSidebar,
    )
  })

  if (!props.controller) {
    onCleanup(() => controller.dispose())
  }

  return <ThemeContext.Provider value={controller}>{props.children}</ThemeContext.Provider>
}

export function useTheme(): ThemeController {
  return useContext(ThemeContext) ?? getSingletonController()
}
