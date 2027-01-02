[简体中文](zh-CN/configuration.md)

# Configuration

You change almost everything on the settings page. Three places hold settings:

- **Settings page**: feature switches, tiers, providers, automations and more. Stored in the database.
- **`config.json`** in the Minar home directory (`~/.harness`): read when the server starts.
- **Environment variables**: read by the process that uses them. You need none of them for normal use.

## Feature switches

The settings page shows them under `Presets` and in the feature section under `Advanced`. The tables below list the name used by the command line
and the label on the page.

A new session copies the switches of this computer. When you change a switch in the settings, existing sessions follow, unless you gave that session its
own value. A subagent keeps the switches it was started with. Three switches work differently:

- `enable_browser` is fixed when a session is created.
- `enable_mistake_notes` and `enable_turn_quota` have one value for the whole computer.

The columns show the three presets: `ultra_saver` (`Save context`, the default), `balanced` (`Balanced`) and `vanilla_classic` (`Classic`).

| Switch | ultra_saver | balanced | vanilla_classic | What it does |
|---|---|---|---|---|
| `tool_surface_mode`<br>`Tool surface` | compact_2 | classic_tools | classic_tools | `compact_2` gives the model `run_code` and a few control tools; `classic_tools` lists every tool |
| `enable_skeletal_handoff`<br>`New windows for long conversations` | on | on | off | Compress old history and continue in a new window when the context fills up |
| `enable_in_turn_handoff`<br>`New windows inside a turn` | on | on | on | Let a long turn change windows between two tool calls. Needs `enable_skeletal_handoff` |
| `handoff_soft_remind_percent`<br>`Reminder before a new window (%)` | empty | empty | empty | When to start asking for a handoff, 10 to 95. Empty means 75 on Claude and 65 elsewhere |
| `handoff_force_percent`<br>`Automatic new window (%)` | empty | empty | empty | The upper handoff line, 15 to 99 and above the soft one. Empty means 90 on Claude and 75 elsewhere |
| `image_ttl_turns`<br>`Turns whose images are kept` | 3 | 3 | 3 | Turns an unpinned image survives when the window changes |
| `enable_rewind_squash`<br>`Fold the steps between checkpoints` | on | on | off | Fold the attempts between two checkpoints of a finished task into a summary |
| `enable_rationale`<br>`Drop old thinking after a turn` | on | off | off | Leave the thinking of finished turns out of later requests |
| `enable_thinking_tail_strip`<br>`Drop the last thinking when idle` | on | on | off | Strip old thinking from the end of the transcript while the session is idle |
| `enable_inline_notes`<br>`Notes in answers go to the ledger` | on | on | off | Store `<note>` marks in a reply in the ledger |
| `enable_silent_preflight`<br>`Silent syntax check after writing` | on | on | off | Check the syntax of files after a batch of writes |
| `enable_tier2_preflight`<br>`Silent check of types and build` | off | off | off | Also compile or type-check after a batch. Needs `enable_silent_preflight` |
| `enable_bash_compress`<br>`Shorten long output of successful commands` | on | on | off | Show only the beginning and the end of an output of more than 4 KB if the command exits with 0. The full text stays available |
| `enable_browser`<br>`Built-in browser` | on | on | on | Offer the built-in browser |
| `enable_web_search`<br>`Web search` | on | on | on | Search the internet and read public pages. Needs a ChatGPT account |
| `enable_chat_image_preview`<br>`Images and screenshots in the chat` | on | on | on | Show screenshots and images in the chat. Display only |
| `enable_subagents`<br>`Allow subagents and teams` | on | on | on | Allow subagents and teams. Can also be set for one session |
| `enable_anti_slump`<br>`Help when the low tier gets stuck` | on | on | off | Help the low tier when it keeps hitting the same error |
| `anti_slump_mode`<br>`How the low tier gets help` | subagent | subagent | subagent | How to help: `subagent` asks a stronger model, `borrow` raises the tier for a while |
| `soft_gate`<br>`Hint when there is no progress` | on | off | off | Remind the model when it repeats itself without progress |
| `enable_prefetch`<br>`Look up code before the answer` | off | off | off | Look up likely source files before the model answers |
| `enable_turn_quota`<br>`Record the quota of each turn` | on | on | on | Record how much subscription quota each turn used |
| `agy_resident`<br>`Keep AGY running in the background` | on | on | off | Keep one AGY process running between turns. Falls back to single runs |
| `agy_gateway`<br>`Local Gemini gateway for AGY` | off | off | off | Send AGY through the local Gemini gateway. Errors are reported, with no fallback to the CLI |

