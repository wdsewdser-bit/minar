[简体中文](../zh-CN/development/benchmarks-tools.md)

# Benchmark tools

This page describes the scripts in `scripts/bench`. They help to find out whether a change makes Minar better or cheaper, and not only luckier. The results
we measured with them are in [Benchmarks](../benchmarks/README.md).

The scripts need Node.js 24 and no packages. Except for [Long runs](#long-runs), they start no model, need no account and no network, and read only the
files you name. Run them from the root of the repository.

| Topic | In short |
|---|---|
| [Comparing two runs](#comparing-two-runs) | Records what a run consisted of and refuses unfair comparisons |
| [Two channels, one task](#two-channels-one-task) | From how many tasks on does the other channel cost less? |
| [The price of the cache](#the-price-of-the-cache) | Three formulas |
| [Text of a handoff](#text-of-a-handoff) | How much text a new window receives, in six fixed cases |
| [Long runs](#long-runs) | Starts tasks that take hours, one after the other |

## Comparing two runs

`eval-manifest.mjs` writes down what a run consisted of: the task, the program, the model, the settings and the prices. This record is called a manifest.
Later the script compares two manifests. It refuses if they differ in more than the one thing you wanted to measure.

It is made for runs in which every task has its own Minar with one session and no subagents.

1. Describe the run in a file, for example `base.json`. The values below are examples:

   ```json
   {
     "task_id": "my-task",
     "image_digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
     "backend": "claude-bridge",
     "provider": "claude-bridge",
     "model": "claude-sonnet-example",
     "effort": "high",
     "context_window": 256000,
     "cache_ttl_secs": 300,
     "cache_start": "cold",
     "auth": "apikey",
     "stage_commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
     "features": { "receipt_facts": false },
     "usd_per_million": {
       "input_uncached": 3,
       "cache_read": 0.3,
       "cache_write_5m": 3.75,
       "cache_write_1h": 6,
       "output_total": 15
     }
   }
   ```

2. Before the run, save the plan. The task is a folder in the format of [Harbor](https://github.com/harbor-framework/harbor):

   ```sh
   node scripts/bench/eval-manifest.mjs plan --spec base.json --task path/to/task --binary path/to/harness > base-plan.json
   ```

3. After the run, read what really happened from the database of this Minar:

   ```sh
   node scripts/bench/eval-manifest.mjs actual --plan base-plan.json --spec base.json --task path/to/task --binary path/to/harness --db path/to/harness.sqlite --session ses_example > base-actual.json
   ```

4. Do the same for the other run, and compare. `--change` names the one difference: `stage` for another build, or `feature:<name>` for a feature switch.

   ```sh
   node scripts/bench/eval-manifest.mjs compare --base base-actual.json --candidate new-actual.json --change feature:receipt_facts
   ```

The exit code is 0 for a fair comparison, 2 if the runs cannot be compared, and 1 if an argument or a file is wrong. With 2, `issues` lists the reasons,
and no costs are shown.

One pair proves little. `repeat` takes at least three pairs and prints the median and the range:

```sh
node scripts/bench/eval-manifest.mjs repeat --change feature:receipt_facts --base a1.json --candidate b1.json --base a2.json --candidate b2.json --base a3.json --candidate b3.json
```

It accepts only complete runs that did not overlap and used the same account. It takes this from the record of the [launcher](#long-runs), which you pass
to `actual` with `--launch path/to/finished.json`.

### What the manifest proves

| Read from files | Only what you wrote in the description |
|---|---|
| Hashes of the task, its tests and the program | Container image and commit |
| Channel, model, tokens and retries of the main model, from the database | Context limit, cache lifetime, cold or warm start |
| Feature switches at the time of reading | How the account was signed in |

The costs are the tokens multiplied by the prices in your description. They are not a bill. If a number is missing or only estimated, the cost is `null`
and never zero. The output contains no messages, no local paths and no session ids. Keep the database and the description private anyway.

### Rules for a fair test

- Fix everything except the one thing you test, before the first run.
- Do at least three runs of each side and alternate them: A B, B A, A B.
- Keep failed runs in the statistics. Look at the quality first and at the cost second.
- Do not change prompts to fit one task. Check the result with a second task that you did not use while working on the change.

## Two channels, one task

`route-break-even-cli.mjs` answers a question like this one: "The other channel is cheaper per task, but its cache is cold. When does changing pay off?" It
only calculates. It knows no prices and changes no settings.

Copy `scripts/bench/route-break-even.example.json`, enter your numbers and run:

```sh
node scripts/bench/route-break-even-cli.mjs my-worksheet.json
```

With `-` instead of a file name, the script reads from the standard input.

| Field | Enter |
|---|---|
| `workload` | The time to look at in hours, and how many finished tasks you expect per hour. Count tasks, not requests |
| `effective_route` | The channel, model and level that really send the requests. `null` if you do not know |
| `billing` | `direct_api_usd` with prices per million tokens, or `subscription_weighted` with a unit of your own. Only the same unit can be compared |
| `event_costs` | The cost of a cold start, a finished task, a refresh of the cache, a failed attempt and a repeated task. Either one number, or tokens per category |
| `frequencies` | How often refreshes, failed attempts and repeated tasks happen |
| `sensitivity` | Optional: the same calculation with other frequencies |

`null` means "unknown" and makes the result unknown. `0` means that there really is no cost. The calculation is:

```text
cost per hour  = tasks per hour × (finished task + failed attempts × cost of one + repeated tasks × cost of one) + refreshes per hour × cost of one
cost in total  = cold start + hours × cost per hour
```

In the example, channel B starts 3 units higher and saves 0.6 units per hour. It costs less after 5 hours, or 20 tasks. The result assumes that all rates
stay the same. If they change, calculate again.

## The price of the cache

These formulas help to judge changes to the prompt. The prices are per million tokens: U for normal input, R for reading from the cache, W for writing to
it.

**One request:**

```text
cost = (normal input × U + cache read × R + cache write × W + output × output price) / 1,000,000
```

Use the prices of the channel that really sent the request, and the right W: it is higher if the cache lives longer. Do not count reasoning tokens a second
time; they are part of the output.

**Moving a fixed text into the cache.** A text of P tokens is sent N times. Outside the cache it costs `P × N × U`. Inside the cache, if a share h of the
later requests finds it there:

```text
cost = P × (W + (N − 1) × (h × R + (1 − h) × W))
```

The cache is cheaper if

```text
h > N / (N − 1) × (W − U) / (W − R)
```

With U = 1, R = 0.05 and W = 1.25, more than 41.67 % of the later requests must find the text in the cache for two requests, and more than 23.44 % for
nine. With W = 2.5, two requests can never be cheaper.

**Changing the channel.** Channel A has a warm cache and costs $0.08 per request. Channel B is cheaper but cold: $0.60 for the first request and $0.05 for
each later one. These prices are made up.

| Requests | A | B |
|---|---|---|
| 8 | $0.64 | $0.95 |
| 19 | $1.52 | $1.50 |
| 20 | $1.60 | $1.55 |

From 19 requests on, B costs less. But if B fails and A has to repeat the task, both have to be paid. At 20 requests, B must succeed in more than 96.875 %
of the cases to be worth it.

A subscription has no price per token. Compare the used share of its limit instead, measured with the same account.

## Text of a handoff

`continuation-eval.mjs` plays six situations in which a [new window](window-design.md) could start, and measures the text that Claude would receive. It
uses the real Claude bridge, but the server, the Claude program and all answers are replaced by fixed ones.

```sh
node scripts/bench/continuation-eval.mjs
```

Every situation is played three times: with the request of the user only (always 72 bytes), with the normal handoff text, and with one change to it. The
change is a `progress_seq` in the ledger, or staying in the old window. The numbers are bytes of text without the fixed instructions:

| Situation | Normal | With the change | What to see |
|---|---|---|---|
| A note was refused just before the limit | 1483 | 1533 | Both contain the last checked result once, and nothing of the refused note |
| The checked result is older than the last eight tool calls | 1717 | 1821 | 104 bytes more, but the result is there |
| Only a short report is missing | 1483 | none | Staying in the old window needs no text |
| The same, but at the limit | 1483 | 1483 | Both change the window |
| A file changed after the check | 1737 | 1754 | The outdated result is not repeated |
| The project changed, the file did not | 1717 | 1821 | The old text stays as it is, but it no longer counts as proof |

This shows that the text arrives and what is in it. It does not show how well a model continues with it. For that, compare real runs as described above.

## Long runs

The long tasks in [Benchmarks](../benchmarks/README.md) ran on Linux, or on Windows in WSL, in containers that
[Harbor](https://github.com/harbor-framework/harbor) starts. `scripts/bench/longtask/launch_tl_mainminar.sh` puts such runs into a queue, so that two of
them never use one account at the same time. **These runs send requests to a model and cost money or quota.**

The tasks themselves and the start scripts for other assistants are not part of this repository. The launcher is useful as a pattern, or if you have your
own tasks in the same format.

This shows the plan and starts nothing:

```sh
TLG_DRY_RUN=1 TLG=minar bash scripts/bench/longtask/launch_tl_mainminar.sh preview v6s
```

For each run, the launcher writes `launch.json` and `finished.json`: model, level, context limit, hash of the program, time, exit code and score. A run
without a score counts as failed, even if its exit code is 0. A run needs a name of its own; the launcher never overwrites an older one.

| Variable | Meaning |
|---|---|
| `TLG` | Which assistants to run, for example `cc minar` |
| `MINAR_BENCH_HOME` | Folder with the tasks and results. By default your home folder |
| `MINAR_AUTH` | `oauth` (subscription) or `apikey` |
| `MINAR_AUTH_FILE` | File with the token or key. It must belong to root and be readable for nobody else |
| `TLG_ACCOUNT_SLOT` | A code such as `slot_01` for the account. Never the name of the account |
| `TLG_QUOTA_PCT`, `MINAR_STAGE_COMMIT`, `MINAR_CACHE_TTL_SECS` | Notes for the record: rest of the quota, commit, cache lifetime |
| `MINAR_EVAL_SPEC` | The description from [Comparing two runs](#comparing-two-runs). The launcher then writes the plan itself and stops if something does not match |

The token is mounted read-only into the container. Use only containers you trust: the program inside can read it.
