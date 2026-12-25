[简体中文](zh-CN/context.md)

# Context

A model can hold only a limited amount of text. This page explains how Minar keeps a long conversation going, what survives, and what you can do so that
nothing important gets lost.

| Topic | In short |
|---|---|
| [Windows](#windows) | When the text gets too long, the assistant continues in a new window |
| [Ledger](#ledger) | The assistant's own notes about the task |
| [Pins](#pins) | Messages that must not get lost |
| [Looking things up](#looking-things-up) | Nothing is deleted; the assistant can search the whole conversation |
| [Images](#images) | How long screenshots stay in view |
| [Project instructions](#project-instructions) | Files such as `CLAUDE.md` |
| [Cache keepalive](#cache-keepalive) | Keep the next message cheap after a pause |

## Windows

A model reads the whole conversation again at every step. The space it has for that is called the context window. When the window is nearly full, Minar
starts a new one, and the assistant continues there with the same task. Minar calls this a handoff (`换窗`).

You do not have to do anything. The conversation on the page stays complete, and a card named `上下文换窗` marks the place.

Two lines decide when it happens:

| Line | Claude | Other channels | What happens there |
|---|---|---|---|
| `换窗软提醒阈值（%）` (soft) | 75 % | 65 % | The assistant is asked to write down its progress and to change windows at the next good moment |
| `自动换窗阈值（%）` (upper) | 90 % | 75 % | Minar changes the window at the next safe point. While Claude is working on a turn, it asks Claude to do so, and does it itself only when the window is full |

You can change both [in the settings](configuration.md#feature-switches). Lower values make each step cheaper, but the assistant has to look up details
more often. The tab `上下文` of the inspector (`Ctrl+J`) shows how full the window is.

You can also ask for it: "Write down your progress and continue in a new window." This makes sense when one part of the work is done and the next part
needs little of what was said before. On AGY and with the interactive Claude CLI the assistant cannot do this itself.

[Window design](development/window-design.md) describes the exact rules.

The switch `长对话自动换窗与历史压缩` (`enable_skeletal_handoff`) turns all of this off. Then a conversation can become too long for the model.

### What a new window starts with

- Your last message. Up to 8 KB it is carried whole. Of a longer one the assistant sees the beginning and the end, and can read the rest.
- The [ledger](#ledger) with the standing requirements.
- Everything you [pinned](#pins).
- A short version of the earlier conversation. It is cut from the original texts; no model is asked to write it.
- The last steps, so that finished work is not done twice.

## Ledger

The ledger (`账本`) is the assistant's notebook for this session. For each task it holds the state, the next step, the decisions, and which tool results
prove that something is done. A new window starts from these notes.

You find it in the inspector, tab `账本`, with one card per task.

- **Read along.** The cards show what the assistant believes to be true. If something is wrong, say so in the chat.
- **Add a note.** `+ 新增约束` opens a small form. Choose the type (`约束` a rule, `进展` progress, `决策` a decision, `推理` a reason), write the note and press
  `保存记录`. The assistant reads it when the next window starts. If it has to know right away, write it in the chat as well.
- **Tidy up.** A single note can be marked as done (`完成`), opened again (`重开`) or deleted (`删除`).

### Standing requirements

Some rules must hold until the end of the task, for example "never change the folder `vendor`" or "run the tests before every commit". The assistant
collects them under `硬性约束（跨换窗永驻）`. They are carried word for word into every new window, up to 3,000 bytes per task.

The assistant decides what belongs there. To be sure, say it: "Add this to your standing requirements." For one short rule that must hold in the whole
session there is also the [task constraint](features.md#task-constraint).

## Pins

A pinned message is part of every new window. Open the menu of the message and choose `钉住`; `取消钉住` removes the pin. The tab `账本` lists all pins under
`已钉住`.

Pin what must not get lost, such as a specification or a list of rules, but not everything: pins take up space in every window. A very long message is
carried as an excerpt, together with the number under which the assistant finds the full text.

## Looking things up

A new window deletes nothing. All messages and tool results stay in the database until you delete the session. The assistant can search them and read every
one again. A question like "What did we agree on for the date format?" works after many windows, too.

## Images

Images and screenshots stay in view until the window changes. After that:

- **API providers and ChatGPT**: an image is replaced by one line of text once it is three turns old. Images in pinned messages stay. The setting
  `历史图片跨窗留存轮数` (`image_ttl_turns`) changes the number of turns.
- **Claude**: a new window starts with text. The assistant can open its earlier screenshots again. If it still needs an image from you, attach it again.

## Project instructions

Many projects keep rules for assistants in a file such as `CLAUDE.md` or `AGENTS.md`. Whether the assistant knows them depends on the channel:

- **Claude with a subscription** reads the `CLAUDE.md` of the project by itself.
- **On all other channels**, and on Claude with an API key, Minar does not read such files. Say it in your first message:

  ```text
  Read AGENTS.md first and add its rules to your standing requirements.
  ```

## Cache keepalive

Providers store the text a model has just read. If the same text comes again soon, it costs only a fraction of the normal price. This is the prompt cache.
It expires when nothing is sent for a while: after one hour on Claude and ChatGPT, after five minutes with most API providers.

While a session is idle, Minar can send a tiny request shortly before the cache expires. Your next message is then still cheap. The request is not part of
the conversation. It is a real request, though: it costs a cached read of the whole context.

You find the settings under `提示缓存保活`:

| Setting | Default | Meaning |
|---|---|---|
| `开启空闲保活` | on | Turns the function on or off |
| `主会话次数上限` | 1 | How often in a row an idle session is kept alive. 0 means never. While its background jobs run there is no limit |
| `每个子代理次数上限` | 1 | The same for each subagent |
| `全局保活间隔` | automatic | Time between two requests, at least 30 seconds: `5m`, `1h` or a number of seconds |
| `供应商 / 模型 TTL、间隔与次数覆盖（JSON）` | none | Other values for single providers and models, see below |

Minar sends nothing when

- a turn is running, because its requests keep the cache alive
- less than 1,024 tokens are cached
- three requests in a row failed or found no cache
- 90 % of a subscription limit is used
- the cache has already expired. The next message builds it again.

A session that waits for a subscription limit to reset is kept alive until it continues, even if that takes more requests than the maximum.

AGY and the interactive Claude CLI have no cache keepalive.

### Values for single providers and models

The quickest way is `共享模型池` in the settings: every provider and every model there has three small fields for how long its cache lives, the time between two
requests, and how often in a row. Point at a field to see what it does.

The JSON field holds the same values, plus those of models that are not in the pool. Use the IDs of the provider and the model; an entry for a model wins
over one for its provider.

| Field | Value |
|---|---|
| `providers`, `models` | How long the cache lives, in seconds: 31 to 604800, or 0 for no keepalive. Claude and Anthropic only know 300 and 3600 |
| `provider_keepalive_intervals`, `model_keepalive_intervals` | Seconds between two requests: at least 30, and less than the cache lives |
| `provider_max_idle_keepalives`, `model_max_idle_keepalives` | How often in a row, 0 to 10000 |

An example: five minutes for one provider, and one hour with up to three requests for one model.

```json
{
  "providers": { "anthropic": 300 },
  "models": { "chatgpt": { "gpt-5.6-sol": 3600 } },
  "model_max_idle_keepalives": { "chatgpt": { "gpt-5.6-sol": 3 } }
}
```

Three more values can only be changed on the [command line](cli.md#harness-cache-keepalive): `min_prefix_tokens` (1024), `max_consecutive_failures` (3) and
`max_rate_limit_percent` (90).
