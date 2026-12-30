<!-- source: docs/development/claude-bridge-protocol.md c194c1b04a14 -->

[English](../../development/claude-bridge-protocol.md)

# Claude 桥接协议

服务不直接和 Claude 通信。它启动一个小的 Node.js 程序 `bridge/claude/main.mjs`，由这个程序驱动官方的 Claude Agent SDK。这一页介绍两者之间的消息。

这是内部接口。两边都是 Minar 的一部分，总是一起更新。`bridge/claude/protocol.json` 里写着版本和操作列表；桥接程序的版本不同，服务就会拒绝它。

| 主题 | 一句话 |
|---|---|
| [通道](#通道) | 运行 Claude 的三种方式 |
| [消息](#消息) | 通过标准输入输出，每行一个 JSON 对象 |
| [状态](#状态) | 桥接程序正在做什么，允许哪些变化 |
| [操作](#操作) | 服务可以要求它做什么 |
| [事件](#事件) | 桥接程序主动报告什么 |
| [回退](#回退) | 从对话里以前的某个点继续 |
| [移除旧的思考内容](#移除旧的思考内容) | 在两轮之间缩短对话 |
| [错误代码](#错误代码) | 可能出什么错 |

## 通道

| 通道 | Claude 怎样运行 |
|---|---|
| `sdk`（默认） | 通过 Agent SDK。没有 SDK 时，桥接程序改用命令行工具 `claude` |
| `sdk_harness` | 同上，但子进程在 `CLAUDE_CODE_ENTRYPOINT` 里把自己标识为 `harness` |
| `interactive_cli` | 在隐藏的 Windows 控制台里运行交互式的 `claude` 程序，每轮一个进程 |

正在进行的一轮，会在它开始时的通道上做完。前两个通道使用用户平时的 Claude 配置目录。第三个使用自己的配置目录 `%USERPROFILE%\.harness\claude-cli`，所以对话不能在它们之间转移。

交互式通道发送同样的事件，提供同样的工具，但能做的事少一些：不能用图片，不能在一轮进行中接收消息，不能回退，不能分叉，没有缓存保活，一轮进行中也不能换窗。它从自己配置目录里的对话记录读取回答，从状态栏读取订阅额度。Claude 询问是否信任某个文件夹时，它绝不会代为确认：用户要在那个配置目录里登录一次，并对每个工作区确认一次。

## 消息

- 服务把请求写进 stdin，桥接程序把响应和事件写进 stdout。每条消息是单独一行里的一个 JSON 对象，用 UTF-8 编码，以 `\n` 结尾。
- stderr 里是给人看的日志，绝不会有消息。
- 请求可以写明它的 `protocol_version`。如果和桥接程序自己的版本不同，桥接程序用 `PROTOCOL_MISMATCH` 拒绝。
- stdin 或 stdout 关闭时，桥接程序先结束 Claude，再结束自己。
- 请求一到，桥接程序就开始处理，不等这一轮结束。所以 `ping`、`status`、`steer`、`interrupt` 和 `shutdown` 随时可用，Claude 正在回答时也一样。

一个请求。`id` 由服务选定，`params` 可以不写：

```json
{ "id": "req-1", "op": "send_turn", "params": { "prompt": "Hello" } }
```

随后有且只有一个响应，`id` 相同：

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

一个事件，随时可能到来：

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

## 状态

| 状态 | 含义 | 可以变成 |
|---|---|---|
| `Closed` | 没有启动，或者已经正常结束 | `Starting` |
| `Starting` | 检查 Claude 能不能启动，能不能回到以前的某个点 | `Idle`、`Stopping`、`Failed`、`Uncertain` |
| `Idle` | 等待下一轮。没有子进程，也没有打开的流 | `Requesting`、`Stopping`、`Failed`、`Uncertain` |
| `Requesting` | Claude 正在回答 | `Gated`、`Draining`、`Stopping`、`Failed`、`Uncertain` |
| `Gated` | Claude 调用了工具，正在等结果 | `Requesting`、`Draining`、`Stopping`、`Failed`、`Uncertain` |
| `Draining` | 回答已经结束或被中断，桥接程序正在读完剩下的输出 | `Idle`、`Stopping`、`Failed`、`Uncertain` |
| `Stopping` | 正在结束子进程 | `Closed`、`Failed`、`Uncertain` |
| `Failed` | 因为已知的错误而结束 | `Stopping`、`Closed` |
| `Uncertain` | 进程在一轮中途结束。没有人知道它已经做了什么，所以这一轮绝不会自动重做 | `Stopping`、`Closed` |

其他任何变化都会被拒绝，代码是 `INVALID_STATE_TRANSITION`，既写在响应里，也作为 `error` 事件发出。

## 操作

| 操作 | 允许的状态 | 参数 | 结果 |
|---|---|---|---|
| `ping` | 任何状态 | | `pong`、`protocol_version`、`state`、`ts` |
| `initialize` | `Closed` | `cwd`、`model`、`system_prompt`、`mcp_servers`、`mcp_config_path`、`session_id`、`transcript_path`、`env`、`cli_executable`、`enable_thinking_tail_strip`；都可以不写 | `protocol_version`、`state`、`session_id`、`preferred_transport`、`capabilities`、`selfcheck`、`baseline` |
| `status` | 任何状态 | | `state`、`session_id`、`turn_id`、`preferred_transport`、`capabilities`、`selfcheck`、`pending`、`last_turn_summary`、`hot_replace_ready` |
| `send_turn` | `Idle` | 见下文 | `accepted`、`turn_id`、`transport`、`rewind_used`。立刻返回；回答以事件的形式到来 |
| `rewind` | `Idle` | 和 `send_turn` 一样 | 同上，但 Claude 从最后一个安全点继续 |
| `steer` | `Requesting`、`Gated` | `content` | `queued`、`transport`、`turn_id` |
| `interrupt` | `Requesting`、`Gated` | `reason` | `interrupted`、`transport`，以及 `receipt` 或 `request_id` |
| `usage` | `initialize` 之后 | `fresh`、`run_id` | `windows`、`observed_at_ms`、`stale`：订阅额度。带上 `fresh` 和 `run_id` 时，是那一轮结束时读到的值 |
| `cache_baseline` | `Idle` | `transcript_path` | 以后再次发送同样的开头所需要的内容，或者 `null` |
| `restore_cache_baseline` | `Idle`，第一轮之前 | `transcript_path`、`recipe`、`mcp_script` | `restored` |
| `cache_keepalive` | `Idle` | `timeout_ms`（60000） | `usage`、`cost_usd`、`model_usage`、`output_truncated`、`max_output_tokens` |
| `strip_tail` | `Idle` | `transcript_path`、`session_id`、`protected_uuids`、`drain_timeout_ms`（2500） | `changed`、`filePath`、`backupPath`、`strippedBlocks`、`droppedEntries`、`restored` |
| `hot_arm`、`hot_park_wait`、`hot_park_stream`、`hot_fence`、`hot_release`、`hot_terminate` | 一轮进行中 | `deploy_id` 等 | 热更新时使用：让消息在安全点停下，好让新服务接手 |
| `shutdown` | 任何状态 | `reason` | `state`。随后程序结束 |

`send_turn` 的参数：

| 参数 | 含义 |
|---|---|
| `prompt` | 消息，必填 |
| `session_id`、`transcript_path` | 要继续的 Claude 对话，以及它的文件 |
| `resume_session_at` | 先回到这一条 |
| `model`、`effort`、`max_thinking_tokens`、`system_prompt`、`env` | 这一轮的设置 |
| `mcp_servers`、`mcp_config_path` | Claude 可以用的工具 |
| `transport` | `sdk` 或 `cli`。不写表示用自检选出的那一个 |
| `streaming_input` | 让输入一直开着，这样 `steer` 才能加入消息 |
| `context_handoff`、`input_boundary_endpoint`、`team_updates_endpoint`、`team_resume`、`team_root` | 本机地址和标记，用来在一轮进行中换窗和送达消息 |
| `poll_quota`、`quota_run_id` | 在这一轮结束时读取订阅额度 |
| `tail_strip_guard` | [缓存检查](#移除旧的思考内容)的状态，由服务保存 |
| `turn_id` | 这一轮的名字。不写就由桥接程序取一个 |

## 事件

| 事件 | `data` 的内容 |
|---|---|
| `state_changed` | `from`、`to`、`reason` |
| `turn_started` | `turn_id`、`transport`、`model`、`rewind_used`、`resume_session_at` |
| `stream_message` | Claude 发来的一条消息：`system`、`assistant`、`user`、`stream_event`、`control_response` 或 `result`。服务不读的 `stream_event` 不发送，除非已经有十秒没有发送过别的消息 |
| `window_handoff` | `session_id`、`previous_session_id`。Claude 在新的对话里继续同一轮 |
| `window_usage` | `usage`、`rejected_candidate`。这一轮进行中结束的窗口，或者被丢弃的一次尝试，用了多少 token。只用于计数。最后的 `result` 里，`harness_window_result_usage` 是最后一个窗口的用量，`usage` 是总和 |
| `quota` | 订阅额度 |
| `steered` | `transport`、`content_length` |
| `interrupt_requested` | `reason`、`turn_id` |
| `turn_completed` | 这一轮的总结，见下文 |
| `tail_stripped` | `changed`、`filePath`、`backupPath`、`strippedBlocks`、`droppedEntries` |
| `tail_strip_cache_check` | [缓存检查](#移除旧的思考内容)的结果 |
| `hot_parked`、`hot_fence` | `deploy_id` |
| `stderr` | `text` |
| `warning` | `code`、`message`、`details` |
| `error` | `code`、`message`、`details`、`fatal` |

`turn_completed` 最重要的字段：

| 字段 | 含义 |
|---|---|
| `is_error`、`result_text`、`stop_reason` | 这一轮怎样结束 |
| `usage` | token 数：每个请求的、最后一个请求的，以及总数 |
| `assistant_uuids` | 回答里的每一条。`tool_closed` 表示那里没有未完成的工具调用；只有 `rewind_safe` 才表示 Claude 能回到那里 |
| `last_assistant_uuid` | 回答的最后一条 |
| `safe_rewind_anchor` | 能回到的最后一条 |

打开 `context_handoff.draw_programs` 后，一批工具调用结束时，桥接会向服务端要这批 `run_code` 程序的图片（`draw_programs`）。如果有图片，就让 CLI 停在这一批，把图片写进对话文件、放在结果前面，再用一句很短的提示接着同一段对话。CLI 停下时还会写一行“被钩子叫停”，Claude 会在下一次请求前读到它。桥接把这一行换成一条 CLI 只显示、从不发送的回答（`isVirtual`）。如果那里什么都没有，CLI 会替 Claude 回一句 “No response requested.”。这仍算同一轮，也不会发送 `window_handoff`。交互式通道和命令行传输不这样做。

## 回退

`resume_session_at` 让 Claude 从对话里以前的某一条继续。桥接程序在这个对话的文件里查找这一条。它必须是 Claude 的回答，除了思考还有别的内容，并且没有调用工具。对其他任何一条，桥接程序都回答 `UNSAFE_REWIND_ANCHOR`；它绝不会自己另选一个点。

它使用 SDK 的 `resumeSessionAt`；没有 SDK 时，使用 `claude --resume <id> --resume-session-at <uuid>`。如果两种都不行，桥接程序会报告 `rewind_available: false` 和警告 `REWIND_UNAVAILABLE_DEGRADED`。这时要求回退会失败，代码是 `REWIND_UNAVAILABLE`，Minar 改为开一个新窗口。

## 移除旧的思考内容

Claude 把以前回答里的思考留在对话文件里，之后的每个请求都要为它付费。Tail strip 在两轮之间，把最后一条用户消息之后的思考块删掉。它由功能开关 `enable_thinking_tail_strip` 控制：在默认的 `ultra_saver` 预设和 `balanced` 里打开，在 `vanilla_classic` 里关闭。服务随 `initialize` 发送这个值。没有收到这个值时，桥接程序就不删。

对话文件属于 Claude，所以规则很严格：

- 只有处于 `Idle`、会话的 CLI 进程已经退出、并且没有未完成的工具调用时才允许。否则桥接程序回答 `STRIP_FORBIDDEN_IN_STATE`。
- 绝不能和 Claude 写文件同时进行。锁文件只能让这个桥接程序自己的几次删除排队；往文件里追加内容的 CLI 不持有这把锁，所以它挡不住别的程序。
- 桥接程序先在主目录的 `tmp/claude-transcripts` 里做备份，再在旧文件旁边写一个新文件，然后把两者对调。之后它把结果读回来检查：每一行都必须是有效的 JSON，各条之间的链必须完整，除了思考块什么都不能少。只要有一项不满足，它就恢复备份，并发送 `TAIL_STRIP_VERIFICATION_FAILED_RESTORED`。

只有供应商仍然认得对话的开头，删除才划算。所以桥接程序比较两个请求：删除之前的最后一个，和删除之后的第一个。如果第二个从缓存里读到的明显更少，比预期少 740 个 token 以上，就算一次未命中。

| 未命中 | 会怎样 |
|---|---|
| 第一次 | `TAIL_STRIP_CACHE_MISS_DEGRADED`。接下来做完的三轮都不删，然后是 `TAIL_STRIP_RESTORED` |
| 第二次 | 这个会话之后都不再删 |

如果比较说明不了问题，就跳过它：模型不同、对话不同、指令不同、间隔超过四分钟、缺少数字，或者 token 数少到供应商根本不会缓存（1024）。`turn_completed` 用 `tail_strip_guard` 带上这个计数。服务在下一轮把它发回来，所以桥接程序重启之后会接着数。

## 错误代码

| 类别 | 代码 |
|---|---|
| 请求 | `INVALID_JSON`、`INVALID_REQUEST`、`INVALID_ARGUMENT`、`UNKNOWN_OP`、`PROTOCOL_MISMATCH`、`INTERNAL_ERROR` |
| 状态 | `INVALID_STATE_TRANSITION`、`READER_ALREADY_ACTIVE`、`INVALID_STATE_FOR_STEER`、`INVALID_STATE_FOR_INTERRUPT`、`NO_ACTIVE_INPUT_STREAM`、`NO_ACTIVE_STREAM_TO_INTERRUPT`、`HANDOFF_IN_PROGRESS`、`SESSION_STOPPED` |
| 启动和回退 | `INITIALIZE_FAILED`、`NO_TRANSPORT_AVAILABLE`、`UNSAFE_EXECUTABLE`、`REWIND_UNAVAILABLE`、`UNSAFE_REWIND_ANCHOR` |
| 一轮 | `TURN_EXECUTION_FAILED`、`SDK_EOF_WITHOUT_RESULT`、`CLI_EOF_WITHOUT_RESULT`、`CLI_EXITED_NONZERO`、`CONTROL_REQUEST_REJECTED`、`CONTROL_REQUEST_TIMEOUT`、`CHILD_FORCE_KILL_UNCONFIRMED` |
| 换窗 | `AUTO_HANDOFF_UNAVAILABLE`、`AUTO_HANDOFF_SKIPPED`、`AUTO_HANDOFF_FAILED`、`SAFETY_HANDOFF_UNAVAILABLE`、`SAFETY_HANDOFF_FAILED`、`HANDOFF_PREFIX_TOO_LARGE`、`HANDOFF_COMMIT_UNCERTAIN` |
| 热更新 | `HOT_ALREADY_ARMED`、`HOT_NOT_PARKED` |
| Tail strip | `STRIP_FORBIDDEN_IN_STATE`、`TAIL_STRIP_DISABLED`、`TRANSCRIPT_PATH_REQUIRED`、`CONCURRENT_TRANSCRIPT_MODIFICATION`、`TAIL_STRIP_VERIFICATION_FAILED` |
| 缓存保活 | `KEEPALIVE_BUSY`、`KEEPALIVE_NO_BASELINE`、`KEEPALIVE_PREFIX_CHANGED`、`KEEPALIVE_FAILED` |
| 交互式通道 | 以 `PTY_` 开头的代码 |

`warning` 事件不会让这一轮结束：

| 类别 | 代码 |
|---|---|
| 自检 | `NODE_TOO_OLD`：这个版本的 Node.js 运行不了 Claude。`SDK_UNAVAILABLE_OR_NO_REWIND`、`CLI_UNAVAILABLE_OR_NO_REWIND`：运行 Claude 的两种方式里，有一种用不了，或者不能回退。`REWIND_UNAVAILABLE_DEGRADED`：两种都不行。`TAIL_STRIP_SELFCHECK_FAILED`、`INTERACTIVE_CLI_DEGRADED` |
| 一轮 | `CLI_NON_JSON_STDOUT`、`BATCH_TRANSCRIPT_UNCONFIRMED`、`IN_TURN_HANDOFF_UNAVAILABLE`、`INTERRUPT_CONTROL_REJECTED`、`INTERRUPT_CONTROL_TIMEOUT`、`CHILD_KILL_TIMEOUT_FORCE_TREE`、`ULTRA_OFFER_FAILED`、`ULTRA_SENT_UNCONFIRMED` |
| Tail strip | `TAIL_STRIP_CACHE_MISS_DEGRADED`、`TAIL_STRIP_RESTORED`、`TAIL_STRIP_VERIFICATION_FAILED_RESTORED`、`TAIL_STRIP_RESTORE_SKIPPED_CONCURRENT_APPEND`、`TAIL_STRIP_CONCURRENT_MODIFICATION` |
