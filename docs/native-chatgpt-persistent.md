# Native 6.3 Persistent in a Minar session

This change adds a separate **∞ 持久** choice alongside **最高 (Max)**
in the existing session model picker. It does not use a local executable,
an API key, a Goals loop, a helper panel, or another provider. The active
built-in ChatGPT account must advertise the exact `gpt-6.3-astra` model
and its Persistent/Responses Lite budget. Other connections do not get this
choice. Switching the selected model exits the mode.

The subscription adapter uses the [public Codex source](https://github.com/openai/codex/blob/24f95b8ce11b58453b2fc93c0c27e16b8a881034/codex-rs/core/src/client.rs)
for wire compatibility: Responses Lite, a distinct native reasoning value,
and existing Minar tools in the developer tool namespace. A native provider
rejection is an error, not an instruction to try Max or a different account.
This is not the separate public API beta request format. A compatibility
feature in open source is **not** evidence that a specific live account will
accept a request, particularly with tools.

The turn uses the active account and one time budget across its steps.
Its requests are not replayed for idle cache warming. For ordinary ChatGPT
requests, account rotation respects cooldowns and recalculates Fast for the
selected account (off, Team only by default, or all). A requested priority
tier is not proof that the provider served that tier.

Persistent quota handoff is separate from replaying a failed request. After
eligible root work pauses for quota, rotation can resume it in a new turn on
a compatible account. Background wakeups wait for quota resumption. New user
work, a stop or a changed model choice can invalidate the handoff.

A managed hot deployment can now park an eligible Persistent turn at a
transferable step boundary. After a successful switch, a durable
`deploy.continue` receipt lets the new brain continue it once. This is not
migration of an in-flight request. If handoff is blocked, wait for a safe
boundary or cancel the turn explicitly.

Migration 0032 admits the new distinct value in the existing session and run
constraints. Test it on a backup before production, and use a planned idle
deployment for the first schema upgrade. Do not assume an older release can
open a database with the new migration.

## Acceptance

- Offline: exercise catalogue gating, the exact wire and the original account,
  preservation of Max, tool outputs, and migration from schema 31.
- Before production enablement, use an isolated instance with the intended
  subscription account and a disposable workspace. Choose Max and verify the old
  option still works. Choose **∞ 持久**, send a short request that must use a
  harmless local tool, and verify the live endpoint accepts both the first
  Persistent request and the follow-up with the tool result. Try cancellation
  without an automatic retry. Do not use customer tasks or credentials in logs.
