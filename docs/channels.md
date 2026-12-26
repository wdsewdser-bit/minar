[简体中文](zh-CN/channels.md)

# Channels

A channel is the way Minar reaches a model. You can use several at the same time: each tier has a main model and, if you like, a second one, and every
session can choose its own model. Set up channels in the settings under `Providers and accounts`.

| Channel | You sign in with | You pay | Systems |
|---|---|---|---|
| [API provider](#api-providers) | API key | per use, to the provider | all |
| [ChatGPT](#chatgpt) | ChatGPT account | with your subscription | all |
| [Claude](#claude) | Claude Code sign-in, or API key | with your subscription, or per use | all |
| [AGY](#agy) | Google account in the AGY CLI | with your AGY plan | all |

After a change choose `Check again`. The list shows whether the channel can be reached and which models it offers.

## API providers

Choose `Add a provider with a native API` and enter a name, the address and the protocol:

| Protocol | For |
|---|---|
| `OpenAI responses` | The OpenAI Responses API and third-party Responses-compatible endpoints |
| `OpenAI chat` | OpenAI Chat Completions and the many services that are compatible with it |
| `Anthropic` | The Anthropic Messages API |
| `DeepSeek` | The DeepSeek API |

- **Key.** Enter the key itself or the name of an environment variable. A key you enter is never shown again. The credential manager keeps it on Windows, a
  file that only your user can read on Linux and macOS. An environment variable must be set before the server starts.
- **Models.** With `Fetch the list of models` on, Minar asks the provider for its models. You can add model IDs by hand; they stay when the list is
  fetched again.
- **Extra parameters.** The two fields `Extra request parameters …` add JSON to every request, one for the whole provider and one for single models. Example: `{"service_tier":"flex"}`. Values
  that Minar manages, such as the messages and the tools, cannot be replaced. Do not put keys here.
- **Wrong model data.** If the context window or the price of a model is wrong, correct it with `model_overrides` in
  [`config.json`](configuration.md#configjson).

When you delete a provider that a tier or a session still uses, Minar shows them first. They need another model before the next message: Minar never
switches to a different provider on its own.

### OpenAI: standing instructions

For `gpt-6.3-astra`, `gpt-6.2-astra` and `gpt-6.2-sol` on the official OpenAI Responses API, Minar sends its standing instructions as the first message
instead of in the `instructions` field. OpenAI can cache this position, so long sessions cost less: in our tests about 10,000 uncached input tokens per
request fell to 3. This is on by default. To turn it off, set `HARNESS_OPENAI_STABLE_DEVELOPER_PREFIX=0` for the server and restart it. Other endpoints and
models, ChatGPT accounts and subagents are not affected.

## ChatGPT

Uses your ChatGPT subscription directly, without an API key or another program. Sign in with `Add an account with the browser`, `Add an account with a device code` or `Import from Codex`
(copy the sign-in of the Codex CLI), or run `harness chatgpt login`. A separate sign-in is better than the copy: two programs that share one sign-in can
invalidate each other's token.

OpenAI does not document this interface for other programs. It can change or stop working at any time. In that case use an API key.

- **Several accounts.** Add as many as you have and switch by hand. With `Rotate the accounts automatically` on, Minar switches to another account when the quota is
  used up, and leaves out accounts that are cooling down or need a new sign-in.
- **Fast.** Asks for priority processing, which uses more of your quota. Choose `Never`, `Team accounts only` (the default) or `All accounts`.
  OpenAI decides whether a request is really processed with priority.
- **`∞ Persistent`.** An additional thinking effort of `gpt-6.3-astra`. You see it only when the signed-in account offers it. It is meant for long
  tasks. Minar does not replace it with another effort: if OpenAI rejects the request, you get the error.
- **Thinking.** Longer thoughts show a title. Most short ones do not: the answer does not wait until a title is written.
- **Connection.** The first request of a conversation goes over HTTPS. After that Minar keeps a WebSocket open and only sends what is new, so answers start
  sooner, above all in long conversations. Where a WebSocket does not get through, for example behind some proxies, everything goes over HTTPS.

## Claude

Install the official Claude Code CLI and sign in with `claude auth login`. Then choose the way to use it under `Claude channel`:

| Choice | What it does |
|---|---|
| `SDK (default)` | Uses the official Agent SDK. The right choice for almost everybody |
| `SDK with its own name` | The same, but requests carry the name of Minar instead of the default one |
| `Interactive CLI (experiment)` | Controls the interactive Claude CLI. Windows only, an experiment |

**Thinking.** With the two SDK choices, Opus 5.6 and Sonnet 5.6 show short titles while they think, so you can follow what they are doing. They also have
longer summaries, but each arrives only when the thought is over. To get those instead, set `CLAUDE_CODE_EXTRA_BODY` to
`{"thinking":{"type":"adaptive","display":"summarized"}}` for the server and restart it.

**With an API key.** Set `HARNESS_CLAUDE_API_KEY_FILE` to a file that contains only the key, and restart the server. Claude is then billed through the API.
`HARNESS_CLAUDE_OAUTH_TOKEN_FILE` does the same with an OAuth token. Set only one of the two.

**Interactive CLI.** Needs Windows, Python 3 and its own sign-in: open PowerShell in your project directory, run the two lines below, sign in and confirm
that you trust the directory.

```powershell
$env:CLAUDE_CONFIG_DIR = Join-Path $env:USERPROFILE ".harness/claude-cli"
claude
```

This channel shows text only after it is complete. It cannot take images or messages during a turn, go back to an earlier message, fork a session or keep
the cache alive. Messages that start with `/`, `!`, `#` or `@` are refused. A session cannot move between this channel and the other two.

Automating a subscription can be restricted by the terms of the provider, whichever choice you make. Read them before you rely on it.

## AGY

Install the official AGY CLI and sign in with `agy login`. Minar finds the program by itself; `HARNESS_AGY_BIN` names another one.

Two [feature switches](configuration.md#feature-switches) change how it runs:

- `agy_resident` keeps one AGY process running between turns, so answers start sooner. If that fails, Minar starts AGY once per turn.
- `agy_gateway` sends requests through a local gateway instead of the CLI. Off by default, see below.

### AGY gateway

The gateway is optional and meant for advanced users. It gives Minar direct control over the requests, and it can switch between several Google accounts
when a quota is used up (`AGY account pool`). To do that it decrypts the traffic between the AGY CLI and Google on your computer. That may violate the terms of the
provider and put your account at risk.

- The archives of a release do not contain it: [build Minar from source](getting-started.md#from-source).
- It needs [Go](https://go.dev) to build its forwarder on first use.
- You provide a certificate that your system trusts, for `cloudcode-pa.googleapis.com` and `daily-cloudcode-pa.googleapis.com`, as `leaf.crt` and
  `leaf.key` in `~/.harness/agy-gateway/tls`.
- There is no fallback to the CLI. Errors of the gateway are shown as they are.

[Configuration](configuration.md#agy-gateway) lists its variables.

## Codex companion

A separate panel that sends one prompt to a local Codex installation and shows the answer of `gpt-6.3-astra` in persistent mode. It does not see your
session, your files or the tools of Minar, and it does not change the model of a session. For normal work use the ChatGPT channel.

To enable it, create `codex-persistent.json` in the Minar home directory:

```json
{
  "enabled": true,
  "codex_bin": "<absolute path to the codex program>",
  "codex_home": "<absolute path to a Codex profile that is signed in>"
}
```

- Use a Codex profile only for this purpose. Its configuration file must be empty.
- The panel appears only in a browser on the same computer. Choose `Check support` first, then `Start reasoning`.
- One prompt can have up to 8 KB, and the panel keeps the first 64 KB of the answer. The result is not stored in Minar.
- If the server stops during a run, the result is unknown. Minar does not send the prompt again.
