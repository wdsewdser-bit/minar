[简体中文](zh-CN/cli.md)

# Command line

One program, `harness` (`harness.exe` on Windows), is the server, the terminal interface and the command-line client. Everything you do here shows up in
the web interface too: all clients work on the same sessions.

| Command | What it does |
|---|---|
| `harness` | Terminal interface, the same as `harness tui` |
| `harness serve` | Start the server |
| `harness chat` | Chat line by line |
| `harness run "PROMPT"` | Do one task and exit |
| `harness sessions` | List the sessions |
| `harness session` | Create, change or read one session |
| `harness settings` | Show the settings |
| `harness chatgpt` | Sign in to ChatGPT |
| `harness cache-keepalive` | Show or change the cache keep-alive |
| `harness backup verify` | Check a backup copy |
| `harness vacuum` | Shrink the database |
| `harness ops` | List, clean or roll back releases (Windows) |
| `harness deploy --hot` | Switch to a prepared release |
| `harness keeper` | The process behind managed deployments; the scripts start it |
| `harness --help` | Help. `harness help COMMAND` shows the options of one command |
| `harness --version` | Version |

In a terminal the output is aligned and coloured. Set `NO_COLOR` to any value to turn the colours off. In a pipe or a
file there are no colours, and the lines stay as scripts know them.

## Which server is used

Client commands (`tui`, `chat`, `run`, `sessions`, `session`, `settings`, `chatgpt`, `cache-keepalive`) take these options:

| Option | What it does |
|---|---|
| `--url URL` | Server to use. Without it: `HARNESS_URL`, then `http://127.0.0.1:8787` |
| `--no-autostart` | Do not start a server when none is running |

- **Local server.** If nothing answers on the default local port, the client starts a server in the background: `harness serve --no-open`, or the release
  that the [deployment scripts](operations/deploy-windows.md) set up for this port. Sign-in is automatic.
- **Remote server.** The first command asks for a pairing code. Create one in the web interface of that server. The credential is stored in `cli-token` in
  the Minar home directory and belongs to one address. For a second server, point `HARNESS_CLI_TOKEN_FILE` to another file.

### Stop a server in the background

A server that a client started goes on when you close the terminal. Its output is in `logs/cli-serve.out` and `logs/cli-serve.err` in the Minar home
directory, its process ID in `logs/cli-serve-8787.pid`, where 8787 is the port. End this process to stop it:

```bash
kill $(cat ~/.harness/logs/cli-serve-8787.pid)                      # Linux, macOS
```

```powershell
Stop-Process -Id (Get-Content ~/.harness/logs/cli-serve-8787.pid)   # Windows
```

### Address of a server

The address must be a plain `http` or `https` origin: no path, user name or password. Over plain `http` to another machine the client warns you, because
pairing codes and tokens travel unencrypted.

## `harness serve`

Starts the server on `127.0.0.1:8787` and opens the web interface in your default browser.

| Option | Default | What it does |
|---|---|---|
| `--port PORT` | `HARNESS_PORT` or 8787 | Port to listen on |
| `--no-open` | off | Do not open a browser |
| `--data-dir DIR` | `~/.harness/data` | Database and stored files |
| `--auth-dir DIR` | `~/.harness` | Main key of this computer |
| `--config FILE` | `config.json` in the auth directory | Configuration file |
| `--web-dist DIR` | found automatically | Folder of the web build |
| `--lan` | off | Also listen on the private network addresses of this computer, or only on the stored ones if there are any |
| `--lan-address IP` | | Listen on this private IPv4 address. Can be repeated, up to 8 addresses |
| `--save-lan` | off | Store the addresses of this start in `config.json`. Later starts then listen on them without an option. Use it again when they have changed: it looks for the addresses again, unless `--lan-address` names them |
| `--host HOST` | | Accept this extra host name in requests. Can be repeated |
| `--origin ORIGIN` | | Accept requests from this extra web origin. Can be repeated |
| `--keeper-ipc ENDPOINT` | | Connect to a keeper. Set by the deployment scripts |

