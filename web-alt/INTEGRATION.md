# Optional redesigned WebUI

> **Optional native redesigned frontend.** The alternate shell now shares the stock settings implementation and restores the model, provider, account and ledger controls while retaining its own layout and theme. The original WebUI remains available as a zero-restart fallback. See the [historical functional audit](../docs/operations/alternate-ui-functional-audit.md).

The imported Minar UI v1.0.2 archive (MIT, `LICENSE`) is a separate SolidJS/Kobalte/Tailwind v4 frontend. The stock `web/` and backend remain authoritative. The bundled ZIP was reviewed and source imported; its installer was not executed. No migration, credential copy or changes to server settings are required.

## Build locally

From the Minar checkout:

```powershell
Set-Location web-alt
npm exec --yes --package=pnpm@10.26.1 -- pnpm install --frozen-lockfile --ignore-scripts
npm run typecheck
npm run test:unit
npm run build
```

The alternate output has `dist/build-info.json` with the actual source commit and `ui_stack: solid-kobalte-tailwind4`. Dependencies are isolated under the alternate directory. The checked-in upstream protocol snapshot provenance is retained in `src/protocol/.upstream-rev.json`; selected current Minar types, usage methods, thinking display and settings are synced at integration time. When updating the upstream UI, review the compatibility changes; the original standalone release/install helpers are not needed inside this repository.

## Switch the live managed frontend without restarting

After the backend that supports lifetime usage has been hot deployed, from the repository root, using the same home, port, release and target options normally used for deployment:

```powershell
$head = (git rev-parse HEAD).Trim()
.\scripts\deploy.ps1 $head -WebOnly -AlternateUi
```

Refresh your browser. The overlay pointer is variant-addressed so alternate and stock variants of the same commit do not collide. The script checks the source marker and the actual served marker, verifies the brain has not changed, and restores the previous overlay pointer if verification fails. It does not restart active runs or replace the installed server.

## Return to the stock web frontend (same commit, zero restart)

```powershell
.\scripts\deploy.ps1 $head -WebOnly
```

This is the default option. Old assets remain available for tabs already open. A fresh server/backend launch starts with its immutable stock frontend by design; repeat the alternate selection after a new hot deployment if wanted. Advanced provider edits/account pools and custom model configuration now share the stock settings implementation. Some chat/session behavior (notably attachment draft retention and first-send retry reconciliation) remains separately implemented and has not been fully parity-tested. The original settings and data are preserved. No web API that performs deployment or exposes local paths was added.

The Context inspector and mobile HUD's expandable detail include session totals across descendants, cache read/write/output, known cost and explicit receipt coverage. The persistent statusline deliberately excludes input/output totals, lifetime totals, cost and child-agent rows. Costs are not actual subscription bills. Missing observations are not zero. The context source labels distinguish mapped encodings/proxies and heuristic estimates; provider-reported counts take precedence. The latest subagent thinking label, handoff-picture and MCP lazy/eager settings have been integrated into the alternate UI.

## Verify without using real models

`npm run test:e2e` uses an isolated temporary harness home, local mock SSE endpoint, temporary authentication/database, and a headless browser. Supply the intended local executable via `HARNESS_BIN`. Do not point the test at the production database or a paid model. The alternate publisher has separate regression tests:

```powershell
node --test scripts/test/deploy-web-only.test.mjs
```

## Functional-settings convergence

The alternate shell now mounts the same `Settings` draft owner as the stock UI. Its own sidebar, header, search bar, settings workspace, custom theme editor, wallpaper and statusline controls remain; only the server-backed section implementations come from the single shared stock source. The adapter calls existing alternate controller methods (no second connection, no separate provider state). It keeps settings changes staged across navigation and asks before abandoning unsaved changes. Native stock controls are scoped to the alternate settings container and to their portal wrappers; palette, spacing and component dimensions follow alternate CSS variables. The four tier model and thinking columns remain aligned in a single compact column; project/main/fallback semantics are retained. The stock theme editor is not mounted in the alternate UI, avoiding competing theme state. Stock server feature flags, quotas, decision, keepalive, MCP, automation, pairing, provider/model and account controls therefore use the same implementation as stock. Browser message/draft/notification preferences are wired separately. The alternate native shell and shared settings use the same persisted language preference (Chinese by default for the alternate shell). Language can be changed in Appearance and takes effect on Save/reload. Native bilingual strings and known server-message translations follow the selected language; model output, user text, technical identifiers and unknown raw server messages remain unchanged.

The build imports shared stock sources with Vite Solid deduplication and explicit alternate TypeScript paths. A checkout containing only alternate dependencies (no `web/node_modules`) can build/typecheck. The full official-harness browser E2E uses a scratch data/workspace, a loopback mock model provider and no paid model requests. Account-card presence checks are read-only because operating-system account storage may still be visible in a scratch harness; screenshots must not include private account details. The standalone alternate ZIP source is historical; changes now live in the repo and share stock source files, not two independently maintained settings controllers.

## Mobile regression coverage

At widths below 640 px the native shell truncates the session title without losing navigation, presents a one-line telemetry summary with an expandable exact breakdown, and lays out the composer controls for touch. An idle phone composer uses a short textarea plus one compact tool row; a running or exceptionally narrow constrained session may require a second tool row. System notices are folded to concise summaries with the original text available on expansion. The inspector exposes all six tabs and keeps its contextual actions on a separate row. The shared settings retain the alternate palette while stacking controls, dialogs and the save bar at narrow widths. `npm run test:mobile` checks synthetic in-memory controllers at 320, 360, 390 and 430 px (and desktop composer behavior) without any backend accounts or model calls. The live scratch E2E also checks actual header bounds with a long title, the telemetry popover, drawer/inspector controls and rendering. Set `E2E_SKIP_OS_ACCOUNTS=1` to avoid the account-card presence check during that live test.

## UI parity regression rule

A redesign may change styles but must not remove the stock UI's settings, account controls, message actions, session-origin markers, or inspector functions. Persistent HUD metrics should be concise; exact usage and child-agent history remain available through the inspector. Derive running state from the selected session lifecycle, not a stale usage receipt. Use actual mock-browser checks in Chinese and English plus desktop and phone widths before shipping; never use paid provider calls for these checks.

## Streaming timeline regression

The running turn is keyed by its input anchor even before the assistant's first durable part. Reasoning folds retain stable message/step identity across incremental live and committed updates, including token-only reasoning. The virtualizer and follow-to-bottom controller do not compete for scroll ownership; scrolling up to read history suspends follow. The alternate Web UI CI browser check drives the actual reducer and virtualized timeline with synthetic incremental commits and verifies the same 26px fold stays mounted, expansion survives commits, multiple thoughts stay distinct, and manual scrolling is respected at phone and desktop widths.

## Astra Persistent through Responses providers

GPT-6.3 Astra on a Responses adapter exposes an explicit Persistent option when the backend advertises `responses_persistent`. The adapter sends `reasoning.effort: "persistent"` on the chosen API route; acceptance is determined by that service. It does not use the ChatGPT subscription-specific account protocol. Native ChatGPT continues to require its separately verified policy. Persistent remains excluded from automatic effort and tier fallback, and is never replayed by the cache keeper. Migration 0037 retains existing tier bindings while permitting an Astra Persistent primary on a runtime-validated Responses provider.
