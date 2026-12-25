[简体中文](README.zh-CN.md)

# Minar

Minar is a coding assistant that runs on your own computer. You say what you want in the browser, in the terminal or on your phone. It reads and changes
your files, runs commands and checks the result. It works with your Claude or ChatGPT subscription, with the AGY command line and with API keys, and you
can use them side by side.

Minar is made for one person and the devices of this person. The web interface is in English and Chinese; the terminal interface and the command
line are in English.

![A session: the conversation in the middle, the changed files on the right](docs/images/session-en.png)

## What it does

- **Long tasks.** When the memory of the model is nearly full, Minar opens a new window with your words, the progress and the next step. A ledger keeps
  what must not be lost. [Context](docs/context.md)
- **The same sessions everywhere.** Start in the browser, look at it from the phone, go on in the terminal. The work continues when you close the page.
- **The right model for each task.** Four tiers from fast to strong, each with a second model for the case that the first cannot be reached.
  [Tiers](docs/features.md#tiers)
- **Several steps at once.** The assistant writes short programs that search, edit and test in one call. This saves time and tokens. [Tools](docs/tools.md)
- **Helpers.** Subagents work on parts of a task at the same time, alone or as a team with a task board. [Subagents](docs/features.md#subagents)
- **Going back.** Return to any of your messages, with the conversation, the files or both, or try a second way in a branch. [Going
  back](docs/features.md#going-back)
- **Your consent.** Minar asks before it changes files or runs commands. You decide what it may do without asking. [Approvals](docs/features.md#approvals)
- **Schedules and limits.** Start tasks by a schedule, see what every turn used, and pause before a subscription limit is reached.
  [Automations](docs/features.md#automations)

## Quick start

You need [Node.js](https://nodejs.org) 22.18 or later.

1. Install Minar. On Windows, in PowerShell:

   ```powershell
   irm https://github.com/wdsewdser-bit/minar/releases/latest/download/install.ps1 | iex
   ```

   On Linux and macOS:

   ```bash
   curl -fsSL https://github.com/wdsewdser-bit/minar/releases/latest/download/install.sh | sh
   ```

2. Start it. Your browser opens, and you are signed in:

   ```bash
   harness serve
   ```

3. Open `Settings`, then `Providers and accounts`, and connect a model.

[Getting started](docs/getting-started.md) goes through the first session step by step. It also describes the installation by hand, the build from source,
the phone, updates and the removal.

## Channels

| Channel | What you need |
|---|---|
| Claude | The official Claude Code CLI, signed in with your subscription, or an API key |
| ChatGPT | A ChatGPT account |
| AGY | The official AGY CLI, signed in |
| API | A key for Anthropic, OpenAI, DeepSeek or a compatible service |

[Channels](docs/channels.md) describes how to set them up, and what each of them can do.

## Security

Minar runs commands on your computer with your rights. Approvals protect you from mistakes, but Minar is not a sandbox for hostile code. It listens only on
your own computer until you allow your network, and it must never be reachable from the internet. Read [Security](SECURITY.md) before you open it to other
devices.

## Benchmarks

We gave long coding tasks to Minar and to Claude Code, three runs each:

| Task and model | Claude Code | Minar | Result |
|---|---:|---:|---|
| TinyLedger, Claude Opus 5.6 | $16.38 | $14.23 | Full score on both sides |
| 77 tickets, Claude Opus 5.6 | $17.96 | $15.56 | Minar's score is slightly lower: 0.977 against 0.988 |
| 77 tickets, Claude Sonnet 5.6 | $8.40 | $7.94 | Scores are level |

The amounts are estimated costs per run, not charges. On 30 short tasks we saw no stable saving. Both long tasks are our own, so do not expect the same
difference for every task. [Benchmark results](docs/benchmarks/README.md) has all runs, the method and the reasons.

## More

- [Documentation](docs/README.md): all pages, ordered by what you want to do
- [Contributing](CONTRIBUTING.md): report a problem, send a change
- [Changelog](CHANGELOG.md)
- [Architecture](docs/development/architecture.md): how the program is built

The program is called `harness`, and so are its folders and variables. `minar` is a second name for the command.

## License

[MIT](LICENSE)