`~` stands for your home directory. `HARNESS_HOME` replaces `~/.harness`. See [Getting started](getting-started.md#use-it-from-your-phone) for the local
network and [Security](../SECURITY.md) before you open the server to other machines.

## `harness tui`

Full-screen terminal interface. Without options it opens the most recent session. In a script or a pipe use `run` or `chat`.

The conversation has most of the room. The sessions stand beside it from 90 columns on; in a narrower terminal F7 lists
them. The last two lines show how the session stands and the keys that work at the moment. Answers are shown with their
headings, lists, tables and code. A tool has a mark: `✓` done, `✗` failed, `–` stopped, and a moving one while it works.

If the connection to the server is lost, the screen and your draft stay, and the client connects again by itself.

| Option | What it does |
|---|---|
| `--session ID` | Open this session |
| `--new` | Create a session in the current directory |
| `--cwd DIR` | Directory for `--new` |

| Key | What it does |
|---|---|
| Enter | Send. During a turn the message waits in the queue |
| Shift+Enter, Alt+Enter, Ctrl+J | New line. Many terminals on Linux and macOS send a plain Enter for Shift+Enter: use one of the other two there |
| Up, Down | Move between the lines of the input |
| Alt+Up, Alt+Down | Switch session |
| Ctrl+N | New session |
| Page Up, Page Down | Scroll by a page. The lines you read stay in place while the answer grows |
| F1 | Help |
| F2 | Show or hide thinking |
| F3, F4, F5 | Choose model, thinking effort, tier |
| F6 | Show the settings (read-only) |
| F7 | Find a session |
| Tab, then 1, 2 or 3 | Answer an approval: once, always, reject. Up and Down scroll what it is for |
| Letters, in a list | Filter the list. Up, Down and Enter choose |
| Esc | Close the open box |
| Ctrl+C | Stop the turn. Press again to quit |
| Ctrl+Q | Quit |

## `harness chat`

Chat in a plain terminal. Without options it continues the most recent session. It takes the same options as `tui`.

| Input | What it does |
|---|---|
| `/help` | List these commands |
| `/settings [SECTION]` | Show the settings |
| `/approve once`, `always` or `reject` | Answer an approval. `1`, `2` and `3` work too |
| `/exit` | Leave |
| Ctrl+C | Stop the turn. Press again to leave |

## `harness run`

Runs one prompt and exits. Without `--session` it creates a new session in the current directory.

```bash
harness run "Find out why the tests fail"
harness run "Continue with the next step" --session SESSION_ID
harness run "Summarize the open changes" --json --no-stream
```

| Option | What it does |
|---|---|
| `--session ID` | Continue this session |
| `--json` | Print events instead of the answer, one JSON object per line |
| `--no-stream` | With `--json`: leave out the live text and keep only finished events |

Without `--json` the last answer goes to standard output. Progress, approvals and warnings go to standard error.

The command follows the task to its end. When the server continues it by itself, in a new context window or because a background job reports back, the
command waits for that too. Ctrl+C while it only waits ends the command and leaves the job running.

An approval request waits for `/approve once`, `/approve always` or `/approve reject` on standard input. When standard input is closed, the request is
rejected, so a script never hangs. To run without questions, create the session with a fitting policy first (see [`session`](#harness-session)).

**JSON lines.** Every line is a JSON-RPC notification. Lines with `"method":"event"` carry a stored event: its name is in `params.type` (for example
`run.started`, `tool.state`, `message.finalized`, `permission.requested`, `run.finished`) and its content in `params.data`. Lines with `stream.snapshot`
and `stream.delta` carry the text while it is written.

**Exit codes**

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | The run failed, or the server could not be reached |
| 2 | Wrong usage |
| 3 | An approval was rejected or timed out |
| 4 | Paused because the quota is used up. The server continues later by itself: do not send the task again |
| 130 | Interrupted |

## `harness sessions`

In a terminal: a table of the sessions, the one used last first. In a pipe or a file: tab-separated lines, and the first
line names the columns: ID, state, archived, last active, title and directory. The list ends after 500 sessions; the web interface finds older ones.

## `harness session`

```bash
harness session create --cwd path/to/project --title "Fix the login" --tier high
harness session set SESSION_ID --tier med --effort medium
harness session get SESSION_ID
```

| Command | What it prints |
|---|---|
| `session create` | The ID of the new session |
| `session set ID` | A confirmation |
| `session get ID` | Everything about the session as JSON |

| Option | For | What it does |
|---|---|---|
| `--cwd DIR` | create | Project directory. Default: the current one |
| `--title TITLE` | create, set | Title |
| `--tier TIER` | create, set | `low`, `med`, `high` or `xhigh` |
| `--effort EFFORT` | create, set | Thinking effort: `off`, `low`, `medium`, `high`, `xhigh`, `max` or `persistent`. The model decides which ones it supports |
| `--policy POLICY` | create, set | `default` asks before every action that needs permission, `auto_edits` allows file edits, `auto_approve` allows everything |
| `--no-auto-tier` | create, set | Keep tier and effort fixed |
| `--features KEY=VALUE` | create, set | Change a [feature switch](configuration.md#feature-switches) for this session. Separate several with commas or repeat the option |
| `--features-json JSON` | create, set | The same as a JSON object |
| `--json` | create, set | Print the full answer of the server |

## `harness settings`

```bash
harness settings
harness settings providers --json
```

Shows the settings of the server; it changes nothing, and keys are hidden. Sections: `features`, `tiers`, `decision`, `providers`, `mcp`, `devices`,
`usage`, `appearance`. Change settings in the web interface.

## `harness chatgpt`

| Command | What it does |
|---|---|
| `chatgpt login` | Sign in with the browser. `--device` shows a code to enter on another device; this is always used for a remote server |
| `chatgpt import` | Copy the sign-in of the Codex CLI from `~/.codex/auth.json` on the computer of the server |
| `chatgpt status` | Show the accounts and the state of the sign-in. In a pipe or a file: as JSON |
| `chatgpt logout` | Sign out |

## `harness cache-keepalive`

Without an argument it prints the settings of the [cache keep-alive](context.md#cache-keepalive). In a pipe or a
file the answer is JSON. With a JSON object it changes the given fields:

```bash
harness cache-keepalive '{"max_idle_keepalives":0}'
```

PowerShell 7 takes this line as it is. The older shells of Windows need a backslash before each inner quotation mark, also for `--features-json`:

```powershell
harness cache-keepalive '{\"max_idle_keepalives\":0}'    # Windows PowerShell 5.1
harness cache-keepalive "{\"max_idle_keepalives\":0}"    # cmd.exe
```

## Maintenance commands

| Command | What it does |
|---|---|
| `harness backup verify --snapshot-db FILE --session-id ID` | Checks one session in a copy of the database. See [Backups](operations/backup.md) |
| `harness vacuum --data-dir DIR` | Rewrites the database to free disk space. Stop the server first and keep twice the size of the database free. See [Storage](operations/storage.md) |
| `harness ops list [--keep N]` | Lists the deployed releases |
| `harness ops clean [--keep N] [--yes]` | Shows which old releases would be deleted. `--yes` deletes them |
| `harness ops rollback COMMIT` | Goes back to a release that is still on disk |
| `harness deploy --hot RELEASE --keeper-ipc ENDPOINT` | Asks the keeper to switch to a staged release |
| `harness keeper status ENDPOINT [ID]` | State of the keeper, or of one deployment |
| `harness keeper preflight RELEASE DATA_DIR CONFIG` | Checks whether a release can be switched to without a restart |
| `harness keeper run ENDPOINT --brain RELEASE -- SERVE_OPTIONS` | Starts a keeper that supervises the server |
| `harness build-commit` | Prints the commit the program was built from. The deployment scripts use it |

`ops` works on Windows only and runs scripts of the repository: start it inside a checkout or pass `--repo PATH`. It also takes `--home PATH`,
`--release-root PATH` and `--port PORT`. See [Deploying on Windows](operations/deploy-windows.md).

Exit code 0 means success, 2 wrong usage, any other code a failure.
