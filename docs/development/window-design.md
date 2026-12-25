[简体中文](../zh-CN/development/window-design.md)

# Window design

This page explains the rules by which Minar starts a new context window, what the new window begins with, and why. It is for people who change this code.
[Context](../context.md) describes the same thing from the user's side.

| Topic | In short |
|---|---|
| [Why change the window](#why-change-the-window) | A long window costs more at every step, a new one costs a rebuild |
| [Where a window can change](#where-a-window-can-change) | It depends on who keeps the conversation |
| [When a window changes](#when-a-window-changes) | Three lines and a few special cases |
| [When the model asks for it](#when-the-model-asks-for-it) | Fresh notes, a waiting time and a safe point |
| [What the new window starts with](#what-the-new-window-starts-with) | A fixed order with fixed limits |
| [Ledger fields](#ledger-fields) | The notes that are written for the next window |
| [Continuing after the turn](#continuing-after-the-turn) | The model can go on by itself, up to three times |
| [Subagents](#subagents) | Two windows without progress end the work |
| [Keeping the cache](#keeping-the-cache) | The beginning of a window never changes |
| [Experiments](#experiments) | Two functions that are off, and what was measured |
| [Events](#events) | What to look at when something is wrong |

## Why change the window

Every step sends the whole window again. Most of it comes from the prompt cache of the provider and costs a fraction of the normal price, but the sum grows
with every step. A new window is short. Its first request is not cached, though: the provider has to read all of it at the full price or more. And what was
left out has to be looked up again.

So Minar changes windows rarely, at points where little gets lost. While there is room, the model chooses the moment, because it knows best when one part
of the work is done.

## Where a window can change

| Channel | Who keeps the conversation | Where the window can change |
|---|---|---|
| API providers, ChatGPT, AGY gateway | Minar. It sends all messages with every request | After a complete round of tool calls, and between two turns |
| Claude Agent SDK | The program Claude Code, in a session of its own | The same places. Minar opens a second Claude session with the handoff text and drops the first one when the second has started |
| AGY, interactive Claude CLI | The program itself | The same places. During a turn only when the model asks: its program ends, and the turn goes on in a new conversation that begins with the handoff text |

A round is all tool calls of one answer. The window never changes between a tool call and its result.

The switch `enable_in_turn_handoff` keeps a turn in its window, on every channel. The model cannot ask for a new one then, and only a full window or a request
that the provider refused still changes it before the turn is over. `enable_skeletal_handoff` turns off all changes.
[Configuration](../configuration.md#feature-switches) has the details.

## When a window changes

Minar compares the tokens of the last request with the context limit of the session.

| Line | Claude | Other channels | What Minar does |
|---|---|---|---|
| Hint | 50% | 50% | Reminds the model to keep its ledger current |
| Soft | 75% | 65% | Asks for progress, decisions, the next step and the places in files that are about to be changed |
| Upper | 90% | 75% | Tells the model to write its notes and to start no more work in this window |

The settings `handoff_soft_remind_percent` and `handoff_force_percent` move the soft and the upper line.

What happens at the upper line depends on the channel:

- **API providers and ChatGPT.** If the notes are out of date, Minar asks for them once and lets one more step pass. Then it changes the window. If there
  is no room for another step, it changes at once.
- **Claude during a turn.** Minar asks for the notes, but the model decides. Minar changes the window itself only when the limit is reached.
- **AGY, interactive Claude CLI.** Minar asks for the notes. If the model does not ask for a new window, it changes when the turn has ended.

A window also changes in these cases:

| Case | Reason |
|---|---|
| The cache has expired, and the window is at least 25% full | The next request pays the full price anyway, so it may as well be a short one |
| The data of the window reaches 20 MiB | Images need little of the token limit but much space in a request |
| The provider refused the content of the window for safety reasons | The old window can no longer be used |
| A subagent gets a new task, and its window is already above the upper line | The new window starts before the first request |

## When the model asks for it

The model calls the tool `context` with `action: "new"`. Minar decides when the round of tool calls is complete. All of this must be true:

- **The notes are fresh.** The model wrote to the ledger in this window. Since then there were at most five tool calls, and none of them changed a file.
- **The waiting time is over.** After a change, the window must have grown by 60,000 tokens since its first request, or 30 requests must have been sent.
  There is no waiting time in the first window of a session, above the upper line and for subagents.
- **Nothing is in the way.** No tool call or background command is running, and no entry for the ledger failed in the same batch. With Claude no message
  may be waiting either: the model reads it first and may then ask again. With an API provider the new window opens first, and the message follows in it.

If one point is missing, the model gets the reason as text, and its request is over. Minar does not come back to it after a later round. `context` with
`action: "status"` shows how much of the waiting time is left (`cooldown_remaining_tokens`, `cooldown_remaining_requests`).

If the new window cannot be opened, the work continues in the old one. The model may ask one more time, after it has recorded new progress. If it was the
limit that forced the change, Minar does not try again in this turn.

## What the new window starts with

The handoff text has at most 96 KiB. It contains, in this order:

| Part | Limit |
|---|---|
| The last message of the user | Whole up to 8 KiB. Otherwise the first and the last KiB, and the number under which the model finds the rest |
| The memory tower, see below | 15,000 tokens |
| Standing requirements of all open tasks | 3,000 bytes per task |
| The ledger | 24 KiB. Open tasks and entries that begin with `Decision:` come first. Closed tasks shrink to their title or are left out |
| Current text around the places the model marked in files | 7,500 bytes |
| The last eight tool calls | 460 characters of the input and 640 of the result, each |

If the text gets too long, the tool calls are left out first. The other parts stay.

API providers and ChatGPT receive the same parts in another form. The message of the user and the last round of tool calls stay as real messages, and the
memory tower is part of the instructions.

### Memory tower

The memory tower is a short version of everything that happened before. It has three parts:

| Part | Tokens | Contents |
|---|---|---|
| 1 | 2,000 | Pinned messages, notes and the files used last |
| 2 | 3,000 | One short card for each older section of the conversation |
| 3 | 10,000 | The last messages, shortened |

If the context limit is below 60,000 tokens, the tower gets 25% of it, divided in the same way. No model writes the tower: it is cut from the original
texts. The same conversation therefore always gives the same tower.

## Ledger fields

The model writes its notes with the tool `ledger_append`.

| Field | Limit | Purpose |
|---|---|---|
| `task_id`, `title` | 100 and 240 bytes | Which task. A later entry with the same `task_id` replaces the earlier one in the handoff |
| `status` | | `in_progress`, `done`, `blocked` or `superseded` |
| `text` | 1,800 bytes | What is done, found and decided |
| `next_step` | 1,200 bytes | Required while the task is in progress |
| `evidence` | 12 numbers | The tool results that prove it. Required for `done` |
| `anchors` | 8 | Path and exact text of places that are about to be changed. The new window shows the current state of the file there |
| `work_style` | 1,200 bytes | What the next window would have to learn again: methods that worked, signatures, data formats |
| `standing` | 3,000 bytes | Rules that must hold until the task is done |
| `progress_seq` | one number | Adds the result of one more tool call, 640 characters long. It is left out if a later call changed a file |
| `continue_after_turn` | | See [Continuing after the turn](#continuing-after-the-turn) |

`work_style` and `standing` keep their value until the model writes them again; with `add: true` new lines are added. If a new `standing` lacks a line of
the old one, the answer lists it under `standing_removed`. Minar takes no rules out of the conversation by itself: it carries what the model wrote, word
for word.

## Continuing after the turn

A turn can end while work is left. With `continue_after_turn: true` the model asks Minar to go on in a new window. Main sessions on
every channel can do this, unless `enable_in_turn_handoff` is off.

Five seconds after the end of the turn, Minar starts the next one. A message from the user during this time cancels it. Minar goes on only if the turn
succeeded, the window is above the hint line, the ledger is fresh and has a next step, and the model did not end with a question. One chain has at most
three such turns. From the second one on, the window must really have changed, a tool call must have succeeded in it, and the next step must be a different
one.

If the context is not high when the model asks, the answer says so (`continue_after_turn_requested: false`), and the model goes on in the same turn.

## Subagents

A subagent changes windows by the same rules, but without the waiting time. Its limit is `max_rollovers`, 12 if the main model gives no other number.

After two windows in a row without progress, Minar stops the subagent and tells the main model that the task is not finished. Progress is a changed file, a
new task, status or next step in the ledger, or new evidence. Before it judges a window, Minar gives the subagent one chance to write its notes.

## Keeping the cache

The cache of a provider covers a request up to the first character that differs from the one before. These rules follow from that:

- Each window has a fixed beginning: the tool list, the instructions and the memory tower. It is built once, when the window starts, and then sent
  unchanged. After a restart of the server it is read back from the database.
- New text goes to the end. This is also true for reminders about the ledger and for notes about finished background work.
- Old images are replaced by a line of text only when the window changes.
- Going back to an earlier point, a changed pin and a changed feature switch rebuild the beginning. The next request is then more expensive.

OpenAI has one special case: for some models, text in the field `instructions` is never cached. Minar sends its fixed text as the first message instead.
See [Channels](../channels.md#openai-standing-instructions).

## Experiments

Both functions are off. The [environment variables](../configuration.md#context-windows) turn them on.

**Change by cost** (`HARNESS_ECONOMIC_HANDOFF=1`), only on the Claude Agent SDK. After each round, Minar compares reading the old window from the cache with writing a new one,
for a single request, and changes when the new one is cheaper. In long benchmark tasks this happened about every 130,000 tokens. The cost stayed within 4%,
the model needed 32 to 39% more responses, and the tasks took about 10 minutes longer. That is why it is off.

**Mention the cost** (`HARNESS_HANDOFF_COST_HINT_TOKENS=100000`). When the window has reached this size and the model has just written to the
ledger, Minar mentions once per window that a new window would save input. It never changes the window by itself.

To judge such a function, compare runs of the same task with the same model, channel and version of Minar. Look at the quality first, then at the time, the
number of windows and the total cost. [Benchmark tools](benchmarks-tools.md) helps with that.

## Events

These events are stored with the session:

| Event | Meaning |
|---|---|
| `context.bridge_handoff` | The Claude Agent SDK continues in a new window |
| `context.api_window` | Another channel continues in a new window during a turn |
| `context.activated` | A new memory tower is in use, on every channel |
| `context.handoff_advised` | Minar reminded the model. `level` is `cost` for the experiment above |
| `context.handoff_rejected` | The waiting time was not over, with the rest of it |
| `context.bridge_handoff_cancelled` | Something else was in the way, with the reason |
| `context.bridge_handoff_failed` | The new window could not be opened |
| `context.bridge_handoff_budget_exhausted` | A subagent has used up its windows |
| `context.bridge_auto_handoff_planned`, `_skipped`, `_cancelled` | The decision to continue after the turn |
| `context.economic_handoff` | A change by cost |
