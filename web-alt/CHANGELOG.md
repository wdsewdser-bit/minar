# Changelog

All notable changes to `minar-ui` are documented in this file.

## [1.0.2] - 2027-01-01

### Added

- **Reproducible Release Packaging & Installer (`pnpm run release` / `pnpm run release:verify`)**:
  - Builds versioned self-contained `minar-ui-v1.0.2.zip` and `minar-ui-v1.0.2.tar.gz` archives with `release-manifest.json` and `SHA256SUMS.txt`.
  - Enforces clean Git HEAD, strict CSP compliance, zero `.wasm`/`.ttf`/`.woff`/`.map`, 100% deterministic `.gz` sibling parity (including `public/theme-init.js`, `favicon.svg`, and `build-info.json`), true lazy chunk isolation, and initial gzip size budgets.
  - Ships standalone `install.ps1`, `install.sh`, and `scripts/install-bundle.mjs` supporting SHA-256 verification, immutable `~/.harness/web-bundles/` installation, atomic `config.json` backup/update, `--uninstall`, `--rollback`, and non-invasive `--portable-dir` mode for local `minar` directories.
- **Interactive Wallpaper Viewport Positioning**:
  - Added drag-to-reposition preview and horizontal/vertical focal sliders (`posX`/`posY`, `0–100%`) plus center reset for tall or wide local wallpapers.
- **Multi-Layer Custom Theme Workbench & Local Wallpaper**:
  - 6-layer theme compiler with WCAG 2.1 AA live contrast audit, one-click auto-fix, curated starters, JSON import/export, and CSP-safe IndexedDB wallpaper storage.
- **Lazy KaTeX Math Rendering**:
  - Lexer-level LaTeX `$...$` / `$$...$$` / `\(...\)` / `\[...\]` rendering with WOFF2-only fonts, zero `innerHTML`, and strict XSS/macro bounds.
- **Real Telemetry Statusline HUD & L1 HoverCards**:
  - Multi-channel theme-matched Statusline with genuine SVG `ProgressRing`, prompt cache TTL countdown, quota bars, structured Kobalte `InfoHoverCard` details, and toggleable visibility/density.

### Changed

- **12× Hot-Path Runtime Performance Optimization**:
  - Stateful incremental Markdown partitioning (`createMarkdownPartitioner`) with zero settled-block reference churn; bounded LRU + incremental line-prefix syntax highlighting; `O(1)` trailing-turn timeline projection; WebSocket `stream.snapshot` rAF frame coalescing; removal of 120ms forced-reflow polling; and isolated 1Hz cache TTL countdown.
- **True Lazy Code Splitting**:
  - Converted `SettingsView`, `SettingsNav`, and `InspectorPanel` (including `DiffViewer`) to Solid `lazy()` dynamic imports, removing ~83 KiB gzip from initial `index.html` `modulepreload`.
- **Zero-CLS Streaming Reasoning & Structured Subagent View**:
  - Unified `ThinkingFold` primitive eliminates streaming-to-settled layout jumps; restored structured `AgentsTab` detail view with model display, clamped Task card, expandable tools, Markdown result anchor, and ledger notes.

### Fixed

- **Blank Diff Panel on Summary-Only File Changes**:
  - `DiffViewer` now resolves entries from authoritative `DiffFileSummary[]` first (`resolveDiffEntries`), ensuring files recorded only via `file.change` counts (or truncated tool output) always render with their path, status/rev, `+add / −del` stats, and clear fallback notice instead of an empty panel.
- **Global Middle-Dot Removal & Mature Chinese Terminology**:
  - Eliminated all `·` middle-dot separators across UI components (locked by automated unit test) and aligned permission policy / telemetry terminology with official Minar semantics.
