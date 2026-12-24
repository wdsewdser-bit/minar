# Claude Bridge 私有 Stdio JSON 行协议 / Claude Bridge Private Stdio JSON-Line Protocol — [protocol.json](protocol.json) (version, operations)

### Claude channel selection

The server persists **sdk** (default), **sdk_harness** (SDK subprocesses use the literal CLAUDE_CODE_ENTRYPOINT=harness), or **interactive_cli** (Windows ConPTY, one child per query). Active turns finish on their original channel; new turns use the selected channel. SDK modes share their normal profile. Interactive turns use only %USERPROFILE%/.harness/claude-cli. Native conversations cannot cross the profile boundary.

Interactive mode emits the same JSONL events but has a text-only surface: no tools/MCP, images, in-flight steer, rewind, fork, keepalive, tail stripping or in-turn context handoff. It derives assistant frames from the isolated transcript and quota from statusLine; independent quota refresh and live model discovery are unavailable. It stops the PTY process tree on interrupt or watchdog expiry and never acknowledges the workspace trust dialog. The user must sign in and review each workspace in the isolated CLI manually.

> 本文档定义 `bridge/claude/main.mjs` 与宿主（Rust `crates/providers/src/claude_bridge.rs`）之间的私有 stdio 通信协议。  
> This document specifies the private stdio protocol between `bridge/claude/main.mjs` and the host (`crates/providers/src/claude_bridge.rs`).

---

## 1. 传输与帧格式 / Transport & Framing

- **传输通道 / Transport**: `stdin`（宿主 → 桥接请求）与 `stdout`（桥接 → 宿主响应与异步事件）；`stderr` 仅用于人类可读的诊断日志，绝不承载协议帧。  
  `stdin` (host → bridge requests) and `stdout` (bridge → host responses & async events); `stderr` is strictly for diagnostic logs and never carries protocol frames.
- **编码与分隔 / Encoding & Delimiter**: UTF-8 单行 JSON（NDJSON / JSON Lines），每条消息以 `\n` 结尾，对象内严禁未转义换行。  
  UTF-8 newline-delimited JSON (NDJSON); every frame is a single JSON object terminated by `\n`.
- **唯一读取器模型 / Single-Reader Model**:
  - `main.mjs` 仅有一个 `stdin` 行读取器，解析后**立即异步派发**，绝不阻塞在单个回合完成上。  
    `main.mjs` attaches a single `stdin` reader and dispatches every frame immediately without awaiting turn completion.
  - `session.mjs` 每个活跃回合仅有一个后台流泵（`#activeReader` 防重入守卫），在 `Requesting` / `Gated` 期间持续排空事件流，不阻塞 `ping` / `status` / `steer` / `interrupt` / `shutdown`。  
    `session.mjs` runs a single stream pump per turn (guarded by `#activeReader`), continuously draining events so `ping` / `status` / `steer` / `interrupt` / `shutdown` are never blocked during `Requesting` or `Gated`.

---

## 2. 通用消息信封 / Message Envelopes

### 2.1 请求 / Request (`stdin`)

```json
{
  "id": "req-1",
  "op": "send_turn",
  "params": {}
}
```

### 2.2 响应 / Response (`stdout`, 1-to-1 with `id`)

成功 / Success:

```json
{
  "type": "response",
  "id": "req-1",
  "ok": true,
  "result": {}
}
```
失败 / Error:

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

### 2.3 异步事件 / Asynchronous Event (`stdout`)

```json
{
  "type": "event",
  "event": "state_changed",
  "session_id": "uuid-or-null",
  "turn_id": "turn-uuid-or-null",
  "state": "Idle",
  "ts": 1794758400000,
  "data": {}
}
```

---

## 3. 严格 8 态会话状态机 / Strict 8-State Session FSM

状态集合 / States:

