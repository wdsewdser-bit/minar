[简体中文](../zh-CN/development/claude-bridge-protocol.md)

# Claude bridge protocol

The server does not talk to Claude directly. It starts a small Node.js program, `bridge/claude/main.mjs`, which drives the official Claude Agent SDK. This
page describes the messages between the two.

This is a private interface. Both sides are part of Minar and are always updated together. `bridge/claude/protocol.json` holds the version and the list of
operations; the server refuses a bridge with another version.

| Topic | In short |
|---|---|
| [Channels](#channels) | Three ways to run Claude |
| [Messages](#messages) | One JSON object per line over stdin and stdout |
| [States](#states) | What the bridge is doing, and which changes are allowed |
| [Operations](#operations) | What the server can ask for |
| [Events](#events) | What the bridge reports on its own |
| [Going back](#going-back) | Continuing from an earlier point of a conversation |
| [Removing old thinking](#removing-old-thinking) | Making a conversation smaller between turns |
| [Error codes](#error-codes) | What can go wrong |

## Channels

| Channel | How Claude runs |
|---|---|
| `sdk` (default) | Through the Agent SDK. If the SDK is missing, the bridge uses the command line tool `claude` instead |
| `sdk_harness` | The same, but the child processes identify themselves as `harness` in `CLAUDE_CODE_ENTRYPOINT` |
| `interactive_cli` | The interactive `claude` program in a hidden Windows console, one process per turn |

A running turn finishes on the channel it started with. The first two channels use the normal Claude profile of the user. The third uses its own profile in
`%USERPROFILE%\.harness\claude-cli`, so a conversation cannot move between them.

The interactive channel sends the same events and offers the same tools, but it can do less: no images, no messages during a turn, no going back, no
branches, no cache keepalive, no window change during a turn. It reads the answer from the transcript of its own profile and the subscription limits from
the status line. It never confirms Claude's question whether a folder is trusted: the user signs in and confirms each workspace once in that profile.

## Messages

- The server writes requests to stdin. The bridge writes responses and events to stdout. Each message is one JSON object on one line, encoded in UTF-8 and
  ended by `\n`.
- stderr carries log text for people, never messages.
- A request may name its `protocol_version`. The bridge refuses another version than its own with `PROTOCOL_MISMATCH`.
- When stdin or stdout closes, the bridge ends Claude and then itself.
- The bridge starts work on each request at once and does not wait for the turn to end. `ping`, `status`, `steer`, `interrupt` and `shutdown` therefore
  work at any time, also while Claude is answering.

A request. `id` is chosen by the server, `params` may be missing:

```json
{ "id": "req-1", "op": "send_turn", "params": { "prompt": "Hello" } }
```

Exactly one response follows, with the same `id`:

```json
{ "type": "response", "id": "req-1", "ok": true, "result": {} }
```

```json
{
  "type": "response",
  "id": "req-1",
  "ok": false,
  "error": {
    "code": "INVALID_STATE_TRANSITION",
    "message": "Illegal state transition: Gated -> Idle",
    "details": { "from": "Gated", "to": "Idle" }
  }
}
```

An event. It can arrive at any time:

```json
{
  "type": "event",
  "event": "state_changed",
  "session_id": null,
  "turn_id": null,
  "state": "Idle",
  "ts": 1794758400000,
  "data": { "from": "Starting", "to": "Idle", "reason": "selfcheck_complete" }
}
```

## States

| State | Meaning | Can change to |
|---|---|---|
| `Closed` | Not started, or ended cleanly | `Starting` |
| `Starting` | Checks that Claude can be started and can go back to an earlier point | `Idle`, `Stopping`, `Failed`, `Uncertain` |
| `Idle` | Waits for the next turn. No child process and no open stream | `Requesting`, `Stopping`, `Failed`, `Uncertain` |
| `Requesting` | Claude is answering | `Gated`, `Draining`, `Stopping`, `Failed`, `Uncertain` |
| `Gated` | Claude called tools and waits for their results | `Requesting`, `Draining`, `Stopping`, `Failed`, `Uncertain` |
| `Draining` | The answer ended or was interrupted; the bridge reads the rest of the output | `Idle`, `Stopping`, `Failed`, `Uncertain` |
| `Stopping` | The child process is being ended | `Closed`, `Failed`, `Uncertain` |
| `Failed` | Ended with a known error | `Stopping`, `Closed` |
| `Uncertain` | The process ended in the middle of a turn. Nobody knows what it had already done, so the turn is never repeated automatically | `Stopping`, `Closed` |

Any other change is refused with `INVALID_STATE_TRANSITION`, in the response and as an `error` event.

## Operations

| Operation | Allowed in | Parameters | Result |
|---|---|---|---|
| `ping` | any state | | `pong`, `protocol_version`, `state`, `ts` |
| `initialize` | `Closed` | `cwd`, `model`, `system_prompt`, `mcp_servers`, `mcp_config_path`, `session_id`, `transcript_path`, `env`, `cli_executable`, `enable_thinking_tail_strip`; all optional | `protocol_version`, `state`, `session_id`, `preferred_transport`, `capabilities`, `selfcheck`, `baseline` |
| `status` | any state | | `state`, `session_id`, `turn_id`, `preferred_transport`, `capabilities`, `selfcheck`, `pending`, `last_turn_summary`, `hot_replace_ready` |
| `send_turn` | `Idle` | See below | `accepted`, `turn_id`, `transport`, `rewind_used`. Returns at once; the answer arrives as events |
| `rewind` | `Idle` | As `send_turn` | The same, but Claude continues from the last safe point |
| `steer` | `Requesting`, `Gated` | `content` | `queued`, `transport`, `turn_id` |
| `interrupt` | `Requesting`, `Gated` | `reason` | `interrupted`, `transport`, and `receipt` or `request_id` |
| `usage` | after `initialize` | `fresh`, `run_id` | `windows`, `observed_at_ms`, `stale`: the subscription limits. With `fresh` and `run_id`, the reading taken at the end of that turn |
| `cache_baseline` | `Idle` | `transcript_path` | What is needed to send the same beginning again later, or `null` |
| `restore_cache_baseline` | `Idle`, before the first turn | `transcript_path`, `recipe`, `mcp_script` | `restored` |
| `cache_keepalive` | `Idle` | `timeout_ms` (60000) | `usage`, `cost_usd`, `model_usage`, `output_truncated`, `max_output_tokens` |
| `strip_tail` | `Idle` | `transcript_path`, `session_id`, `protected_uuids`, `drain_timeout_ms` (2500) | `changed`, `filePath`, `backupPath`, `strippedBlocks`, `droppedEntries`, `restored` |
| `hot_arm`, `hot_park_wait`, `hot_park_stream`, `hot_fence`, `hot_release`, `hot_terminate` | during a turn | `deploy_id` and others | Used by a hot update: stop the flow of messages at a safe point so that the new server can take over |
| `shutdown` | any state | `reason` | `state`. The program ends afterwards |

Parameters of `send_turn`:

| Parameter | Meaning |
|---|---|
| `prompt` | The message. Required |
| `session_id`, `transcript_path` | The Claude conversation to continue, and its file |
| `resume_session_at` | Go back to this entry first |
| `model`, `effort`, `max_thinking_tokens`, `system_prompt`, `env` | Settings of this turn |
| `mcp_servers`, `mcp_config_path` | The tools Claude may use |
| `transport` | `sdk` or `cli`. Missing means: the one the self-check preferred |
| `streaming_input` | Keep the input open, so that `steer` can add messages |
| `context_handoff`, `input_boundary_endpoint`, `team_updates_endpoint`, `team_resume`, `team_root` | Local addresses and marks for changing the window and delivering messages during a turn |
| `poll_quota`, `quota_run_id` | Read the subscription limits at the end of the turn |
| `tail_strip_guard` | State of the [cache check](#removing-old-thinking), kept by the server |
| `turn_id` | Name of the turn. Missing means: the bridge chooses one |

## Events

| Event | Content of `data` |
|---|---|
| `state_changed` | `from`, `to`, `reason` |
| `turn_started` | `turn_id`, `transport`, `model`, `rewind_used`, `resume_session_at` |
| `stream_message` | One message from Claude: `system`, `assistant`, `user`, `stream_event`, `control_response` or `result`. A `stream_event` that the server does not read is left out, unless nothing else was sent for ten seconds |
| `window_handoff` | `session_id`, `previous_session_id`. Claude continues the same turn in a new conversation |
| `window_usage` | `usage`, `rejected_candidate`. Tokens of a window that ended during the turn, or of an attempt that was thrown away. Used only for counting. The final `result` holds the last window in `harness_window_result_usage` and the sum in `usage` |
| `quota` | The subscription limits |
| `steered` | `transport`, `content_length` |
| `interrupt_requested` | `reason`, `turn_id` |
| `turn_completed` | The summary of the turn, see below |
| `tail_stripped` | `changed`, `filePath`, `backupPath`, `strippedBlocks`, `droppedEntries` |
| `tail_strip_cache_check` | The result of the [cache check](#removing-old-thinking) |
| `hot_parked`, `hot_fence` | `deploy_id` |
| `stderr` | `text` |
| `warning` | `code`, `message`, `details` |
| `error` | `code`, `message`, `details`, `fatal` |

The most important fields of `turn_completed`:

| Field | Meaning |
|---|---|
| `is_error`, `result_text`, `stop_reason` | How the turn ended |
| `usage` | Tokens per request, of the last request and in total |
| `assistant_uuids` | Every entry of the answer. `tool_closed` says that no tool call is open there; only `rewind_safe` says that Claude can go back to it |
| `last_assistant_uuid` | The last entry of the answer |
| `safe_rewind_anchor` | The last entry one can go back to |

With `context_handoff.draw_programs`, the bridge asks the server after a batch of tool calls for pictures of the `run_code` programs (`draw_programs`). If there are any, it stops the CLI at that batch, writes the pictures into the transcript in front of the results, and resumes the same conversation with a short prompt. The CLI has then also written a line that a hook stopped it, which Claude would read before its next request. The bridge puts an answer in its place that the CLI shows but never sends (`isVirtual`). Without any line there, the CLI would answer for Claude: “No response requested.” The turn stays one turn and no `window_handoff` is sent. The interactive channel and the command-line transport do not do this.

## Going back

`resume_session_at` lets Claude continue from an earlier entry of a conversation. The bridge looks the entry up in the file of this conversation. It must
be an answer of Claude that contains more than thinking and calls no tool. For any other entry the bridge answers `UNSAFE_REWIND_ANCHOR`; it never chooses
another point on its own.

It uses `resumeSessionAt` of the SDK, or `claude --resume <id> --resume-session-at <uuid>` if the SDK is not available. If neither works, the bridge
reports `rewind_available: false` and the warning `REWIND_UNAVAILABLE_DEGRADED`. A request to go back then fails with `REWIND_UNAVAILABLE`, and Minar
starts a new window instead.

## Removing old thinking

Claude keeps the thinking of earlier answers in its conversation file, and every later request pays for it. Tail strip removes the thinking blocks after
the last user message, between two turns. The feature switch `enable_thinking_tail_strip` controls it: on in the default `ultra_saver` preset and in
`balanced`, off in `vanilla_classic`. The server sends the value with `initialize`. If it is missing, the bridge does not strip.

The conversation file belongs to Claude, so the rules are strict:

- It is allowed only in `Idle` after the session's CLI process has exited, and with no open tool call. Otherwise the bridge answers
  `STRIP_FORBIDDEN_IN_STATE`.
- It must never run at the same time as Claude writes. The lock file only serializes this bridge's own strippers; CLI appenders do not hold it, so it does
  not keep other programs out.
- The bridge makes a backup in `tmp/claude-transcripts` of the home directory, writes a new file next to the old one and swaps them. Then it reads the
  result back: every line must be valid JSON, the chain of entries must be complete, and nothing but thinking blocks may be gone. If one of these fails, it
  restores the backup and sends `TAIL_STRIP_VERIFICATION_FAILED_RESTORED`.

Stripping pays off only if the provider still recognises the beginning of the conversation. So the bridge compares two requests: the last one before
stripping and the first one after it. If the second read clearly less from the cache, more than 740 tokens below the expected value, that is a miss.

| Miss | What happens |
|---|---|
| First | `TAIL_STRIP_CACHE_MISS_DEGRADED`. No stripping for three completed turns, then `TAIL_STRIP_RESTORED` |
| Second | No stripping for the rest of the session |

The comparison is skipped if it would say nothing: another model, another conversation, other instructions, more than four minutes in between, missing
numbers, or fewer tokens than the provider caches at all (1024). `turn_completed` carries the count as `tail_strip_guard`. The server sends it back with
the next turn, so a restarted bridge continues with it.

## Error codes

| Group | Codes |
|---|---|
| Request | `INVALID_JSON`, `INVALID_REQUEST`, `INVALID_ARGUMENT`, `UNKNOWN_OP`, `PROTOCOL_MISMATCH`, `INTERNAL_ERROR` |
| State | `INVALID_STATE_TRANSITION`, `READER_ALREADY_ACTIVE`, `INVALID_STATE_FOR_STEER`, `INVALID_STATE_FOR_INTERRUPT`, `NO_ACTIVE_INPUT_STREAM`, `NO_ACTIVE_STREAM_TO_INTERRUPT`, `HANDOFF_IN_PROGRESS`, `SESSION_STOPPED` |
| Start and going back | `INITIALIZE_FAILED`, `NO_TRANSPORT_AVAILABLE`, `UNSAFE_EXECUTABLE`, `REWIND_UNAVAILABLE`, `UNSAFE_REWIND_ANCHOR` |
| Turn | `TURN_EXECUTION_FAILED`, `SDK_EOF_WITHOUT_RESULT`, `CLI_EOF_WITHOUT_RESULT`, `CLI_EXITED_NONZERO`, `CONTROL_REQUEST_REJECTED`, `CONTROL_REQUEST_TIMEOUT`, `CHILD_FORCE_KILL_UNCONFIRMED` |
| Window change | `AUTO_HANDOFF_UNAVAILABLE`, `AUTO_HANDOFF_SKIPPED`, `AUTO_HANDOFF_FAILED`, `SAFETY_HANDOFF_UNAVAILABLE`, `SAFETY_HANDOFF_FAILED`, `HANDOFF_PREFIX_TOO_LARGE`, `HANDOFF_COMMIT_UNCERTAIN` |
| Hot update | `HOT_ALREADY_ARMED`, `HOT_NOT_PARKED` |
| Tail strip | `STRIP_FORBIDDEN_IN_STATE`, `TAIL_STRIP_DISABLED`, `TRANSCRIPT_PATH_REQUIRED`, `CONCURRENT_TRANSCRIPT_MODIFICATION`, `TAIL_STRIP_VERIFICATION_FAILED` |
| Cache keepalive | `KEEPALIVE_BUSY`, `KEEPALIVE_NO_BASELINE`, `KEEPALIVE_PREFIX_CHANGED`, `KEEPALIVE_FAILED` |
| Interactive channel | Codes that begin with `PTY_` |

A `warning` event does not end the turn:

| Group | Codes |
|---|---|
| Self-check | `NODE_TOO_OLD`: Claude cannot run with this version of Node.js. `SDK_UNAVAILABLE_OR_NO_REWIND`, `CLI_UNAVAILABLE_OR_NO_REWIND`: one of the two ways to run Claude is missing or cannot go back. `REWIND_UNAVAILABLE_DEGRADED`: neither can. `TAIL_STRIP_SELFCHECK_FAILED`, `INTERACTIVE_CLI_DEGRADED` |
| Turn | `CLI_NON_JSON_STDOUT`, `BATCH_TRANSCRIPT_UNCONFIRMED`, `IN_TURN_HANDOFF_UNAVAILABLE`, `INTERRUPT_CONTROL_REJECTED`, `INTERRUPT_CONTROL_TIMEOUT`, `CHILD_KILL_TIMEOUT_FORCE_TREE`, `ULTRA_OFFER_FAILED`, `ULTRA_SENT_UNCONFIRMED` |
| Tail strip | `TAIL_STRIP_CACHE_MISS_DEGRADED`, `TAIL_STRIP_RESTORED`, `TAIL_STRIP_VERIFICATION_FAILED_RESTORED`, `TAIL_STRIP_RESTORE_SKIPPED_CONCURRENT_APPEND`, `TAIL_STRIP_CONCURRENT_MODIFICATION` |
