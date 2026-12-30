[简体中文](zh-CN/features.md)

# Features

What Minar can do beyond a plain chat, and when it is worth using. Most of it is switched on and off on the settings page;
[Configuration](configuration.md) lists every switch.

| Topic | In short |
|---|---|
| [Tiers](#tiers) | Four names for models, from fast to strong |
| [Automatic tier](#automatic-tier) | Minar chooses the effort or the tier for each turn |
| [Approvals](#approvals) | What the assistant may do without asking |
| [Going back](#going-back) and [branches](#branches) | Undo a wrong turn, or try two ways |
| [Subagents](#subagents) and [Ultra](#ultra) | Work in parallel, alone or as a team |
| [Automations](#automations) | Start tasks by a schedule |
| [Quota automation](#quota-automation) | Pause before a subscription limit and continue after it |
| [Usage details](#usage-details) | What a turn used, and what the model did with it |
| [Task constraint](#task-constraint) | One rule the assistant must not forget |
| [Prefetch](#prefetch), [early stops](#early-stops), [mistake notes](#mistake-notes) | Optional helpers, off by default |

## Tiers

A tier is a name for a model. Each of the four tiers has a `Main model` and, if you like, a `Second model`. Set them under `Models and tiers`,
for this computer or for one project.

| Tier | Good for |
|---|---|
| `low` | Searches and small steps that are described exactly |
| `med` | Everyday work |
| `high` | Difficult changes, design, reviews |
| `xhigh` | The hardest problems |

- A session runs on one tier. Choose the tier, a model or the thinking effort in the bar of the input box.
- The assistant can use another tier for one step or one turn, for example a stronger one for a hard question.
- In a long session a change of model would make the new model read everything again. For a single step or turn Minar therefore asks the other model for
  advice in a short separate request, and the model of the session goes on with the answer.
- If the provider of the main model cannot be reached, the second model answers this turn and Minar tells you so. A model that you chose by hand is never
  replaced: you get an error.

## Automatic tier

Minar can choose the thinking effort or the tier at the start of each turn. A decision model of Google rates the task. This needs a Gemini API key, and
parts of the conversation, the ledger or your code can be sent to Google.

1. Open `Automation` in the settings and enter a key under `Keys of the decision API`. The server can also read it from the environment variable `GEMINI_API_KEY`.
2. Switch on `Automatic decisions` and choose the mode: `Only the effort of the current model (default)` changes only the thinking effort of the current model,
   `Switch between the tiers low, med and high` changes the tier.
3. In the session choose `Automatic` as effort or tier. Other sessions are not affected.

A higher value is used at once. A lower one is used only after two equal suggestions in a row, because switching back and forth costs cache. You can change
this number under `Caution before going down`; `Only up, never down` never goes down.

`Shadow mode` only records the suggestions. Use it to compare them with your own choices before you rely on them. If the decision service fails,
Minar uses the value you had chosen before and sends your message anyway.

## Approvals

Reading and searching never needs a permission. These actions do, unless the session allows them:

| Action | `Ask every time` | `Allow edits` | `Allow everything` |
|---|---|---|---|
| Change files with the file tools | ask | allow | allow |
| Run commands, start or stop background services | ask | ask | allow |
| Open a website in the built-in browser, once per site | ask | ask | allow |
| Call an MCP tool that is not marked as read-only | ask | ask | allow |
| Generate images, run chosen tests | ask | ask | allow |

The approval card shows the exact command or file. You can answer in four ways:

- `Allow once`: allow it this time.
- `Always allow …` with a command or a folder: from here on, commands that begin the same way, or changes in this folder, run without a question. Chained commands
  still ask.
- `Always allow in this session`, or `Always allow: …` with the kind of action: never ask again for this kind of action.
- `Reject`: reject it. The assistant sees that and looks for another way.

"Always" rules belong to one session and survive a restart. Only devices with the right to manage Minar can create them. A question without an answer
counts as rejected after five minutes. `Waiting for approval in all sessions` lists the sessions that wait for you.

Approvals protect you from surprises, not from a hostile program: read [Security](../SECURITY.md).

## Going back

Open the menu of one of your messages and choose `Go back to before this turn…`. A running turn must be stopped first.

| Choice | What happens |
|---|---|
| `Conversation only` | The conversation ends before this message. Files stay as they are |
| `Files only` | Files return to their state before this turn. The conversation stays |
| `Conversation and files` | Both |

- Minar shows a preview of every file first. If a file was changed by someone else in the meantime, it reports a conflict and does not overwrite it.
- Only changes made with the file tools can be taken back. Files that a command has written or deleted are not recorded: use Git for those.
- `Undo going back` takes back a conversation-only step until you send the next message.

## Branches

`Fork` in the header copies the session as it is; `Fork from this point` in the menu of a message copies it up to that message. Both sessions continue
independently, and the original does not change. They share the project directory: for two different versions of the files use two Git worktrees.

## Subagents

The assistant can hand parts of a task to subagents. A subagent has its own context, works in the same project directory and returns a report. Several can
work in parallel while the main session goes on, and the session wakes up when a report arrives. Good uses are searches in a large project, independent
changes and a second opinion.

The button `Subagents` shows them. Open one to read everything it did. A finished subagent keeps its context, so the assistant can give it a
follow-up task.

You can also change your mind while subagents work. Tell the main session, for example: "Tell the subagent to leave the tests alone" or "Stop the subagents
and show me what they have". A message reaches a running subagent at its next step. A stopped one hands over what it has so far.

A subagent can also turn to the main session. When it needs a decision, it asks and stops there. It goes on as soon as the
assistant answers, and services that it has started keep running meanwhile. When it only has something to report, it says so
and keeps working.

Every subagent uses tokens of its own. Turn subagents off for one session or for all with `Allow subagents and teams`.

## Ultra

Ultra turns a session into a team. The main session splits the work into cards, gives each card to a member and checks the results. Use it for large tasks
with several independent parts; for a small task it only costs more.

Switch on `Ultra` in the bar of the input box or when you create the session. The panel of the subagents then shows the team board with every card, its
state (`In progress`, `To be checked`, `Needs work` or `Accepted`), its results and the open questions.

- **Roles.** The settings for models and tiers contain the tier of each role: main session `high`, team lead `med`, one-off member `low`, resident member
  `med`, reviewer `high`.
- **Checks.** The check of a card is fixed before the work starts: a test command, or a criterion that the owner of the card judges.
- **Strict pytest check.** The assistant can name exact pytest cases and the files they prove. Minar then runs these cases itself. Skipped or missing cases
  do not count as passed, and neither does a result if one of the files changed in the meantime. This covers only the named tests: it does not replace the
  full test suite.
- **Channels.** Members run on Claude through the SDK or on an API provider.

## Automations

An automation starts a session with a fixed prompt. You choose when: `Every full hour`, `At an interval (minutes)` of up to a week, by a `Cron expression`
(five fields, local time; when it names a day of the month and a day of the week, one of them is enough) or `Only by hand`, when you press `Run now`.
Create one under `Automation` in the settings with `New task`.

| Setting | Meaning |
|---|---|
| `Prompt of the task` | Say what to do, where, and when the task counts as done |
| `Working directory` | Folder for the runs. Default: `automations` in the Minar home directory |
| `Sessions at the same time` | How many sessions of this task may run at the same time, 1 to 10 |
| `Subagents per session (1–8)` | How many subagents each session may run at the same time, 1 to 8 |
| `Model and effort of the session`, `Model and effort of the subagents` | Other models than the defaults |
| `Marks in the last answer that archive the session (separated by commas, optional)` | The session is archived when a line of the answer is one of these marks |

- **Automations run without approvals** (`Allow everything`). Give them only prompts and projects that you trust.
- Every run starts in a new, empty folder inside the working directory. To work on a project, write its path into the prompt.
- Without your own marks, `[automation:done]` and `[automation:none]` count. Tell the assistant in the prompt to end with one of them.
- They run only while the server runs. A start that is more than an hour late is skipped.

## Quota automation

For the subscriptions of Claude and ChatGPT. It is on by default; the settings are under `Automation`, `Quota: wrap up and wake up`.

- When 90% of the five-hour quota is used, Minar lets the assistant finish its current step and pauses the session. It continues by itself 90 seconds after
  the quota resets.
- When 90% of the weekly quota is used, Minar asks for a handoff, so that the work can go on elsewhere.
- Running subagents are told too: they save or write down what is unfinished and end. When one still works after five minutes, the page says so. Minar does
  not stop it by force.
- `Limit for the used quota (%)` changes the 90%.
- `Use credits when the quota of the subscription is used up` lets Minar use paid credits when all accounts are used up. While the account in use has
  credits, sessions do not pause at the limit above. Off by default.

A session that is paused like this needs nothing from you: do not send the task again.

## Usage details

Below each answer Minar shows the tokens of the turn: the input, the share of it that came from the cache, what was written to the cache
and the output. The tab `Context` of the inspector shows the cache hit rate of the whole session.

`Usage details` next to these numbers opens the records behind them. They cover the main model, without subagents, prefetch and cache keepalive.

- `Check of the run` shows the responses of the model in time order: what each one did, how long it took and how many tools it called at once. Many
  single calls in a row are a sign that the same work could take fewer steps.
- `Use as baseline` keeps a finished turn for comparison. Then open the details of another turn to see both side by side. Reloading the page
  clears the baseline.
- Costs are an estimate from the tokens and a price list inside Minar. They are not your bill: a subscription does not charge per token.
- `Unknown` means that a value was not reported or that Minar has no price for the model. It does not mean zero.

## Task constraint

One rule that the assistant must keep in mind during the whole session, for example "Do not change the public API". Open `Task rules` below the input box, write
up to 1,200 bytes (about 200 English words or 400 Chinese characters) and confirm with `Switch on`. Minar gives the text to the main model,
and gives it again after the context window has changed.

- It works on every channel. Subagents do not receive it.
- You can change or remove it while the session is idle.
- It does not grant any permission.

Rules that belong to a project are better kept in a file of that project: see [Project instructions](context.md#project-instructions).

## Prefetch

With `Look up code before the answer` Minar looks for the relevant source code before the model answers. It decides whether the question needs that, lets a cheap model search
the project without changing anything, and adds the passages it found to your message. This can save the main model several steps in a large project. It
takes at most 10 seconds, with the Gemini decision model up to 35.

Under `Backend for the prefetch decision` you choose who decides: the model of the `low` tier (default) or the Gemini decision model.

## Early stops

Some models end a turn with a list of remaining steps instead of doing them. With `Go on once after an early stop` Minar asks the Gemini decision model whether that happened
and, if so, lets the assistant continue once. It does not continue when the assistant needs an answer from you. This uses the same key as the [automatic
tier](#automatic-tier).

## Mistake notes

With `Notes about mistakes` (in the experiments of `Features and context`) the assistant can write down a mistake it made and what worked instead, once it has checked the correction.
The note stays with the task when the context window changes, so the same mistake is less likely to come back.

- At most four notes per run, each up to 300 bytes. They are dropped when the run ends.
- The assistant decides whether to write one. Minar checks that the note points to a failed and a later successful tool call.
- It needs `New windows for long conversations`. Subagents do not write notes.
