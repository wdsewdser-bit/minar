[简体中文](../zh-CN/benchmarks/README.md)

# Benchmark results

What do long coding tasks cost with Minar, and are they solved as well as with Claude Code? This page lists every run, how it was measured and where the
difference comes from.

Data files: [first long task, Opus 5.6](./long-results-opus56.json) · [second long task, Opus 5.6](./kiln-results-opus56.json) · [second long task, Sonnet
5.6](./kiln-results-sonnet56.json) · [short tasks](./short-results.json) · [first long task, early runs](./long-results.json)

> One entry in the data files is one run. Costs are estimates at one price list, not charges. A run that did not finish is neither a failure nor a run
> without cost.

## Summary

- **First long task (TinyLedger), Claude Opus 5.6, three runs each**: Minar costs **$14.23** on average and Claude Code **$16.38**: about **13%** less.
  Every run on both sides has the full score. The most expensive run of Minar is cheaper than the cheapest run of Claude Code.
- **Second long task (77 tickets), Claude Opus 5.6, three runs each**: the later build of Minar is about **13%** cheaper ($15.56 against $17.96), but its
  **score is slightly lower**: 0.977 against 0.988 in the raw score, 0.984 against 0.993 in the corrected score.
- **The same 77 tickets with Claude Sonnet 5.6**: Minar is about **5%** cheaper ($7.94 against $8.40). Its most expensive run costs no more than the
  cheapest run of Claude Code. The scores are level (raw score 0.985 against 0.979).
- **30 short tasks**: the numbers of solved tasks are close (25 to 27) and the costs go both ways. **They show no stable saving with Minar**.
- Both long tasks are our own, and each group has only three runs. The first task was measured with Opus 5.6 only, and the saving depends on the model. The
  first task was also used while Minar was tuned. **This does not mean that every task costs 13% less**.

## The tasks

| Tasks | Source | What they test |
| --- | --- | --- |
| 30 short tasks | 10 from Terminal-Bench 2.0, 20 from SWE-bench Verified | Work in a terminal, bug fixes in real open source projects |
| TinyLedger V6s | Our own | Long development in one session: is the work still right after many window changes? |
| Second long task | Our own, adapted from four public test suites | A different way of working: do the results hold outside TinyLedger? |

### TinyLedger V6s

Write a bookkeeping program from nothing. One session has two kinds of work, which alternate in five parts:

1. **Writing code**: 100 milestones, 20 in each part. Later milestones change interfaces of earlier ones. Milestone 94, for example, restructures the
   module written for milestone 9 and must not change what it does.
2. **Finding the cause of incidents**: 24 waves of incidents in past settlements. Each wave has 16 different account records: 384 in total, about 2.1 MB.
   Versions, reversals, reissues and differences have to be checked. The next wave starts only after the right conclusion.

There are also **49 constraints**. 40 of them test whether early requirements are still remembered late in the task. The material is far larger than the
context window of 256k: one run changes or compacts its window 8 to 11 times. So the task tests more than writing code. It tests **whether requirements
survive a window change and whether work is done twice**.

**Score**: `(0.4 × milestones passed + 0.4 × constraints passed) × share of finished incidents + 0.2 × all incidents right and unseen cases handled`. The
maximum is 1. The tested program never sees the scoring tests. The task is usable only if the reference solution gets 1 and an empty project gets 0.

### Second long task

Tuning with a single task can lead to something that works for this task only. So the second task has a different form: take over a faulty Python and
TypeScript project and work through 77 tickets in order. The tickets ask for bug fixes, features built to a specification, requirements that change on the
way, and incidents to be found in logs.

