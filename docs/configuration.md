# Configuration

Settings live in three places:

- **Settings page**: feature switches, tiers and providers. This is where to change things day to day.
- **`config.json`** in the Minar home directory (`~/.harness` by default): read when the server starts.
- **Environment variables**: read when the process that uses them starts. Nothing here is needed for normal use.

## Feature switches

Switches are stored in the database, not in `config.json`. A new session copies the machine's
switches. Saving a machine switch also moves existing sessions along, but only where the session
still has the previous machine value: a session that was customised keeps its own choice, and a
subagent keeps what it was dispatched with. Three switches work differently:

- `enable_browser` is fixed when a session is created.
- `enable_mistake_notes` and `enable_turn_quota` have one value for the whole machine.

The columns are the three presets. `ultra_saver` is the default.

| Switch | ultra_saver | balanced | vanilla_classic | What it does |
|---|---|---|---|---|
| `tool_surface_mode` | compact_2 | classic_tools | classic_tools | `compact_2` gives the model `run_code` and a few control tools; `classic_tools` lists every tool |
| `enable_skeletal_handoff` | on | on | off | Compress old history and continue in a new window when the context fills up |
| `enable_claude_in_turn_handoff` | on | on | on | Let a long Claude turn change windows between two tool calls. Needs `enable_skeletal_handoff` |
| `handoff_soft_remind_percent` | empty | empty | empty | When to start asking for a handoff, 10 to 95. Empty means 75 on Claude and 65 elsewhere |
| `handoff_force_percent` | empty | empty | empty | The upper handoff line, 15 to 99 and above the soft one. Empty means 90 on Claude and 75 elsewhere |
| `image_ttl_turns` | 3 | 3 | 3 | Turns an unpinned image survives when the window changes |
| `enable_rewind_squash` | on | on | off | Fold the attempts between two checkpoints of a finished task into a summary |
| `enable_rationale` | on | off | off | Leave the thinking of finished turns out of later requests |
| `enable_thinking_tail_strip` | on | on | off | Strip old thinking from the end of the transcript while the session is idle |
| `enable_inline_notes` | on | on | off | Store `<note>` marks in a reply in the ledger |
| `enable_silent_preflight` | on | on | off | Check the syntax of files after a batch of writes |
| `enable_tier2_preflight` | off | off | off | Also compile or type-check after a batch. Needs `enable_silent_preflight` |
| `enable_bash_compress` | on | on | off | Fold long output of commands that exit with 0. The full text stays available |
| `enable_browser` | on | on | on | Offer the built-in browser |
| `enable_chat_image_preview` | on | on | on | Show screenshots and images in the chat. Display only |
| `enable_subagents` | on | on | on | Allow subagents and teams. Can also be set for one session |
| `enable_anti_slump` | on | on | off | Help the low tier when it keeps hitting the same error |
| `anti_slump_mode` | subagent | subagent | subagent | How to help: `subagent` asks a stronger model, `borrow` raises the tier for a while |
| `soft_gate` | on | off | off | Remind the model when it repeats itself without progress |
| `enable_prefetch` | off | off | off | Look up likely source files before the model answers |
| `enable_turn_quota` | on | on | on | Record how much subscription quota each turn used |
| `agy_resident` | on | on | off | Keep one AGY process running between turns. Falls back to single runs |
| `agy_gateway` | off | off | off | Send AGY through the local Gemini gateway. Errors are reported, with no fallback to the CLI |

Experiments, off in every preset:

| Switch | What it does |
|---|---|
| `enable_mistake_notes` | Write a short note when the model fixes its own tool error, and carry it into new windows. Needs `enable_skeletal_handoff` |
| `targeted_verify` | Offer a tool that runs chosen pytest cases and compares them with a baseline |
| `trace_bundling` | Attach the source around the failing lines when output contains a stack trace |
| `proof_carrying_patch` | Reject a passing test result as evidence once the files it covered have changed |
| `receipt_facts` | Add the changed files and what was verified to supported command results |
| `compact_edit_ack` | Shorter receipts for file writes. Took more turns in our benchmark, with no better score |
| `object_object_hint` | Point out repeated `[object Object]` in script output. No gain in our benchmark |
| `edit_by_string` | Let `h.edit` find its target by unique text, without line numbers or a revision |
| `numbered_experience` | Keep the experience carried across window switches as numbered notes, word for word, instead of one paragraph the model rewrites |

## `config.json`

| Field | What it does |
|---|---|
| `providers` | Providers, and the name of the environment variable that holds each key. Edit them in Settings |
| `tiers` | The model behind each tier on first start. Settings stores later changes in the database, so this copy can be out of date |
| `decision_api` | Optional small model for prefetch ranking, automatic tiers and the early-stop check. See ARCHITECTURE.md |
| `model_overrides` | Context window, output limit and price per provider and model, when the catalog is wrong |
| `agy_context_windows` | Context window per AGY model |
| `agy_gateway_url` | Address of the AGY gateway. Wins over the variables below |
| `lan` | `enabled` also listens on the local network. `addresses` names the IPv4 addresses, found automatically when empty. Off by default |
| `web_dist` | Folder of the web build to serve |
| `background_on_session_end` | What happens to background processes when their session is closed: `keep` (default), `stop` or `stop_after_ttl` |

