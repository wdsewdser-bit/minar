[简体中文](zh-CN/tools.md)

# Tools

The assistant works with tools: it reads and changes files, runs commands, starts programs and opens websites. All of this happens on the computer on which
the Minar server runs. You decide in the [approval mode](features.md#approvals) what it may do without asking.

> A command can do everything your user account can do. The working directory limits the file tools, not the commands. See [Security](../SECURITY.md)
> before you work with a project you do not trust.

| Topic | In short |
|---|---|
| [Files](#files) | Read, search and change files, with a protection against overwriting your work |
| [Commands](#commands) | Run programs and tests |
| [Background work](#background-work) | Long commands and development servers |
| [Browser](#browser) | Open pages, click, read, take screenshots |
| [Web search](#web-search) | Search the internet and read public pages |
| [Images](#images) | Look at images and draw new ones |
| [MCP servers](#mcp-servers) | Add tools of your own |
| [Several steps at once](#several-steps-at-once) | Why you often see one script and not ten calls |

## Files

The file tools work inside the working directory of the session, and on files you attach to a message. Paths that lead out of it are refused.

- **Your changes are safe.** To change a file, the assistant has to know its current content. If you saved the file in the meantime, the change is refused
  and the assistant has to read the file again.
- **Every change is recorded.** The tab `Changes` of the inspector (`Ctrl+J`) shows what was changed. You can [take it back](features.md#going-back). This
  covers the file tools only, not files that a command writes.
- **Mistakes show up early.** After a change Minar checks the syntax of JavaScript, TypeScript, Python, Rust and JSON files, if the program for the check
  is installed. The assistant sees the error at once. The switch is `Silent syntax check after writing` (`enable_silent_preflight`).
- **Search follows `.gitignore`.** Ignored files do not show up, nor do the folders `.git`, `node_modules`, `target` and `.venv`. Files over 2 MB are
  skipped.

## Commands

Commands run in the working directory or in a folder inside it.

| System | Shell | On request |
|---|---|---|
| Windows | `cmd.exe` | Windows PowerShell |
| Linux, macOS | `bash`, or `sh` if there is no `bash` | `sh`, PowerShell 7 (`pwsh`) |

Of a very long output the assistant sees the beginning and the end. It can fetch the middle part when it needs it.

Commands cannot ask questions: there is nobody at the keyboard. Programs that wait for an input have to be started with options that answer it.

## Background work

- **Long commands.** A command that runs for more than five minutes moves to the background. The assistant can do something else, or end the turn. When the
  command ends, the assistant is woken and gets the result.
- **Services.** The assistant can start a program that keeps running, for example a development server, wait until its port answers, and read its output.

The tab `Jobs` of the inspector lists both. There you can end them (`Stop`), start a service again (`Restart`) and read its output (`Log`).

A service ends with the Minar server. If it has to live longer, ask for a persistent service: it survives a restart of Minar and ends after an hour at the
latest.

A command can also leave programs behind that nobody waits for. Minar keeps track of them and ends them after one hour. With `background_on_session_end` in
[`config.json`](configuration.md#configjson) you can have them ended earlier, as soon as the session is deleted or Minar stops.

## Browser

The assistant can open web pages, read them, click, type and take screenshots, for example to test the page it has just built. It uses Microsoft Edge,
Google Chrome or Chromium, whichever is installed, or the program that [`HARNESS_BROWSER`](configuration.md#paths-and-addresses) names. The browser runs
without a window and with a profile of its own: it never sees your bookmarks, cookies or passwords.

- **Every site needs your permission** once per session, unless the approval mode is `Allow everything`. Pages on your own computer are approved one port at a time,
  such as `localhost:5173`. Other addresses in your private network are refused.
- **Pages load only from allowed sites.** Scripts, images and data from other sites are blocked. If a page looks broken, ask the assistant to open those
  sites as well.
- **Signing in.** If a page needs a login, ask the assistant to show the browser window, and sign in there yourself. The login stays in the profile of this
  browser.
- **Off switch.** `Built-in browser` (`enable_browser`) decides for new sessions. A running session keeps what it was started with.

## Web search

Once you are signed in to [ChatGPT](channels.md#chatgpt), the assistant can search the internet and read public pages, whichever model you talk to. Subagents
that may only read can do it, too. A search takes one or two seconds and does not need the browser.

- **It does not ask for permission.** ChatGPT fetches the pages, not your computer. Pages in your own network and pages that need a login cannot be read this
  way.
- **What leaves your computer:** the words of the search and the addresses of the pages go to OpenAI, also when you talk to a model of another provider.
- **Off switch.** `Web search` (`enable_web_search`).

## Images

- The assistant can look at PNG, JPEG, WebP and GIF files up to 5 MB and at the screenshots of its browser. They also appear in the chat. The switch
  `Images and screenshots in the chat` (`enable_chat_image_preview`) hides them.
- If you are signed in to [ChatGPT](channels.md#chatgpt), it can also draw images and change existing ones. They are saved as PNG files in the working
  directory. One image takes about 30 seconds and uses up some of your ChatGPT limit.

## MCP servers

MCP is a common standard for tools that others have written: for databases, design programs, issue trackers and much more. Minar can use every MCP server
that is a program on your computer (transport `stdio`). Servers that only have a web address are not supported.

To add one, open `Settings` → `MCP servers`:

1. Under `Add an MCP server (stdio)`, enter a name. Letters, digits, `-` and `_` are allowed, but not two `_` in a row.
2. Enter the command, for example `npx`, and the arguments as a JSON list, for example `["-y", "@modelcontextprotocol/server-everything"]`.
3. Add environment variables as a JSON object if the server needs them.
4. Press `Add to the draft`, then `Save` at the bottom of the page.

The page then shows how many tools the server offers. `Reconnect` starts it again.

| Setting | Meaning |
|---|---|
| `Allowed tools` | Only these tools are offered. Empty means all |
| `Blocked tools` | These tools are never offered |
| `Time limit in seconds` | How long one call may take: 120 seconds by default, 3600 at most |

Good to know:

- An MCP server is a program with the rights of your user account. Only add servers you trust.
- Tools that the server does not mark as read-only ask for permission, depending on the approval mode.
- By default, MCP tools are discovered on demand. The model sees a small catalog gateway instead of all tool schemas, then describes only a needed tool. The original tool's approval rules and exact arguments still apply, and discovery does not change the prompt's tool catalog. For compatibility with a model that needs the direct tool definitions, turn on `Always include MCP tool definitions` in MCP settings. A warm window can retain its existing eager catalog until the next window.
- Environment variables are stored in the database as plain text. They are part of every [backup](operations/backup.md).

## Several steps at once

By default the assistant does not call the tools one by one. It writes a short JavaScript program that reads files, changes them and runs the tests in one
go. This is faster and cheaper, because the model does not have to be asked again after every step. In the chat you see the program and each of its steps.

The program has no access of its own to files, commands or the network. It can only use the tools on this page, and every step needs the same permission as
a single call.

These names show up in such a program:

| Name | What it does |
|---|---|
| `h.read`, `h.read_many` | Read a file, or several at once |
| `h.grep`, `h.glob` | Search text, find files by name |
| `h.edit`, `h.write`, `h.apply_patch` | Change files |
| `h.bash`, `h.sh` | Run a command; `h.sh` returns less |
| `h.daemon_start`, `h.daemon_logs`, `h.daemon_stop` | Start, watch and stop a background service |
| `h.browser`, `h.image_gen` | Use the browser, create an image |
| `h.web_search`, `h.web_open` | Search the internet, read a public page |
| `h.verify_targets` | Run chosen tests |
| `h.history`, `h.ledger` | Look up earlier parts of the session, read or change the ledger |
| `h.ledger_append`, `h.ledger_read`, `h.job` | The same as the tools of these names |
| `h.context` | The same as the tool, for models that cannot call it beside a program |
| `h.subagent_wait` | Wait for subagents |
| `h.evidence_slice` | Read the part that was left out of a long result |
| `store`, `load` | Keep a small function, a command or a value for the later programs of the session, and get it back |

The description that the model gets is in `crates/types/src/run_code_desc.md`.

If you prefer single calls, choose `classic_tools` as `Tool surface` in the [settings](configuration.md#feature-switches).