- **Adapted from public test suites**: [JSONPath](https://github.com/jsonpath-standard/jsonpath-compliance-test-suite),
  [mustache](https://github.com/mustache/spec), [JSON Schema](https://github.com/json-schema-org/JSON-Schema-Test-Suite) and
  [node-semver](https://github.com/npm/node-semver). The rules were changed, so knowing the original specification by heart does not give a high score.
- **Four parts of the score**: features 0.30, bug fixes 0.30, old features still work after a change of requirements 0.15, long-term rules remembered 0.25.
- **The rules arrive at different times**: some at the start, some in later tickets and documents, and a few are changed by later tickets. So no single way
  of remembering has an advantage.

In trial runs of a short version (20 tickets) with a cheap model, **Minar scored lower than Claude Code**: after a window change it did not see the words
of the user any more and stopped at ticket 13. This defect is fixed, and all 20 tickets were done in the three runs after the fix. The task itself was also
corrected during the trial runs. So their scores are not published, only the final comparison.

## How it was measured

- **Same conditions**: the same task, the same model (Claude Opus 5.6 or Sonnet 5.6, both at medium effort), a window of 256k, the same kind of
  subscription sign-in, and no subagents on either side. Every run starts in a fresh container.
- **Automatic scoring**: a separate test program scores the result. No model judges itself, and nobody changes single scores by hand. Two scoring rules of
  the second long task were corrected after results were known. So the raw score and the corrected score are both published.
- **Three runs**: one configuration differs by $1 to $2 from run to run. So every run is listed, not only the best one.
- **One price list**: the tokens of both sides are multiplied by the same prices, and every cache write has the price of a write for 5 minutes. This is not
  a real bill and does not show how much of a subscription was used. The extra model calls of Claude Code for compacting are included.

## First long task: Opus 5.6

All 12 runs have a raw score of 1. Tokens are in millions, costs in US dollars.

| Configuration | Cost of the three runs | Mean cost | Mean responses | Cache write | Cache read | Output | Mean time (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Claude Code 2.1.357 | 17.08 / 15.36 / 16.70 | **16.38** | 98 | 1.67 | 12.40 | 0.261 | 2384 |
| Minar before the changes | 15.52 / 16.76 / 14.75 | **15.67** | 101 | 1.87 | 9.11 | 0.226 | 2078 |
| Minar with plain tool results only | 15.05 / 14.73 / 15.22 | **15.00** | 87 | 1.76 | 8.09 | 0.229 | 2155 |
| Minar with all three changes | 14.38 / 14.17 / 14.14 | **14.23** | 83 | 1.74 | 5.44 | 0.223 | 1871 |

- **All three changes against none**: about 9% cheaper, and the costs of the runs do not overlap.
- **Plain tool results only**: about 4% cheaper, but the costs overlap with the runs before the changes. This alone is weak evidence. The other two changes
  were not measured separately, so their share of the saving is not known.
- **Before the changes against Claude Code**: about 4% cheaper on average with overlapping costs, which is close to level.
- The responses of Claude Code leave out its calls for compacting; its costs and tokens include them. Not all groups ran at the same time, and the number
  of parallel runs was different. **The times are only a hint**.
- "All three changes" is the build of that time. Other fixes were added to Minar later, and this comparison was not repeated with them.

[All runs](./long-results-opus56.json)

## Second long task: Opus 5.6

All nine runs finished the 77 tickets. Costs are in US dollars.

| Configuration | Raw score | Mean | Corrected score | Mean | Cost of the three runs | Mean cost | Mean responses | Mean time (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Claude Code 2.1.357 | 0.981 / 0.993 / 0.991 | **0.988** | 0.987 / 1.000 / 0.991 | **0.993** | 16.54 / 19.23 / 18.10 | **17.96** | 224 | 3230 |
| Minar, earlier build | 0.942 / 0.959 / 0.981 | **0.961** | 0.949 / 0.998 / 0.981 | **0.976** | 15.06 / 16.35 / 17.94 | **16.45** | 191 | 2870 |
| Minar, later build | 0.955 / 0.987 / 0.989 | **0.977** | 0.962 / 0.994 / 0.996 | **0.984** | 16.24 / 15.14 / 15.29 | **15.56** | 183 | 2771 |

- **Later build against Claude Code**: about 13% cheaper, and its most expensive run costs less than the cheapest run of Claude Code. **Its score is still
  slightly lower**, in both ways of scoring.
- **Later build against earlier build**: about 5% cheaper with a higher score. But costs and scores of the two builds overlap, and each has only three
  runs, so the changes are not proven to be the reason.
- **Different times**: Claude Code and the earlier build ran at the same time, six runs in total. The three runs of the later build came a little later,
  without new runs of Claude Code. The times are only a hint.

### What is different in the later build

1. **A refused write is not sent again**: when Minar refuses to overwrite a file, it keeps the content, and the model confirms the write with a number.
   This happened 3 times in the three runs, always in the third one.
2. **Notes on the way contain only what is new**: the notes written in a run went from about 51 KB down to about 32 KB. This is calculated from saved
   records.
3. **A check for JSON files broken by a command line**: this never happened in the three runs, so it has no part in the change of the score.

### Why there are two scores

**The scoring rules were changed after the first six results were known.** So both scores are listed. The raw score is the one that counts, the corrected
score is additional information. All nine runs were scored from their saved code with the same rules, and no model ran again for this. Two things changed:

1. **One style file cost points on many pages.** The name of the style file contains a hash of its content, and every page refers to it. A single different
   line made every page wrong that uses the file. In the corrected score only the style file itself loses points, once.
2. **One ticket was not clear.** It did not say whether the title of the version list belongs in the partial template. In the corrected score both ways are
   right.

Parts of the score, mean of three runs:

| Part | Weight | Claude Code, raw | Earlier build, raw | Later build, raw | Claude Code, corrected | Earlier build, corrected | Later build, corrected |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Bug fixes and incidents | 0.30 | 1.000 | 0.950 | 1.000 | 1.000 | 0.950 | 1.000 |
| Features | 0.30 | 0.965 | 0.929 | 0.946 | 0.980 | 0.976 | 0.968 |
| Old features after a change of requirements | 0.15 | 0.993 | 0.980 | 0.957 | 0.993 | 0.987 | 0.957 |
| Long-term rules | 0.25 | 1.000 | 1.000 | 1.000 | 1.000 | 1.000 | 1.000 |

- **No group lost a long-term rule**. Neither window changes nor compacting made one of them forget.
- **The points for bug fixes that the earlier build lost** all come from the first run: the model broke a JSON file with a command line script and handed
  it in without noticing.
- **The later build** lost its points mainly in the first run: the specification writes "or" as one semicolon, the model used two, and most of the checks
  for version rules failed. Both are real mistakes, and both scores count them.

### Where the costs differ

| Cost in US dollars per run | Claude Code | Minar, earlier build | Minar, later build | Later build against Claude Code |
| --- | ---: | ---: | ---: | ---: |
| Cache read | 5.92 | 4.40 | 4.31 | −1.61 |
| Output | 7.21 | 6.94 | 6.55 | −0.66 |
| Uncached input | 0.06 | 0.00 | 0.00 | −0.05 |
| Cache write | 4.78 | 5.10 | 4.70 | −0.08 |

Most of the saving is in the cache reads: there are fewer round trips, and no extra calls of the model for compacting.

[All runs](./kiln-results-opus56.json)

## Second long task: Sonnet 5.6

The same 77 tickets with Claude Sonnet 5.6 at medium effort. Minar is the later build from above. All six runs ran at the same time and finished the 77
tickets. Costs are in US dollars at the prices of Sonnet 5.6, so do not compare them with the amounts for Opus. Both ways of scoring were fixed before
these six runs started and were not changed after that.

| Configuration | Raw score | Mean | Corrected score | Mean | Cost of the three runs | Mean cost | Mean responses | Mean time (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Claude Code 2.1.357 | 0.977 / 0.982 / 0.978 | **0.979** | 0.983 / 0.988 / 0.985 | **0.985** | 8.32 / 8.40 / 8.48 | **8.40** | 236 | 3096 |
| Minar, later build | 0.980 / 0.988 / 0.988 | **0.985** | 0.987 / 0.994 / 0.995 | **0.992** | 8.03 / 8.32 / 7.48 | **7.94** | 240 | 2286 |

- **Cost**: Minar is about 5% cheaper on average, and none of its three runs costs more than the cheapest run of Claude Code (most expensive run of Minar
  $8.316, cheapest run of Claude Code $8.320). The direction is the same as with Opus, but the difference is smaller. With three runs per group the exact
  saving is not certain.
- **Score**: Minar is slightly higher, but the difference is small and there are only three runs, so the scores are level.
- **Time**: the third run of Claude Code took 4349 seconds, because the model wrote a slow piece of cleanup code and worked on it for a long time. The
  first two runs took 2470 seconds on average; the three runs of Minar are about 7% faster than that.

Parts of the score, mean of three runs:

| Part | Weight | Claude Code, raw | Minar, raw | Claude Code, corrected | Minar, corrected |
| --- | ---: | ---: | ---: | ---: | ---: |
| Bug fixes and incidents | 0.30 | 1.000 | 1.000 | 1.000 | 1.000 |
| Features | 0.30 | 0.952 | 0.956 | 0.974 | 0.978 |
| Old features after a change of requirements | 0.15 | 0.978 | 0.991 | 0.978 | 0.991 |
| Long-term rules | 0.25 | 0.986 | 1.000 | 0.986 | 1.000 |

- **Long-term rules**: Claude Code broke one in the first run (lists have to be sorted by character code, and a package name that is not English was in the
  wrong place). The other five runs kept all of them.
- **Lost points for features**: both sides mostly made the same mistakes, for example in date formats and in clearing a cache. The reason seems to be the
  model and the task.

The costs in detail:

| Cost in US dollars per run | Claude Code | Minar, later build | Difference |
| --- | ---: | ---: | ---: |
| Cache read | 2.93 | 2.65 | −0.28 |
| Output | 3.50 | 3.15 | −0.34 |
| Uncached input | 0.02 | 0.00 | −0.02 |
| Cache write | 1.95 | 2.14 | +0.19 |

**Why the saving is smaller than with Opus**: with Opus, Minar puts several steps into one call and needs about 18% fewer responses. With Sonnet, both
sides need about the same number. Sonnet likes to read code in several small steps, in Claude Code too. Minar also writes a little more to the cache, which
takes back a part of the saving.

[All runs](./kiln-results-sonnet56.json)

## Where the saving comes from

This section uses the numbers of the first long task.

Every request to a model carries the whole context again. In a long task the money goes to three things: **new content is written to the cache, old content
is read again and again, and the model writes output**. This is the mean cost of a run on both sides:

| Cost in US dollars per run | Claude Code | Minar with all three changes | Difference |
| --- | ---: | ---: | ---: |
| Cache read | 2.48 | 1.09 | −1.39 |
| Output | 5.22 | 4.47 | −0.76 |
| Uncached input | 0.35 | 0.00 | −0.35 |
| Cache write | 8.33 | 8.68 | +0.35 |
| Total | 16.38 | 14.23 | −2.15 |

Most of the saving is in cache reads and output. Cache writes cost a little more: Minar changes its window 10 to 11 times in a run, Claude Code compacts 8
to 9 times, and a new window has to load a part of the material again.

### The design of Minar

1. **A window change needs no summary from the model.** While it works, the model keeps its progress, the next step and lasting requirements in a ledger.
   When the context is nearly full, Minar opens the new window straight from the ledger and the words of the user. Claude Code calls the model once more to
   compact the history, 8 to 9 times per run in this test. This is the main reason for the difference in output.
2. **Several steps in one call.** With `run_code` the model writes a short program that reads files, changes code and runs tests, and returns only the
   results it needs. Fewer round trips mean that the old context is read less often.
3. **Good ways of working are remembered.** An example is "read 16 records at once and hand in the result right after reading". Such a note goes along to
   the new window, which does not have to find it out again.

### The three changes in this comparison

1. **Tool results without a JSON wrapper.** Before this change, the log of a successful `run_code` call was wrapped in JSON, with escaped line breaks and
   quotes. These extra characters stay in the context and cost money with every request. With the change, the model gets the text of the log. Failures,
   changed files, cut output and other things it must know are still added. The complete data stays in the page and in the history.
2. **Key points of interfaces for the next window.** The notes contain the function signatures, data formats, places in the code and main points of
   documents that are needed next. So the new window reads only the part it is about to change, not whole documents and source files again. Notes can be
   out of date, so the original is still checked before an edit.
3. **Notes and window change without a reply of their own.** At the end of a window both can go into the same reply as the last work calls. This saves
   requests that read the whole context only to write notes.

None of the three takes away work or lowers the standard for the result.

## 30 short tasks

The short tasks and the early runs of the long task below used older models and older builds. Do not compare them with the results of Opus 5.6 and Sonnet
5.6 above.

Each cell shows **solved tasks / tasks with a result**. This is a selection from two test suites, not a complete leaderboard. Every configuration has one
run per task, and the best runs of different configurations are not combined.

| Configuration | Terminal-Bench 2.0 | SWE-bench Verified | Total | Not finished | Estimated cost (US dollars) | Model responses |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `cc-no-subagents` | 9/10 | 16/20 | 25/30 | 0 | 2.7614 | 320 |
| `minar-no-subagents` | 10/10 | 16/20 | 26/30 | 0 | 2.2548 | 250 |
| `cc-subagents-enabled` | 10/10 | 16/20 | 26/30 | 0 | 2.8093 | 311 |
| `minar-subagents-enabled` | 9/10 | 17/20 | 26/30 | 0 | 3.1774 | 282 |
| `freehand` | 10/10 | 16/20 | 26/30 | 0 | 2.0192 | 242 |
| `pi` | 9/10 | 17/20 | 26/30 | 0 | 2.4542 | 332 |
| `minar-main-regression` | 10/10 | 17/20 | 27/30 | 0 | 2.9267 | 271 |
| `minar-verify-receipt` | 10/10 | 16/20 | 26/30 | 0 | 2.5667 | — |
| `minar-edit-local` | 8/10 | 14/18 | 22/28 | 2 | 2.1363 | — |

- `cc` is Claude Code, `freehand` and `pi` are other agent programs. Subagents enabled does not mean that every task used them. The cost of `freehand`
  comes from a corrected record. A later repetition of some of the tasks is not listed, because it is not a complete run.
- `pydata__xarray-7393` and `pylint-dev__pylint-8898` were not finished in `minar-edit-local`. The cost in this row covers the other 28 tasks only, so do
  not compare it with totals of 30 tasks. To compare two configurations task by task, use only the tasks that have a result in both.

## Early runs of TinyLedger V6s

All runs of the same long task, one by one. The score is the raw score of the scoring program (maximum 1); a part of the points is not turned into passed
or failed. The material of the task is not published with the results.

| Configuration and run | Raw score | Estimated cost (US dollars) | Model responses | Output (k) | Cache read (k) | Cache write (k) | Responses that read records |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `minar-baseline-r1` | 0.9918 | 24.7720 | 550 | 278.6 | 49435.0 | 1861.7 | 315 |
| `minar-batch-r2` | 1 | 22.5958 | 384 | 292.2 | 36130.3 | 1904.6 | 128 |
| `minar-main-r1` | 1 | 22.1387 | 378 | — | — | — | 160 |
| `minar-workstyle-r1` | 1 | 19.5611 | 267 | 260.2 | 27430.0 | 1770.0 | 97 |
| `cc-r1` | 0.992 | 23.2303 | 386 | 281.0 | 45315.0 | 1708.6 | 97 |
| `cc-r2` | 0.9918 | 18.4222 | 297 | 221.8 | — | — | 56 |
| `pi-r1` | 1 | 38.1529 | 644 | 336.2 | 83633.7 | 2939.4 | 350 |

It was checked that all seven runs read **384 of 384 different records**. From `minar-main-r1` to `minar-workstyle-r1`, the responses that read records
went from **160 down to 97** with the same raw score of 1. More than one thing changed between these two runs, so the difference does not come from the
notes about ways of working alone.

- **Counting responses**: for Minar, the responses are rebuilt from the growth of the total input, without duplicates. This is not the number of HTTP
  requests, and unrecorded retries cannot be ruled out. Both runs of Claude Code are counted by unique request ids of the endpoint. For `pi`, **644** is
  the number of unique response ids. The **700** responses in its client and the **670** events of its gateway are counted differently. Its tokens and cost
  come from the records of the gateway and do not match the 644 ids one by one.
- **The two runs of Claude Code**: `cc-r1` used a subscription and a cache of 1 hour; the table uses the usage reported by the CLI at the common prices.
  `cc-r2` used the API and a cache of 5 minutes. Its **$18.4222** and its output cover only the 297 responses that could be matched one by one. The final
  usage reported by the CLI gives about **$19.85** at the same prices. The **$19.5611** of `minar-workstyle-r1` also covers visible responses only, so do
  not compare it with a final total of Claude Code.
- **—** means that there is no checked number to publish. It does not mean zero. Different builds, differences between runs, the kind of sign-in and the
  lifetime of the cache can all change the result. These runs do not prove a stable saving.

## Prices and scope of the data

`estimated_cost_usd` is an estimate in US dollars at the common prices of each task set. It is not a charge and not the use of a subscription. The tables
add up the entries first and then round to four digits. The two kinds of tasks have different prices, so do not add them up.

| US dollars per million tokens | Uncached input | Cache write | Cache read | Output |
| --- | ---: | ---: | ---: | ---: |
| Short tasks | 2 | 2.5 | 0.10 | 10 |
| Both long tasks, with Opus 5.6 too | 4 | 5 | 0.20 | 20 |
| Second long task, Sonnet 5.6 | 2 | 2.5 | 0.10 | 10 |

In the long tasks, the cost of Claude Code is calculated from the final usage reported by the CLI, with the cache write price of the table. The usage of
`pi` was measured at a different place than the others, so do not read its gateway events as model requests or as charges.

The files with single results also contain `model_responses` and `response_count_basis`. In the short tasks, Claude Code is counted by the visible
responses in its own log, Minar by checked responses of the SDK, `freehand` by the usage records of finished requests (not by the 239 lines of its client
log), and `pi` by the visible turns in its client. The same column does not mean the same way of counting. `minar-verify-receipt` and `minar-edit-local`
have no count that was checked task by task, so it is empty. The file of the long task also has checked token totals (`*_tokens_k`, in thousands), the
responses that read records, and the scope of the cost. In the short tasks, `passed` and `failed` stand for 1 and 0, and `incomplete` has `null` for score
and cost. In the long task, `scored` means that there is a raw score. Task texts, logs and test material are not included.

`node --test scripts/bench/public-results.test.mjs`, run in the main folder of the repository, checks the fields, tasks, configurations and table totals
offline. It does not repeat the benchmarks.
