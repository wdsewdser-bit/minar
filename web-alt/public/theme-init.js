// Hydrates saved Minar UI palette, color mode, and prose font before first paint.
// Served as an external script to stay 100% compatible with `script-src 'self'` CSP.
;(() => {
  try {
    const root = document.documentElement
    const savedPalette = localStorage.getItem('minar.ui.palette')
    const palette =
      savedPalette === 'claude' || savedPalette === 'chatgpt' ? savedPalette : 'claude'

    const savedMode = localStorage.getItem('minar.ui.mode')
    const mode =
      savedMode === 'light' || savedMode === 'dark' || savedMode === 'system' ? savedMode : 'system'

    const savedProse = localStorage.getItem('minar.ui.proseFont')
    const prose = savedProse === 'serif' || savedProse === 'sans' ? savedProse : 'serif'

    const appearance =
      mode === 'system'
        ? window.matchMedia('(prefers-color-scheme: dark)').matches
          ? 'dark'
          : 'light'
        : mode

    root.dataset.palette = palette
    root.dataset.appearance = appearance
    root.dataset.prose = palette === 'claude' ? prose : 'sans'
    root.style.colorScheme = appearance
  } catch {
    // Ignore storage access errors in restricted contexts.
  }
})()
