[简体中文](../zh-CN/operations/alternate-ui-functional-audit.md)

# Alternate WebUI functional audit

> Historical snapshot of the initial import, not the current alternate UI. The follow-up integration restores the shared stock settings, native model/account controls, ledger grouping and chat preferences inside the alternate shell; see [current integration notes](../../web-alt/INTEGRATION.md).

## Scope and decision

Compared the stock SolidJS frontend under `web/src` with the imported Minar UI
v1.0.2 source under `web-alt/src` (including the initial integration fixes).
The imported UI is an independent controller and view implementation, not a
theme of the existing frontend. The 62 distinct literal RPC `call`/`mutate`
methods found in each full source tree are the same. This does **not** establish
functional parity: some shared protocol methods and controller capabilities have
no corresponding UI control, and some controls change semantics.

The one directly countable category is advanced feature flags: stock
`FEATURE_FLAGS_META` lists 30 distinct keys, while alternate
`FEATURE_TOGGLES` exposes 7. **23 / 30 (76.7%) are absent** from that
category. This percentage is not a percentage of total product functionality.
Model, provider and history shortcomings are separate from those 23 flags.

Production should use the stock frontend and the optional Claude/ChatGPT skin
(`Appearance and general → Interface style`). The skin retains the stock
components, controller, RPC paths, storage, drafts, ledger grouping, and controls.
The original appearance remains selectable and the default. The fully separate
`web-alt/` frontend is experimental and is not a parity-guaranteed replacement.

## Regressions and partial implementations

| Area | Stock behavior | Imported alternate behavior | Impact / stock skin |
| --- | --- | --- | --- |
| Available models | Expandable provider groups, search, bulk enable/disable, selected tier protection, image badges, individual model limits, model output limits and provider limits. `ModelPool.tsx`, `ModelPoolGroup.tsx` | Flat model toggle list in `BasicSections.tsx`; no provider folding/bulk/limit editing. | High: all stock model pool behavior retained. |
| Model tiers | Main + fallback model, machine or project scope, default thinking, Ultra role settings, selection/validation; drafts survive changing sections. `ModelsSection.tsx` | Primary model/effort and Ultra defaults only, no fallback or project scope. | High: stock tier editors retained. |
| Custom model/provider edit | Edit existing provider, write-only direct key or environment key, model discovery on/off, manual model IDs, shared and per-model JSON request params, validation. `ProviderList`, `ProviderForm`, `providerDraft` | Add ID, URL, direct key and protocol, recheck/delete; add submits empty custom model list and lacks complete existing provider editor. | High: stock provider form retained. |
| Provider deletion | In-use references and explicit second confirmation; busy refusal; no automatic fallback. `ProviderDeletion.tsx` | Direct delete call with force=false; no equivalent second-confirmation management flow. | High: stock guard retained. |
| Multiple subscription accounts | ChatGPT and AGY login panels, account list/current account, re-login/import, switching, deletion, cooldown, auto rotation. `ChatGptLogin.tsx`, `AgyLogin.tsx`, `AccountPool.tsx` | No rendered account-pool management panels, despite generic controller methods. Claude channel selector alone does not provide those options. | High: stock account panels and rotation retained. |
| Advanced feature flags | 30 individually exposed, organized by category. `featureMeta.ts` | 7 individually exposed, remaining 23 missing (list below). | High: all stock flags retained. |
| Context controls | Global window/output, manual/automatic handoff percentages, picture TTL, per-model rendering style/selection, tool surface, anti-slump mode, per-session subagent override. `FeaturesSection.tsx` | Global window/output and basic default picture style; no full thresholds/TTL/model targeting/tool surface/override controls. | High: stock settings retained. |
| Cache keepalive | Global settings (interval, request caps, prefix floor, failure/quota conditions) and provider/model-specific lifetime, interval and count. `CacheKeepaliveCard`, `ModelPoolGroup` | Basic on/off switch only. | High: all stock settings retained. |
| Quota automation | Enabled, used-quota threshold, credits fallback. `QuotaAutomationCard` | Enabled and credits fallback; threshold editor omitted. | Medium: stock threshold retained. |
| Decision automation | Mode, caution, shadow mode, post-stop continuation confidence/timeout, prefetch backend/status/threshold, second stage, cost checking, file limits, subagent timeout/pricing, keys. `DecisionCard`, `DecisionAdvanced`, `DecisionKeys` | Basic auto tier/mode/prefetch/early stop toggles; much of the decision configuration absent. | High: stock decision settings retained. |
| Scheduled automations | Full `AutomationsCard` as part of Automation settings, including workspace/model routing. | Automation tab exists separately, but the settings page's full workflow entry is absent. | Partial: stock section retained. |
| MCP server settings | Server environment, allowed/blocked tools, timeout, enable/disable, edit, delete, reconnect and runtime catalog. `McpCard`, `McpServerForm`, `McpServerCard` | Basic add name/command/arguments, reconnect; eager toggle added by integration. No full edit form or tool/environment controls. | High: stock MCP settings retained. |
| Global settings state | Persistent local drafts across sections; single Save/Discard with partial failure results; unsaved navigation prompt. `Settings.tsx` | Individual save paths/simple immediate toggles; not equivalent cross-section transaction model. | High: stock save bar and drafts retained. |
| Ledger (user-reported) | Open tasks grouped by task ID, one collapsed finished-task group, per-task history folds, loose notes separate, pinned/evidence records. `LedgerTasks.tsx`, `LedgerTaskCard.tsx`, `ledgerView.ts` | Iterates raw `ledgerNotes()` with a single `For`; archived label is merely metadata and status logic, not the stock grouped/folded history. | High: stock ledger and grouping unchanged. |
| Run/usage details | Stock receipt and diagnostics components, per-response costs/turn details, cumulative usage added in stock. | Alternate receipt dialog and session lifetime card exist, but not all stock diagnostic view semantics and controls. | Partial: stock components unchanged. |
| Subagents | Native child session projection, team cards and grouped team usage by tier and keepalive, per-round and lifecycle views. `TeamCards.tsx`, `SubagentList.tsx` | Basic child detail, team cards and effort label; does not render stock `TeamUsage` tier/keeper receipt breakdown. | Partial: stock subagent components retained. |
| Session, timeline, permissions, diffs | Stock session/history/revert/attachment/approval, inspector/tool/turn components and tests. | Basic flows passed prior mock E2E (authentication, send/stream/stop, approvals, diff, wallpaper, math); this does not prove identical control coverage or behavior for all paths. | Partial / not exhaustively audited: stock implementation preserved rather than rebuilding. |

