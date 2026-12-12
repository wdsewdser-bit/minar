# GPT-6.3 Astra Persistent: explicit Codex companion

This is a prompt-only integration slice, not a new Minar model selector. It uses the official local Codex app-server to run **GPT-6.3 Astra Persistent on an already signed-in ChatGPT subscription**. It never changes Minar's built-in ChatGPT, API, tier or model settings. It does not use Goals, substitute Max, select other models, forward tokens, perform login or make a paid Responses API fallback.

## Check and run

Use Node 24, an official Codex executable you trust, and a **dedicated Codex home you already authenticated**. The wrapper rejects a nonempty custom config file, does not look for credentials in other profiles, and does not forward API keys or proxy settings. On Windows, give the absolute path to the actual executable, not a command shim. For example:

```
node scripts/codex-persistent.mjs --codex-bin "C:\tools\codex.exe" --codex-home "C:\profiles\minar-codex" --check
node scripts/codex-persistent.mjs --codex-bin "C:\tools\codex.exe" --codex-home "C:\profiles\minar-codex" -- "Compare these three approaches and independently check your reasoning."
```

The check opens the local companion and reads its account type and model catalogue; it sends no model turn. A run needs a visible exact model ID with its own Persistent catalogue entry. Before sending one prompt, the companion must also confirm the exact model and reasoning mode, built-in OpenAI provider, standard service tier and read-only sandbox without tool-network access. The official runtime can still use its ChatGPT subscription; real turns consume its applicable allowance. A catalogue entry is not a guarantee the service will admit any particular run.

The working directory is a fresh empty scratch directory and no environment is assigned to the turn. This slice does **not** expose repositories, attachments, Minar tools, write permissions, hooks, plugins, apps, native subagents, or any approval path to grant access. App-server requests for approvals or other client actions are rejected. These are local tool restrictions, not a promise that the user prompt stays offline.

Press Ctrl+C to request an interrupt. An acknowledgement alone is not confirmation. If the official app-server disconnects or does not report a terminal event, the status is **unknown**. No new turn is submitted automatically; a reported model reroute is interrupted and not reported as a success.

The official app-server stores threads in the selected Codex profile. To continue a saved **idle** thread, add `--resume THREAD_ID` before `--` and supply a **new** prompt. This is not reattachment to an in-flight turn after the owned stdio process is lost. Keep the original thread ID rather than replay the original prompt on an uncertain outcome.

## Integration boundary and test

Stdout is JSON Lines. Consumers can branch on these discriminated events:

- `capability`: `model`, `effort`, `transport`, `auth`. This is an observation for this companion, not a routed Minar model.
- `thread`: `threadId`; `started`: `threadId`, `turnId`.
- `text_delta`: `threadId`, `turnId`, `itemId`, `text`.
- `finished`: `threadId`, `turnId` (nullable on a lost start), `status` (`completed`, `interrupted`, `failed`, `unknown`), optional `reason`.

A future Minar entry should let the local owner configure this as a separate companion, expose only the verified exact model and effort, use these run events and terminate only on the observed terminal state, and route Stop through the interrupt signal. It must not feed ordinary Minar sessions, workspaces, or authorization requests to the companion without a separate policy integration.

Run the fake-process fixtures with `node --test scripts/codex-persistent.test.mjs`. They do not launch a real Codex process or contact an account or model. This independent wrapper uses the [official public app-server protocol](https://developers.openai.com/blog/codex-as-a-platform) and the [public turn schema](https://github.com/openai/codex/blob/68bee04c62461278e97c4b88a9b04770aaa8539b/codex-rs/app-server-protocol/schema/typescript/v2/TurnStartParams.ts); it does not copy upstream runtime code.

## Enable the in-Minar panel

Disabled by default. The local operator, not the Web page, creates `codex-persistent.json` in the existing Minar `--auth-dir`:

```json
{
  "enabled": true,
  "codex_bin": "C:/tools/codex.exe",
  "codex_home": "C:/profiles/minar-codex"
}
```

The paths must be absolute, local and trusted. The file is read only as explicit configuration; no executable path or profile path can be passed over the Web endpoint. Open Minar on its loopback address as a local owner. The top bar offers a check but does not start an app-server until you click **检测支持**. Only the exact verified native capability shows **∞ 6.3 Astra** and lets you submit a prompt. The run revalidates the account, catalogue and effective thread settings before use. The checked capability expires after ten minutes or a configuration change.

A staged release contains the companion script in its checked-out release tree next to the executable. A release binary without that adjacent script, including a binary-only CLI copy, leaves the feature disabled. Only a debug source build may resolve the script from its own checkout. A frontend-only overlay does not change which script the backend launches.

This dedicated panel receives a new prompt only. It does not transfer the current conversation, files, tools or workspace, and does not change ordinary tier bindings or the existing ChatGPT provider. The result is a bounded in-memory view rather than durable Minar history. A restarted Minar instance cannot silently resume its lost run; a previous in-flight view reports an unknown result. Codex itself retains its own thread in the selected profile. The prompt passes by a private local subprocess pipe rather than the process command line.

A full hot deployment, brain restart, or loss of the supervising host can interrupt an isolated companion run and lose its in-memory output. The private pipe closing requests an interrupt when possible; it does not prove the Codex turn stopped. The panel does not guarantee background survival, completed cancellation, or automatic reattachment across a cutover.

For an isolated Linux integration test, build `CARGO_TARGET_DIR="$PWD/target" cargo build --locked -p harness-cli --bin harness` (the checked-in `.cargo/config.toml` otherwise sends builds to its `D:/harness-target` directory); then run `MINAR_FIXTURE_HARNESS="$PWD/target/debug/harness" node --test scripts/codex-persistent-minar.integration.mjs scripts/codex-persistent.test.mjs web/test/persistent-companion.test.ts`. It verifies the real Minar loopback server using a fake app-server only. The Unix fake executable shim is skipped on Windows.
