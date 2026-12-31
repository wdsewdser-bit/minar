[简体中文](CHANGELOG.zh-CN.md)

# Changelog

This file lists what changed in each version of Minar, the newest first. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), the version numbers follow [Semantic Versioning](https://semver.org).

## 1.0.2

### Added

- Web search: with a ChatGPT account, every model can search the internet and read public pages, in one or two seconds and without the browser. Read-only subagents can do it, too. The switch is `Web search`.
- Pictures of large texts (experiment, off by default): each model can have its own style. Besides the usual one there are `Roomy`, `Compact`, `Proportional` and `Shared starts once`. The last one makes the pictures about 11 percent smaller than the standard style and is so far only advised for Opus 5.6.
- The two long tasks of our benchmarks are public, with the commands to run them yourself: [bench-tasks-1](https://github.com/wdsewdser-bit/minar/releases/tag/bench-tasks-1).

### Changed

- The web interface, the full-screen client (`harness tui`) and the command line have a new design. The web interface is calmer, and only sessions that run or wait for you have a dot. The full-screen client shows Markdown, the state of every tool and what a permission is for, and F7 finds a session. The help of the command line is grouped by purpose.
- GPT models on a ChatGPT sign-in can use a context window of more than 272k tokens, if you set a larger one. Before, Minar cut it to 272k.
- Pictures of large texts are about 14 percent smaller, and in our reading test Sonnet 5.6 and GPT-6.3 Astra misread fewer lines in them. Claude now gets results from about 200 tokens on as pictures instead of 600.

### Fixed

- After a lost connection, a session could stand still when a notice of a background job arrived. It now goes on.
- With `Use credits when the quota of the subscription is used up` switched on, a GPT session was still asked to stop at 90 percent of the quota. It now goes on with credits.
- In pictures, a number right behind a run of blanks was read as one number with it, and Han characters had lost the top of their strokes.
- When pictures replaced the results of a program, Claude could read that a hook had stopped it, or end its turn before the work was done.
- Full-screen client: answers of several steps were shown twice, failed or paused turns said nothing, and characters typed with AltGr were lost on Windows.
- Hot updates on Windows: they waited for as long as a Claude session on the channel `sdk_harness` was at work, could fail because the database was being read, and reported a failure when a notice of a background job was waiting. A deployment that failed at once could also end with a message about a missing process instead of the real reason.

## 1.0.1

### Added

- Experiment, off by default: large results and the overview of a new context window go to the model as pictures. A picture costs Claude less than half of the text, and GPT about two thirds. In our two tasks this made Opus 5.6 about 15 and 37 percent cheaper with nearly the same score. On five public tasks, Minar with pictures cost 37 percent less than Claude Code. You choose the models it applies to; at first these are Opus 5.6 and Sonnet 5.6. A result that is mostly numbers stays text, because models misread long rows of numbers in a picture. Works on every channel that takes images.

### Changed

- ChatGPT: answers start sooner, above all in long conversations. Minar keeps a connection open and only sends what is new, and an answer no longer waits for the summary of the thinking.
- ChatGPT: the models write their programs as plain text and no longer inside JSON, where every quote and every line break costs them something extra. A program takes about 10 percent fewer tokens, so it is written sooner.
- ChatGPT: the models tell you their progress right before the next program. Before, this took a request of its own.
- A program can also write to the ledger, look up earlier parts of the session and wait for background jobs. Before, each of these took a call of its own.
- The models tell you their progress about every ten steps and when they find something important. Before, they did so every few steps.
- The output of a successful command is shown to the model whole up to 4 KB, and a longer one with its beginning and its end. Before, only the last three lines were left of anything longer than six lines, and models often ran the command again.
- A program can store a small function or a command, and later programs of the session load it instead of writing it again. It is still there after a restart, in the next context window and in a branch of the session.
- A change to a file takes just the old text and the new one. Before, the model had to name the lines and the version of the file, or write a patch. The switch `edit_by_string` is gone, because this now always works.
- An old text with a few wrong characters still finds its place, as long as only one place is close. When the text is not in the file, the model sees the closest lines. Before, every slip cost another reading of the file.
- The model reads up to 16,000 characters of what a program prints. Before, it was 8,000 unless the model asked for more.
- What the model reads after a program is shorter: one line for all the files it changed, and for a command that failed only its place in the program and its exit code. Before, every file had a line of its own and a failed command a whole record, and the model read them again with every later step.
- A model prints what a tool returns as it is and reads plain text: a file with its line numbers, the matches of a search by file, the output of a command. Before, every program picked out the fields and put the lines together itself. What a program that failed says is plain text now, too.
- When half of a context window is used, the model only hears how full it is. Before, it was also asked to keep the ledger current, and wrote entries that nothing needed.
- The models keep a change as large as the request and no larger. They add a test where you or the rules of the project ask for one, or where a mistake would go unnoticed, and a comment only for a reason that the code does not show. They write short, direct code: a step that is used once stays where it is used, and protection that nobody asked for is mentioned in the answer instead of added. They check their own work with commands that leave nothing behind.

### Fixed

- `harness run` waits for the jobs and subagents that the model left in the background, and for its answer to their results. Before, it ended with the turn, although the model had only stopped to be woken by them.
- Sometimes a model gets stuck while it writes a tool call and only repeats itself. Minar now cuts such an answer off soon and the model sends the call again. Before, it went on up to the output limit, which could take most of an hour.
- A notice that a restart of the server had cut a turn short stayed below the output for good, even when the turn had gone on. It now goes away as soon as the turn goes on.
- Some calls were refused although it was clear what they meant: patches whose lines are in the file more than once although only one place fits their order, patches that lack a plus sign in a new file, shell names such as `powershell` and `bash`, and waiting times that are too long. They now work, so the model does not have to try again.
- When the assistant cancelled a background job, the notice of its end still woke the session for one more turn. The assistant now sees the end in the answer to its cancellation.
- Two changes to a file in one call were refused when the texts they looked for shared a word, even if neither changed it. They are now both made. Only changes of the same text are still refused.
- A program that called `h.edit` with an empty list of changes crashed, and in some sessions no program and no tool worked again until the next start of the server. The call is now refused, and a crash inside a tool ends only the call it happens in.
- OpenAI models had to fill in every optional parameter of a tool, and often chose waiting times and time limits that were far too short. These parameters are now optional for them, too.
- Compatible services that send the thinking of their models without a signature did not get it back, so the model began to think from scratch at every step. The model that wrote it now gets it back.

## 1.0.0

The first public release. [Getting started](https://github.com/wdsewdser-bit/minar/blob/main/docs/getting-started.md) describes the installation.

### Added

- One program for Windows, Linux and macOS with a web interface, a terminal interface and a command line. An install script downloads the archive for your system.
- Models through Claude and ChatGPT subscriptions, the AGY command line, and API keys for Anthropic, OpenAI, DeepSeek and compatible services. The assistant has the same tools on all of them. Four tiers from fast to strong, each with an optional second model.
- Long tasks: a ledger, and new context windows that start with your words, the progress and the next step.
- Tools for files, commands, background services, a browser, images and MCP servers. The assistant can combine many steps in one call.
- Subagents and teams that work on parts of a task at the same time.
- Going back to an earlier message, with the conversation, the files or both, and branches of a session.
- Automations by schedule, usage and estimated cost of every turn, and a pause before a subscription limit is reached.
- Approvals for actions, and phones that are paired with a code in your own network.
- A check for backups of sessions. On Windows also deployment scripts that update your own build without a restart.

Good to know: the web interface is in English and Chinese, the terminal interface and the command line are in English. Minar is made for one person and is not a sandbox. Read [Security](https://github.com/wdsewdser-bit/minar/blob/main/SECURITY.md) before you open it to other devices.