## The 23 missing feature flags

Compared exact keys of stock `FEATURE_FLAGS_META` and alternate
`FEATURE_TOGGLES` (current imported integration, not the original zip):

```
enable_in_turn_handoff
enable_rewind_squash
enable_rationale
enable_thinking_tail_strip
enable_inline_notes
enable_silent_preflight
enable_tier2_preflight
enable_browser
enable_web_search
enable_chat_image_preview
enable_anti_slump
soft_gate
enable_prefetch
agy_resident
agy_gateway
enable_mistake_notes
targeted_verify
trace_bundling
proof_carrying_patch
receipt_facts
compact_edit_ack
object_object_hint
numbered_experience
```

The seven that alternate does expose are skeletal handoff, Bash output
compression, text pictures, program pictures, handoff pictures, subagents and
turn quota.

## Verification scope

The solution adds an optional visual preference, not a new frontend controller.
No component from the alternate implementation replaces the stock model pool,
provider, account, ledger, settings, session, or run UI. Regression tests exercise
the stock model pool, custom provider submission, two account rotation controls,
appearance preview/discard/save and ledger closed-task fold using mock data.
Color/typography/radii/panel spacing were adapted from the MIT-licensed palette.
No backend provider/account configuration or real user session content was
changed by this audit or skin tests.

## Alternate-only visual extras

The first stock skin ports the palette, typography, rounded geometry and spacing. It does not port the alternate custom color editor, arbitrary theme JSON import/export, IndexedDB wallpaper/blur/focal controls, optional serif selector, KaTeX renderer or alternate statusline layout yet. These are new optional features of the alternate experiment, not stock functionality removed by the skin. Each should be integrated into stock separately with its own tests rather than replacing stock components.