## Environment variables

### Paths and addresses

| Variable | Default | What it does |
|---|---|---|
| `HARNESS_HOME` | `~/.harness` | Minar home directory |
| `HARNESS_PORT` | 8787 | Port of the server, and the one the CLI starts it on |
| `HARNESS_URL` | the local server | Server the CLI connects to |
| `HARNESS_CLI_TOKEN_FILE` | `cli-token` in the home directory | Token file of the CLI |
| `HARNESS_BROWSER_PROFILE` | `browser-profile` in the home directory | Profile of the built-in browser |
| `HARNESS_NODE_BIN` | `node` on `PATH` | Node for `run_code` and the Claude bridge |
| `HARNESS_RUN_CODE_RUNNER` | the bundled runner | Another `run_code` runner script. It must exist |
| `HARNESS_AGY_BIN` | found automatically | AGY executable |

### Claude

| Variable | Default | What it does |
|---|---|---|
| `HARNESS_CLAUDE_API_KEY_FILE` | | File with an API key. Claude is then billed through the API, not the subscription |
| `HARNESS_CLAUDE_OAUTH_TOKEN_FILE` | | File with an OAuth token. Set only one of these two |
| `CLAUDE_CONFIG_DIR` | `~/.claude` | Claude's own directory; Minar follows it |
| `HARNESS_CLAUDE_HANDOFF_LIMIT_TOKENS` | the session's context limit | Context size that handoff is measured against |
| `HARNESS_CLAUDE_HANDOFF_THRESHOLDS` | `{"hint":0.5,"urge":0.75,"force":0.9}` | Handoff lines as JSON. The two percentages in Settings win. Invalid values are ignored |
| `HARNESS_CLAUDE_HANDOFF_COOLDOWN_REQUESTS` | 30 | Another handoff is possible after this many requests. 0 turns the wait off |
| `HARNESS_CLAUDE_HANDOFF_COOLDOWN_TOKENS` | 60000 | Or after the context has grown by this many tokens, whichever comes first |
| `HARNESS_CLAUDE_HANDOFF_COST_HINT_TOKENS` | 0 (off) | Experiment: mention the cost of a large context from this size on |
| `HARNESS_CLAUDE_ECONOMIC_HANDOFF` | off | See [Claude window policy](claude-window-policy.md) |

### Time limits

| Variable | Default | What it does |
|---|---|---|
| `HARNESS_AUTO_BACKGROUND_MS` | 300000 | How long a command may block a turn before it becomes a background job, at most 600000 |
| `HARNESS_MCP_CALL_TIMEOUT_MS` | 24 hours | One tool call from a CLI channel |
| `HARNESS_MCP_CATALOG_TIMEOUT_MS` | 3000 | Reading the tool list |
| `HARNESS_MCP_HANDOFF_TIMEOUT_MS` | 60000 | How long a call waits for the outcome of a hot deploy |

### AGY gateway

Minar starts the gateway itself and sets most of these. They matter when it is run by hand.

| Variable | Default | What it does |
|---|---|---|
| `HARNESS_AGY_GATEWAY_URL` | `http://127.0.0.1:<AGY_GW_PORT>` | Gateway address |
| `AGY_GW_PORT` | 8790 | Port Minar talks to |
| `AGY_GW_PROXY_PORT`, `AGY_GW_FORWARD_PORT` | 18877, 18878 | Ports the gateway uses internally |
| `AGY_GW_STATE` | `~/.harness/agy-gateway` | Certificate and logs. `.runtime` next to the script when run by hand |
| `AGY_GW_ACCOUNTS_ROOT` | `~/.harness/agy-accounts` | Signed-in accounts |
| `AGY_GW_BIN` | as `HARNESS_AGY_BIN` | AGY executable |
| `AGY_GW_FORWARD_EXE` | built into the state folder | Forwarder executable |
| `AGY_GW_TLS_KEY`, `AGY_GW_TLS_CERT` | `tls` in the state folder | Certificate files |
| `AGY_GW_IDLE_TIMEOUT_MS` | 315000 | Give up on a stream that sends nothing for this long |

### Troubleshooting and builds

| Variable | What it does |
|---|---|
| `HARNESS_OPENAI_STABLE_DEVELOPER_PREFIX` | Set to 0 to turn off the [stable developer prefix](responses-stable-prefix.md), which is on by default |
| `HARNESS_CLAUDE_EVENT_TRACE` | File to append the type and size of every Claude event to, without any content |
| `HARNESS_BUILD_COMMIT_OVERRIDE` | Commit recorded in the binary at build time |

Other `HARNESS_*` variables (`HARNESS_MCP_ENDPOINT`, `HARNESS_MCP_TOKEN`, `HARNESS_CLAUDE_CHANNEL`,
`HARNESS_PTY_*` and so on) are how Minar passes data to its own child processes. Do not set them.