Experiments. They are off in every preset:

| Switch | What it does |
|---|---|
| `enable_mistake_notes`<br>`Notes about mistakes` | Write a short note when the model fixes its own tool error, and carry it into new windows. Needs `enable_skeletal_handoff` |
| `targeted_verify`<br>`Tool for single tests after writing` | Offer a tool that runs chosen pytest cases and compares them with a baseline |
| `trace_bundling`<br>`Source lines with a failed command` | Attach the source around the failing lines when output contains a stack trace |
| `proof_carrying_patch`<br>`Tie test results to file versions` | Reject a passing test result as evidence once the files it covered have changed |
| `receipt_facts`<br>`Facts in command results` | Add the changed files and what was verified to supported command results |
| `compact_edit_ack`<br>`Short receipts for written files` | Shorter receipts for file writes. Took more turns in our benchmark, with no better score |
| `object_object_hint`<br>`Hint about [object Object]` | Point out repeated `[object Object]` in script output. No gain in our benchmark |
| `numbered_experience`<br>`Numbered notes of experience` | Keep the experience carried into new windows as numbered notes, word for word, instead of one paragraph the model rewrites |
| `text_pictures`<br>`Large texts as pictures` | Send large tool results and the overview of a new window as pictures. A picture costs Claude less than half of the text and GPT about two thirds; Gemini gets only long texts as pictures, because each one costs it the same. What is easy to misread goes along as text, and a result that is mostly numbers stays text. A result counts as large from about 600 tokens on, for Claude from 200; one of fewer than 600 with a long hash stays text. Works on every channel that takes images; an address that refuses them gets the text |
| `program_pictures`<br>`Own programs as pictures` | Experimental, off by default; it has not measurably lowered the cost of long tasks so far. With `text_pictures`, the programs of 5,000 characters or more that a chosen model writes for `run_code` are also drawn above what they printed, before the next request reads them; the history keeps the text. Programs whose result is an error stay text. On a Claude subscription (Agent SDK) this needs the context window to change within a turn; the interactive Claude CLI, its command-line fallback, Codex and AGY keep their own history and are unchanged |
| `handoff_pictures`<br>`Compress context handoffs` | Independent experimental option, off by default; takes effect at the next window. The selected models with user-image support read archived experience, closed task details and old actions as pictures only when cheaper. Current tasks, decisions, standing rules, next steps, exact file anchors and ambiguous numeric comparisons stay text. Older key names remain discoverable with exact `ledger_read` using `stored_keys`; every stored key/value survives. The original records remain; if image support, exact lookup or savings are missing, the handoff stays text. A compressed active window retains its layout after the option is turned off |
| `text_picture_models`<br>`Models that get pictures` | The models `text_pictures` and `handoff_pictures` apply to, by default `claude-opus-5-6` and `claude-sonnet-5-6`. Others may mix up lines and digits in the pictures |
| `text_picture_styles`<br>`Style of the pictures` | How the pictures are drawn for a model, for example `{"claude-opus-5-6": "compact"}`. `roomy` leaves 16 pixels from one line to the next, which GPT needs; its pictures are 15% larger than with `standard`. `proportional` gives each letter only the width it needs; its pictures are 7% smaller, and Opus and Sonnet read them about as well. `ditto` does the same and draws a start that lines in a row share only once; its pictures are 11% smaller, up to 41% for search results, and only Opus was tried with it. `condensed` draws digits and marks narrow, too; its pictures are 24% smaller, and only Opus was tried with it. `compact` has narrower letters; its pictures are 8% smaller. It suits Sonnet, but Opus and GPT misread about twice as many lines ([comparison](benchmarks/README.md#which-style-to-choose)). A model without an entry gets `roomy` if it is a GPT model, otherwise `standard` |

For an optional single-page layout, start Minar with `MINAR_ASTRA_SINGLE_PAGE=1`. Enable text pictures for `gpt-6.3-astra` and leave its style unset. Only contiguous numbered code in tool results already eligible for pictures can change. Short lines use narrower letters, long lines keep Roomy, and alternating colors help follow the line numbers. Minar keeps the original layout unless the selected layout fits one page, adds no wrapped lines and saves at least 5% and 24 image tiles. Unset the variable and restart to turn it off.

## `config.json`

Minar writes this file on the first start. The settings page keeps the providers in it. Edit the other fields by hand and restart the server.

When a new version changes the format, it updates the file and keeps the old one beside it as `config.json.bak-schema-N`, where N is the number of the old
format.

| Field | What it does |
|---|---|
| `providers` | Providers, and the name of the environment variable that holds each key. Edit them in Settings |
| `tiers` | The model behind each tier on first start. Settings stores later changes in the database, so this copy can be out of date |
| `decision_api` | The optional small model behind [automatic tiers and prefetch](features.md#automatic-tier). Edit it in Settings |
| `model_overrides` | Context window, output limit and price per provider and model, when the catalog is wrong |
| `agy_context_windows` | Context window per AGY model |
| `agy_gateway_url` | Address of the AGY gateway. Wins over the variables below |
| `lan` | `enabled` also listens on the local network. `addresses` names the IPv4 addresses, found automatically when empty. Off by default |
| `web_dist` | Folder of the web build to serve |
| `background_on_session_end` | What happens to processes that a command left running when their session is deleted or the server stops. `keep` (default): they end after an hour at the latest. `stop`: at once. `stop_after_ttl`: after five minutes at the latest |

### Defaults on first start

| Provider | Protocol | Key |
|---|---|---|
| `claude-bridge` | Claude, through the SDK | sign-in of Claude Code |
| `agy` | AGY, through its CLI | sign-in of the AGY CLI |
| `anthropic` | Anthropic API | `HARNESS_KEY_ANTHROPIC`, or enter it in the settings |
| `openai` | OpenAI Responses API | `HARNESS_KEY_OPENAI`, or enter it in the settings |
| `deepseek` | DeepSeek API | `HARNESS_KEY_DEEPSEEK`, or enter it in the settings |

| Tier | Model | Thinking effort |
|---|---|---|
| `low` | `claude-haiku-5-5` | off |
| `med` | `claude-sonnet-5-5`, fallback `gemini-4-hydrogen` on AGY | medium, fallback high |
| `high` | `claude-opus-5-5` | high |
| `xhigh` | `claude-opus-5-5` | xhigh |

If you use other providers, choose their models under `Models and tiers` before you start.

## Environment variables

Set them before the program starts. For a service, set them in its unit or start script: a variable in your own terminal does not reach a server that is
already running. Every API provider also reads the variable that you name in its settings.

### Paths and addresses

| Variable | Default | What it does |
|---|---|---|
| `HARNESS_HOME` | `~/.harness` | Minar home directory |
| `HARNESS_PORT` | 8787 | Port of the server, and the one the CLI starts it on |
| `HARNESS_URL` | the local server | Server the CLI connects to |
| `HARNESS_CLI_TOKEN_FILE` | `cli-token` in the home directory | Token file of the CLI |
| `HARNESS_BROWSER_PROFILE` | `browser-profile` in the home directory | Profile of the built-in browser |
| `HARNESS_NODE_BIN` | `node` on `PATH` | The Node.js program |
| `HARNESS_RUN_CODE_RUNNER` | the bundled runner | Another `run_code` runner script. It must exist |
| `HARNESS_RESOURCE_DIR` | the folder of the `harness` program | Folder with the web interface and the scripts that Minar runs |
| `HARNESS_AGY_BIN` | found automatically | AGY executable |
| `HARNESS_BROWSER` | found automatically | Program for the [browser tool](tools.md#browser) |
| `CLAUDE_EXE` | found automatically | Claude executable |
| `MINAR_INSTALL_DIR` | see [Platforms](platforms.md#where-the-installer-puts-things) | Installer: folder for the versions |
| `MINAR_BIN_DIR` | `~/.local/bin` | Installer on Linux and macOS: folder for the commands `harness` and `minar` |

### Claude

| Variable | Default | What it does |
|---|---|---|
| `HARNESS_CLAUDE_API_KEY_FILE` | | File with an API key. Claude is then billed through the API, not the subscription |
| `HARNESS_CLAUDE_OAUTH_TOKEN_FILE` | | File with an OAuth token. Set only one of these two |
| `CLAUDE_CONFIG_DIR` | `~/.claude` | Claude's own directory; Minar follows it |

### Context windows

These hold for every channel. Older names that begin with `HARNESS_CLAUDE_` instead of `HARNESS_` still work.

| Variable | Default | What it does |
|---|---|---|
| `HARNESS_HANDOFF_LIMIT_TOKENS` | the session's context limit | Context size that handoff is measured against |
| `HARNESS_HANDOFF_THRESHOLDS` | `{"hint":0.5,"urge":0.75,"force":0.9}` | Handoff lines as JSON. The two percentages in Settings win. Invalid values are ignored |
| `HARNESS_HANDOFF_COOLDOWN_REQUESTS` | 30 | Another handoff is possible after this many requests. 0 turns the wait off |
| `HARNESS_HANDOFF_COOLDOWN_TOKENS` | 60000 | Or after the context has grown by this many tokens, whichever comes first |
| `HARNESS_HANDOFF_COST_HINT_TOKENS` | 0 (off) | Experiment: mention the cost of a large context from this size on |
| `HARNESS_ECONOMIC_HANDOFF` | off | Experiment, only on the Claude Agent SDK: decide by cost when to change the window. See [Window design](development/window-design.md) |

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
| `AGY_GW_STATE` | `agy-gateway` in the home directory | Certificate and the built forwarder. `.runtime` next to the script when run by hand |
| `AGY_GW_ACCOUNTS_ROOT` | `agy-accounts` in the home directory | Signed-in accounts |
| `AGY_GW_BIN` | as `HARNESS_AGY_BIN` | AGY executable |
| `AGY_GW_FORWARD_EXE` | built into the state folder | Forwarder executable |
| `AGY_GW_TLS_KEY`, `AGY_GW_TLS_CERT` | `tls` in the state folder | Certificate files |
| `AGY_GW_IDLE_TIMEOUT_MS` | 315000 | Give up on a stream that sends nothing for this long |

### Deployment on Windows

The scripts described in [Deploying on Windows](operations/deploy-windows.md) read these. An option of the script wins over the variable.

| Variable | Default | What it does |
|---|---|---|
| `HARNESS_RELEASE_ROOT` | `releases` in the home directory | Where releases are built and kept |
| `HARNESS_DEPLOY_BACKUP_ROOT` | `backups` in the home directory | Database copies made before an update |
| `HARNESS_DEPLOY_KEEP_BACKUPS` | the `-Keep` option | How many of these copies to keep, 1 to 10000 |
| `HARNESS_LAN_ADDRESS` | | Private addresses the deployed server also listens on, separated by commas |
| `CARGO_TARGET_DIR` | `.cargo-target` in the release root | Build output |
| `HARNESS_TMP_ROOT` | `tmp` in the home directory | Folder for disposable files that `disk-check.ps1` measures. `-Clean` empties it |
| `HARNESS_RUNS_ROOT` | `runs` in the home directory | Folder that `disk-check.ps1` measures |

### Troubleshooting and builds

| Variable | What it does |
|---|---|
| `HARNESS_OPENAI_STABLE_DEVELOPER_PREFIX` | Set to 0 to put the [standing instructions](channels.md#openai-standing-instructions) back into the `instructions` field |
| `HARNESS_CLAUDE_EVENT_TRACE` | File to append the type and size of every Claude event to, without any content |
| `HARNESS_DEV_TARGET` | Server that the web development server talks to. Default: `http://127.0.0.1:8787` |
| `HARNESS_BUILD_COMMIT_OVERRIDE` | Commit recorded in the binary at build time |

Other `HARNESS_*` variables (`HARNESS_MCP_ENDPOINT`, `HARNESS_MCP_TOKEN`, `HARNESS_CLAUDE_CHANNEL`, `HARNESS_PTY_*` and so on) are how Minar passes data to
its own child processes. Do not set them.
