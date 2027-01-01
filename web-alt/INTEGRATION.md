# Optional redesigned WebUI

> **Experimental frontend.** For production, use the original WebUI with the optional Claude/ChatGPT interface style in Appearance. It preserves the complete model, provider, account and ledger controls. See the [functional audit](../docs/operations/alternate-ui-functional-audit.md).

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

This is the default option. Old assets remain available for tabs already open. A fresh server/backend launch starts with its immutable stock frontend by design; repeat the alternate selection after a new hot deployment if wanted. The alternate frontend is not a drop-in replacement for every stock settings screen: advanced provider edits/account pools, custom model configuration, and some newer stock management views are intentionally still available through stock mode. The original settings and data are preserved. No web API that performs deployment or exposes local paths was added.

The context panel and HUD include session totals across descendants, cache read/write/output, known cost and explicit receipt coverage. Costs are not actual subscription bills. Missing observations are not zero. The context source labels distinguish mapped encodings/proxies and heuristic estimates; provider-reported counts take precedence. The latest subagent thinking label, handoff-picture and MCP lazy/eager settings have been integrated into the alternate UI.

## Verify without using real models

`npm run test:e2e` uses an isolated temporary harness home, local mock SSE endpoint, temporary authentication/database, and a headless browser. Supply the intended local executable via `HARNESS_BIN`. Do not point the test at the production database or a paid model. The alternate publisher has separate regression tests:

```powershell
node --test scripts/test/deploy-web-only.test.mjs
```