1. `Closed` — 初始/已关闭态 / Initial or cleanly closed.
2. `Starting` — 正在启动自检（CLI 版本、SDK 可用性、`resumeSessionAt` / `--resume-session-at`）/ Startup self-check in progress.
3. `Idle` — 空闲边界，无活跃进程或流；**唯一允许执行 `.jsonl` 尾部剥离的状态**。剥离由会话特性 `enable_thinking_tail_strip` 控制：默认的 `ultra_saver` 与 `balanced` 预设开启，`vanilla_classic` 关闭；宿主总会在 `initialize` 中显式传入该值并按回合再次判定，仅当参数缺省时桥接自身回退为关闭 / Idle boundary with exited process; **only state where `.jsonl` tail stripping is permitted**. Stripping follows the `enable_thinking_tail_strip` session feature: on in the default `ultra_saver` preset and in `balanced`, off in `vanilla_classic`. The host always sends it in `initialize` and re-checks it per turn; the bridge's own fallback is off only when the param is omitted.
4. `Requesting` — 回合执行中（单泵读取事件流）/ Turn in flight (single pump reading stream).
5. `Gated` — 回合内存在未闭合 `tool_use`，等待工具结果或审批 / Open `tool_use` awaiting `tool_result` or gate approval (**`.jsonl` 剥离严格禁止 / tail strip forbidden**).
6. `Draining` — 已收到 `result` 或中断，排空剩余输出并等待子进程退出 / Result or interrupt received; draining tail frames and awaiting process exit.
7. `Stopping` — 正在终止子进程并清理句柄 / Terminating subprocess and cleaning up.
8. `Failed` / `Uncertain` — 第 8 态故障终止态：`Failed` 为确定性失败；`Uncertain` 为回合中途崩溃或异常退出，**绝不自动重跑** / Fault terminal state (#8): `Failed` for deterministic failure; `Uncertain` for mid-turn crash/EOF where side-effects are unknown (**never auto-retried**).

合法转换矩阵 / Allowed Transitions:

- `Closed` → `Starting`
- `Starting` → `Idle` | `Stopping` | `Failed` | `Uncertain`
- `Idle` → `Requesting` | `Stopping` | `Failed` | `Uncertain`
- `Requesting` → `Gated` | `Draining` | `Stopping` | `Failed` | `Uncertain`
- `Gated` → `Requesting` | `Draining` | `Stopping` | `Failed` | `Uncertain`
- `Draining` → `Idle` | `Stopping` | `Failed` | `Uncertain`
- `Stopping` → `Closed` | `Failed` | `Uncertain`
- `Failed` | `Uncertain` → `Stopping` | `Closed`

任何非法转换立即抛出 `INVALID_STATE_TRANSITION` 并推送 `error` 事件，**绝不静默吞掉**。  
Any illegal transition immediately returns `INVALID_STATE_TRANSITION` and emits an `error` event without silent ignoring.

---

## 4. 操作清单 / Operations (`op`)

| `op`                      | 允许状态 / Allowed States                                                               | 参数 / Params                                                                                                                                                                                                                    | 返回 / Result                                                                                                                                                                                                                                                                 |
| ------------------------- | --------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ping`                    | 任意 / Any                                                                              | `{}`                                                                                                                                                                                                                             | `{ pong: true, protocol_version, state, ts }`                                                                                                                                                                                                                                 |
| `initialize` / `start`    | `Closed`                                                                                | `{ cwd?, model?, system_prompt?, mcp_servers?, mcp_config_path?, session_id?, transcript_path?, backup_dir?, enable_thinking_tail_strip?, cli_executable? }`                                                                     | `{ protocol_version, state: "Idle", session_id, preferred_transport, capabilities, selfcheck, baseline }`                                                                                                                                                                     |
| `status` / `capabilities` | 任意 / Any                                                                              | `{}`                                                                                                                                                                                                                             | `{ state, session_id, turn_id, preferred_transport, capabilities, selfcheck, pending, last_turn_summary }`                                                                                                                                                                    |
| `send_turn` / `rewind`    | `Idle`                                                                                  | `{ prompt, session_id?, resume_session_at?, resume_drops_turn?, model?, effort?, max_thinking_tokens?, system_prompt?, mcp_servers?, mcp_config_path?, allowed_tools?, streaming_input?, poll_quota?, quota_run_id?, turn_id? }` | `{ accepted: true, turn_id, transport, rewind_used }`（非阻塞，事件异步推送 / non-blocking; events stream async）                                                                                                                                                             |
| `usage`                   | 已初始化 / Initialized                                                                  | `{ fresh?, run_id? }`                                                                                                                                                                                                            | `{ windows, observed_at_ms, stale }`；`fresh: true, run_id` 等待此回合最终 SDK `result` 触发的读数（含 `run_id`, `boundary_at_ms`）。未指定 `run_id` 时仍可做无输入探测 / waits for the named run’s final SDK result sample; without a run ID, a standalone input-free probe. |
| `steer`                   | `Requesting`, `Gated`                                                                   | `{ content }`                                                                                                                                                                                                                    | `{ queued: true, transport, turn_id }`                                                                                                                                                                                                                                        |
| `interrupt`               | `Requesting`, `Gated`                                                                   | `{ reason? }`                                                                                                                                                                                                                    | `{ interrupted: true, transport, receipt?                                                                                                                                                                                                                                     | request_id? }` |
| `strip_tail`              | **仅 `Idle`（无活跃流且无未闭合工具） / `Idle` only (exited process, zero open tools)** | `{ transcript_path?, session_id?, backup_dir?, dry_run? }`                                                                                                                                                                       | `{ changed, filePath, backupPath, strippedBlocks, droppedEntries, restored }`                                                                                                                                                                                                 |
| `shutdown` / `stop`       | 非 `Closed` / Non-`Closed`                                                              | `{ reason? }`                                                                                                                                                                                                                    | `{ state: "Closed" }`                                                                                                                                                                                                                                                         |

---

## 5. 事件清单 / Events (`event`)

- `state_changed`: `{ from, to, reason }`
- `warning`: `{ code, message, details }`
  - `SDK_UNAVAILABLE_OR_NO_REWIND`: SDK 不可用或不支持 `resumeSessionAt`，若 CLI 可用则切至 CLI 备用。
  - `CLI_UNAVAILABLE_OR_NO_REWIND`: CLI 不可用或不支持 `--resume-session-at`。
  - `REWIND_UNAVAILABLE_DEGRADED`: SDK 与 CLI 均不支持闪回，`capabilities.rewind_available=false`，退化为仅换窗瘦身。
  - `TAIL_STRIP_VERIFICATION_FAILED_RESTORED`: 尾部剥离写后校验失败，已从 `.bak-*` 备份自动还原。
  - `TAIL_STRIP_CACHE_MISS_DEGRADED`: 可归因的部分缓存失配；首次暂停尾部剥离三个已完成回合，第二次在本会话永久停用。 / An attributable partial cache miss pauses tail stripping for three completed turns on the first strike and disables it for the rest of the session on the second.
  - `TAIL_STRIP_RESTORED`: 三个暂停回合完成，恢复尾部剥离并清除 Rust 会话降级标记；保留首次失配记录。 / The cooldown elapsed; re-enable tail stripping and clear the Rust session's degraded flag, while retaining the first strike.
- `turn_started`: `{ turn_id, transport, model, rewind_used, resume_session_at }`
- `stream_message`: 透传归一化后的 Claude `stream-json` / SDK 事件（`system`、`assistant`、`user`、`rate_limit_event`、`control_response`、`result`）。
- `window_usage`: `{ usage, rejected_candidate? }`，仅用于计量，不改变原生会话。`usage` 为上一段结果（缺失时为 `null`），或被拒候选已观察到的计数。随后 `result.harness_window_result_usage` 为最后一段的独立计数；兼容字段 `result.usage` 仍为合计。 / Metering only: a completed window total (or `null`), or observed counters of a rejected candidate. The final result carries its last segment separately from the legacy aggregate.
- `steered`: `{ transport, content_length }`
- `interrupt_requested`: `{ reason, turn_id }`
- `turn_completed`: `{ turn_id, session_id, is_error, result_text, usage, cache_check, assistant_uuids, last_assistant_uuid, safe_rewind_anchor }`（`last_assistant_uuid` 为真实最后一条助手消息；`safe_rewind_anchor` 为工具闭合且含非思考内容、剥离后仍存在的安全闪回锚点；`assistant_uuids[].tool_closed` 仅表示工具闭合，`rewind_safe` 才表示可公开闪回 / `last_assistant_uuid` is the true final assistant entry; `safe_rewind_anchor` is the latest tool-closed entry containing non-thinking content; `assistant_uuids[].rewind_safe` marks executable checkpoints）
- `tail_stripped`: `{ changed, filePath, backupPath, strippedBlocks, droppedEntries }`
- `stderr`: `{ text }`
- `error`: `{ code, message, fatal, details }`

---

## 6. 闪回与尾部剥离退化规则 / Rewind & Tail-Strip Degradation Rules

1. **闪回优先级 / Rewind Priority**:
   - 闪回只使用本桥接从该会话实际输出中记录、且经工具闭合校验的 `safe_rewind_anchor`；显式 UUID 同样须通过此检查，未知/不安全 UUID 或无安全锚点时返回 `UNSAFE_REWIND_ANCHOR`，绝不回退到 `last_assistant_uuid`。
     Rewind only uses a tool-closed `safe_rewind_anchor` observed by this bridge for the target session that contains non-thinking content. Pure `thinking`/`redacted_thinking` entries are not checkpoints and are not added to the strip protection set; published anchors are retained while separate thinking entries can be deleted. Explicit UUIDs undergo the same check; unknown/unsafe UUIDs or a missing safe anchor return `UNSAFE_REWIND_ANCHOR`, never falling back to `last_assistant_uuid`.
   - 首选 `@anthropic-ai/claude-agent-sdk` 的 `query({ options: { resume, resumeSessionAt } })`。  
     Primary: Agent SDK `query()` with `resumeSessionAt`.
   - SDK 不可用或自检失败时，自动降级为本机 `claude` CLI `--resume <id> --resume-session-at <uuid>`。  
     Fallback: CLI `--resume <id> --resume-session-at <uuid>` when SDK is unavailable or fails self-check.
   - 两者均不可用时，置 `capabilities.rewind_available = false` 并发出 `REWIND_UNAVAILABLE_DEGRADED` 告警；调用带 `resume_session_at` 的请求将明确返回 `REWIND_UNAVAILABLE` 错误，退化为上层换窗瘦身。  
     If both fail, `capabilities.rewind_available = false` + `REWIND_UNAVAILABLE_DEGRADED` warning; rewind calls fail explicitly with `REWIND_UNAVAILABLE`, degrading to window handoff compaction.
2. **尾部剥离安全协议 / Tail-Strip Safety Protocol**:
   - **设计约束 / Design constraint**: 尾部剥离只在 `Idle` 且该会话 CLI 进程已退出时执行；不得与 CLI 写入并发运行。锁文件仅互斥本桥接自身的剥离器，CLI 追加者不持有此锁，因此它不提供对外部写入者的互斥保障。
     Tail stripping runs only in `Idle` after the session's CLI process has exited; it must not run concurrently with CLI writes. The lock file only serializes this bridge's own strippers; CLI appenders do not hold it, so it does not provide mutual exclusion against external writers.
   - **状态门禁 / State Guard**: 仅在 `Idle` 且无活跃子进程/query、无未闭合工具调用时允许；`Gated` / `Requesting` / `Draining` 期间调用返回 `STRIP_FORBIDDEN_IN_STATE`。
   - **原子写入与还原 / Backup & Atomic Restore**: 先备份至 `.bak-<timestamp>`（或指定 `backup_dir`）→ 写同目录临时文件 → 原子 `rename` → 回读校验（JSON 可解析、`parentUuid` 链连续无悬空无环、仅删除最后一个真实用户输入之后的 `thinking`/`redacted_thinking` 块）→ 校验失败自动从备份还原并告警。
   - **缓存命中核对 / Post-Strip Cache Guard**: 比较剥离前最后一个请求的缓存基线与剥离后首个请求的 `cache_read`，并使用这两个请求各自的实际模型。模型、原生会话或系统前缀变化、超出比较时窗、缺失实际请求数据，或基线/读量低于 `min_cacheable_prefix_tokens`（默认 1024，包括读量为 0）均在 `cache_check` 中记为不可比较，不降级。只有可比较的部分命中且 `cache_read < baseline - (620 + 120)` 才记一次失配。第一次暂停剥离；接下来第三个回合结束时、进入 `Idle` 前恢复，可为下一轮重新剥离。第二次永久停用。`tail_strip_guard: { strikes, cooldown_turns_remaining }` 在 `turn_completed` 中同步，由 Rust 在后续 `send_turn` / `rewind` 中带回，以便桥接进程重建后继续同一会话的守卫状态。
     Compare the last pre-strip request's cache baseline with the first post-strip request's cache read, using each request's actual model. Changes to the model, native session, or system prefix, an expired window, missing request data, or a baseline/read below `min_cacheable_prefix_tokens` (1024 by default, including zero reads) are incomparable and do not degrade. A comparable partial read below `baseline - (620 + 120)` counts as a strike. After the first strike, restore before `Idle` at the end of the third subsequent turn, allowing a new strip for the next turn. The second strike permanently disables stripping for the session. Rust mirrors the guard snapshot from `turn_completed` and returns it on subsequent turns so bridge process replacement does not reset it.

---

## 7. 常见错误码 / Error Codes

- `INVALID_JSON`, `INVALID_REQUEST`, `UNKNOWN_OP`, `INVALID_ARGUMENT`
- `INVALID_STATE_TRANSITION`, `READER_ALREADY_ACTIVE`
- `STRIP_FORBIDDEN_IN_STATE`, `CONCURRENT_TRANSCRIPT_MODIFICATION`, `TAIL_STRIP_VERIFICATION_FAILED`, `TAIL_STRIP_DISABLED`, `TRANSCRIPT_PATH_REQUIRED`, `UNSAFE_EXECUTABLE`, `SDK_EOF_WITHOUT_RESULT`, `INTERRUPT_CONTROL_REJECTED`, `INTERRUPT_CONTROL_TIMEOUT`
- `REWIND_UNAVAILABLE`, `UNSAFE_REWIND_ANCHOR`, `NO_TRANSPORT_AVAILABLE`
- `INVALID_STATE_FOR_STEER`, `INVALID_STATE_FOR_INTERRUPT`, `NO_ACTIVE_INPUT_STREAM`, `NO_ACTIVE_STREAM_TO_INTERRUPT`
- `CLI_EXITED_NONZERO`, `CLI_EOF_WITHOUT_RESULT`, `TURN_EXECUTION_FAILED`, `SESSION_STOPPED`
