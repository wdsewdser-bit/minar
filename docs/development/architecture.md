[简体中文](../zh-CN/development/architecture.md)

# Architecture

This page is a map of the code for people who want to change Minar. It shows which programs run, what each part of the code does, and what happens between
your message and the answer.

The project is called Minar. In the code, the crates, the program, the environment variables and the home directory are named `harness`.

| Topic | In short |
|---|---|
| [Programs](#programs) | One server; everything else is a client or a child process |
| [Code](#code) | Eleven Rust crates, the web UI and a few Node.js programs |
| [From message to answer](#from-message-to-answer) | The path of one turn |
| [Storage](#storage) | A log of events in SQLite, large contents as files |
| [Prompt cache](#prompt-cache) | Why a window only ever grows at its end |
| [Access](#access) | Which checks a request passes |
| [Where to change what](#where-to-change-what) | The first folder to open for common changes |

## Programs

`harness serve` is the server. It keeps all sessions, talks to the models and runs the tools. The web UI and the terminal commands are clients: they show
what the server sends and hold no state of their own.

```mermaid
flowchart TB
    Web["Web UI in the browser"]
    TUI["harness tui, chat, run"]
    Server["harness serve"]
    API["Model APIs"]
    Runner["Script runner"]
    Claude["Claude bridge"]
    Agy["agy"]
    Proxy["Tool proxy"]
    Mcp["MCP servers"]
    Shell["Commands and services"]
    Browser["Chrome or Edge"]

    Web <-->|HTTP and WebSocket| Server
    TUI <-->|HTTP and WebSocket| Server
    Server <-->|HTTPS| API
    Server <-->|stdin and stdout| Runner
    Server <-->|stdin and stdout| Claude
    Server <-->|stdin and stdout| Agy
    Claude <--> Proxy
    Agy <--> Proxy
    Proxy <-->|HTTP on this computer| Server
    Server <-->|stdin and stdout| Mcp
    Server --> Shell
    Server <-->|DevTools protocol| Browser
```

| Program | What it is for | Code |
|---|---|---|
| Script runner | Runs the JavaScript of the tool `run_code` in a separate Node.js process | `runners/run-code` |
| Claude bridge | Drives the official Claude Agent SDK; see [the protocol](claude-bridge-protocol.md) | `bridge/claude` |
| `agy` | The official Antigravity command line tool, started directly | `crates/providers/src/agy_bridge` |
| Tool proxy | Gives Claude and AGY the tools of Minar. It passes each call back to the server | `bridge/mcp` |
| AGY gateway | Optional local gateway, see [Channels](../channels.md#agy-gateway) | `sidecars/agy-gateway` |
| MCP servers | The servers you entered in the settings | `crates/tools` |

On Windows, the deployment script can start one more program, the keeper. It owns the child processes and the open connections to the models. During a hot
update the old server stops at a safe point and the new one takes over while the work goes on. The keeper never opens the database. See [Deploying on
Windows](../operations/deploy-windows.md). The keeper also runs on Linux and macOS, but there is no script that sets it up there.

## Code

The server and the terminal commands are written in Rust. Each crate depends only on crates above it in this table:

| Crate | Folder | Contents |
|---|---|---|
| `harness-types` | `crates/types` | Shared data types: messages, events, methods of the interface, feature switches, tiers |
| `harness-process` | `crates/process` | Starting child processes, finding the home directory and the files of the installation, the interface to the keeper |
| `harness-store` | `crates/store` | The SQLite database, its migrations, large contents, usage records |
| `harness-context` | `crates/context` | Builds the text a model receives. Pure functions: no files, no network, no clock |
| `harness-tools` | `crates/tools` | File tools, commands, background work, browser, `run_code`, MCP client |
| `harness-providers` | `crates/providers` | The channels: API protocols, ChatGPT sign-in, Claude and AGY. Also the saved keys |
| `harness-runtime` | `crates/runtime` | Runs a session: tiers, steps, windows, going back, cache keepalive |
| `harness-server-core` | `crates/server-core` | Sign-in and pairing, network addresses, error types, system health |
| `harness-server-export` | `crates/server-export` | Reads stored events for clients, also after a break; measures the prefetch |
| `harness-server` | `crates/server` | HTTP and WebSocket interface; connects everything above |
| `harness-cli` | `crates/cli` | The program `harness`: commands, configuration, terminal client, keeper |

`crates/server-fixture-test` holds only a helper for tests.

A module with several parts is a file `<name>.rs` and a folder `<name>` beside it. The file is the entry. In most files the first lines say what the code
does.

These folders inside the crates are worth knowing:

| Folder | Contents |
|---|---|
| `crates/runtime/src/actor` | The session itself. One task per session owns its state, so nothing in it needs a lock |
| `crates/runtime/src/rewind` | Going back, undoing file changes, and making a window smaller |
| `crates/server/src/rpc` | The methods of the interface, one file per topic |
| `crates/server/src/runtime_bridge` | What these methods do: turns, tools, approvals, subagents, automations, usage |
| `crates/server/src/bridge_mcp` | The endpoint behind the tool proxy, for Claude and AGY |
| `crates/store/migrations` | The structure of the database, as numbered SQL files |

The rest is not Rust:

| Folder | Contents |
|---|---|
| `web` | The web UI: SolidJS, TypeScript, Vite. `web/src/features` has one folder per topic, for example the timeline or the settings |
| `bridge`, `runners`, `sidecars` | The Node.js programs from the table above. The AGY gateway also has a part in Go |
| `scripts` | Deployment, maintenance and checks |
| `scripts/bench` | Tools for measurements, see [Benchmark tools](benchmarks-tools.md) |

## From message to answer

1. **Send.** The client calls the method `turn.send`. Every call that changes something carries an id. If the connection breaks and the client sends the
   call again, the server recognises the id and does not do the work twice.
2. **Accept.** The server checks the rights of the device, the attachments and the model. It stores the message as an event and passes it to the session.
3. **Look ahead.** If [prefetch](../features.md#prefetch) is on, Minar searches the workspace for code that fits the message and adds it.
4. **Choose the model.** The [tier](../features.md#tiers) of the session decides, unless you or the assistant chose something else for this turn.
5. **Build the request.** It consists of the instructions, the summary of earlier windows, the ledger and the conversation of the current window.
6. **Ask the model.** The answer arrives piece by piece and goes to all clients at once. If the model calls tools, Minar runs them, adds the results and
   asks again. One such round is a step.
7. **Finish.** When the model calls no more tools, Minar stores the usage and a checkpoint. If the window is nearly full, the next one is prepared.

With Claude and AGY, step 6 runs inside the official program: it decides when to ask the model again. Its tool calls still go through Minar, so approvals,
file history and background work are the same on every channel. [Channels](../channels.md) lists what differs.

Before a tool runs, the server checks its arguments and whether it needs your [approval](../features.md#approvals). File tools save the content of a file
before and after each change. That is what makes it possible to go back later.

## Storage

Everything that happens is an event: a message, a tool call, an approval, a file change. An event belongs to a stream, usually a session, and has the next
number in it. Tables such as sessions, messages and usage are updated in the same transaction as the event, so they always agree.

- The server writes through one connection. Eight more connections only read.
- Contents of more than 32 KiB are not in the database. They are files in the folder `blobs`, named by the BLAKE3 hash of their content. A file is packed
  with gzip if that saves at least a tenth. The row keeps the length of the content, and a file that is shorter than that is packed.
- Clients subscribe to a session. They first receive its current state and then every new event. After a break they continue where they stopped.
- The server applies missing migrations when it starts. It remembers a checksum of each one and does not start if an applied migration was changed. So a
  released migration file must never be edited: add a new one.

[Backups](../operations/backup.md) and [Storage](../operations/storage.md) describe the data folder from the user's side.

## Prompt cache

Providers charge much less for the part of a request they have seen before. That part ends at the first character that differs. This is why a window only
ever grows at its end: changing an earlier message, the tool list or the instructions in the middle of a window makes the next request expensive.

Whatever shortens the conversation, such as folding old images or summarising, therefore waits for a new window. There are few exceptions, for example
going back to an earlier point. [Window design](window-design.md) explains the rules and the numbers behind them.

## Access

A request passes these checks, in this order:

1. **Address.** The server listens on this computer and, if you allow it, on private addresses of your network. Which of the two a request came in on is
   decided by the connection, never by a header.
2. **Device.** Every client has a token. A device in your network gets one by pairing. Its rights are any of `read`, `send`, `approve`, `manage` and
   `exec`.
3. **Approval.** Actions of the assistant that need your consent wait for it.

This protects against mistakes and strangers in the network. It does not isolate a hostile model from your computer: see [SECURITY.md](../../SECURITY.md).

## Where to change what

| Change | Start here |
|---|---|
| New API protocol or channel | `crates/providers`, then the place that registers providers in `crates/server/src/runtime_bridge` |
| New tool, or a change to one | `crates/tools` for the work itself, `crates/server/src/runtime_bridge` for the call and its approval |
| New method of the interface | Its name in `crates/types`, its route in `crates/server/src/rpc`, its code in `crates/server/src/runtime_bridge` |
| New feature switch | `crates/types`, then the settings page in `web` |
| New table or column | A new file in `crates/store/migrations` |
| What a model gets to read | `crates/context` and `crates/runtime` |
| Claude sessions | `bridge/claude` and `crates/providers/src/claude_bridge`, both sides of [the protocol](claude-bridge-protocol.md) |
| Text or layout on the page | `web` |

[Testing](testing.md) lists the commands that check your change.
