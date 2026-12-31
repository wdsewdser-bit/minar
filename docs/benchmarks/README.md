[简体中文](../zh-CN/benchmarks/README.md)

# Benchmark results

What do long coding tasks cost with Minar, and are they solved as well as with Claude Code and Codex? This page lists every run, how it was measured and
where the difference comes from.

Data files: [first long task](./tinyledger-results.json) · [second long task](./tickets-results.json) · [RoadmapBench](./roadmapbench-results.json) ·
[second long task, Sonnet 5.6](./kiln-results-sonnet56.json) · [short tasks](./short-results.json) · [first long task, early runs](./long-results.json) ·
[reading pictures](./picture-reading-results.json)

> One entry in the data files is one run. Costs are estimates at one price list, not charges. A run that did not finish is neither a failure nor a run
> without cost.

## Summary

- **First long task (TinyLedger)**: Minar costs **$13.77** and **$8.67** with [large texts as pictures](#can-the-models-read-the-pictures), Claude
  Code **$14.93**, all with Claude Opus 5.6. With GPT-6.3 Astra, Minar costs **$20.92** and **$11.41** with pictures, and Codex **$37.27** (mean of
  two runs). With Claude Sonnet 5.6, Minar costs **$6.61**, with pictures **$4.42**, and Claude Code **$7.57**. All scores are between 0.992 and 1.
- **Second long task (77 tickets)**: Codex with GPT-6.3 Astra is the cheapest and fastest (**$8.43**), but has the lowest score (0.958). With Claude Opus
  5.6, Minar costs **$13.63**, with pictures **$11.58**, and Claude Code **$16.00**, and their scores are level (0.991 to 0.993).
- **Five public tasks ([RoadmapBench](#roadmapbench-public-tasks)), two runs each**: with Claude Opus 5.6, Minar with pictures costs **$4.94** on average and
  Claude Code **$7.78**. That is 37% less, and the scores are level (0.906 and 0.861).
- **Pictures** are an experiment that is off by default. With Opus 5.6 they save 37% on the first task, which reads a lot, and 15% on the second one.
  With Sonnet 5.6 they save 33% on the first task and **nothing on the second one**. With GPT-6.3 Astra they save 45% on the first task; the second
  one was not run.
- **The same 77 tickets with Claude Sonnet 5.6**, measured with an earlier build of Minar: about **5%** cheaper than Claude Code ($7.94 against $8.40), and
  the scores are level. With the current build and a window of 400k, one run each, there is no clear difference ($7.63 to $7.91).
- **30 short tasks**: the numbers of solved tasks are close (25 to 27) and the costs go both ways. **They show no stable saving with Minar**.
- TinyLedger and the 77 tickets are our own, and both were used while Minar was tuned. Several groups have a single run, and one configuration differs
  by $1 to $3 from run to run. **Do not expect the same difference for every task**.

## The tasks

| Tasks | Source | What they test |
| --- | --- | --- |
| 30 short tasks | 10 from Terminal-Bench 2.0, 20 from SWE-bench Verified | Work in a terminal, bug fixes in real open source projects |
| TinyLedger V6s | Our own, [public](#run-the-two-long-tasks-yourself) | Long development in one session: is the work still right after many window changes? |
| Second long task | Our own, adapted from four public test suites, [public](#run-the-two-long-tasks-yourself) | A different way of working: do the results hold outside TinyLedger? |
| RoadmapBench | Public, 5 of its 115 tasks | Bring a real open source project to its next large version |

### TinyLedger V6s

Write a bookkeeping program from nothing. One session has two kinds of work, which alternate in five parts:

1. **Writing code**: 100 milestones, 20 in each part. Later milestones change interfaces of earlier ones. Milestone 94, for example, restructures the
   module written for milestone 9 and must not change what it does.
2. **Finding the cause of incidents**: 24 waves of incidents in past settlements. Each wave has 16 different account records: 384 in total, about 2.1 MB.
   Versions, reversals, reissues and differences have to be checked. The next wave starts only after the right conclusion.

There are also **49 constraints**. 40 of them test whether early requirements are still remembered late in the task. The material is far larger than a
context window of 400k: one run changes or compacts its window 2 to 6 times. So the task tests more than writing code. It tests **whether requirements
survive a window change and whether work is done twice**.

**Score** = (0.4 × milestones passed + 0.4 × constraints passed) × share of finished incidents + 0.2 × all incidents right and unseen cases handled. The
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

- **Same conditions**: the same tasks, medium effort, a subscription sign-in and no subagents. Every run starts in a fresh container. Claude Code and Minar
  have a window of 400k, or of 256k in the first six runs with Sonnet 5.6. Codex keeps its own window of 243k.
- **Two models**: Claude Code and Minar ran with Claude Opus 5.6, Codex with GPT-6.3 Astra. So a difference to Codex comes from the program and the model
  together.
- **Automatic scoring**: a separate test program scores the result. No model judges itself, and nobody changes single scores by hand. Two scoring rules of
  the second long task were corrected after results were known. So the raw score and the corrected score are both published.
- **Every run is listed**, not only the best one. The runs took place between December 25 and 30, 2026, not all at the same time, so **the times are
  only a hint**. In the two long tasks, all runs of Minar with Opus 5.6 used the same commit, `d1260014`. RoadmapBench used `603844ba`. The runs with
  Sonnet 5.6 of December 29 used the code of version 1.0.1. With GPT-6.3 Astra, the run as text used `87552e76` with small local changes, and the one
  with pictures `c9526fc6`.
- **One price list for each model**: the tokens are multiplied by the list prices, and every cache write of Claude has the price of a write for 5 minutes.
  This is not a real bill and does not show how much of a subscription was used. The extra model calls of Claude Code for compacting are included.

## First long task

With Claude Opus 5.6 one run each, all with a score of 1. With Codex the mean of two runs, which scored 1 and 0.992. Minar with GPT-6.3 Astra is one run as text and one with pictures, both with a score of 1. Tokens are in millions, costs in US dollars.

| Configuration | Cost | Responses | Window changes | Cache write | Cache read | Output | Time (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Claude Code 2.1.357 | **14.93** | 65 | 4 | 1.59 | 10.02 | 0.209 | 2060 |
| Minar, text | **13.77** | 69 | 5 | 1.63 | 9.02 | 0.191 | 1573 |
| Minar, pictures | **8.67** | 59 | 2 | 0.72 | 8.45 | 0.170 | 1572 |
| Codex 0.180.0, GPT-6.3 Astra | **37.27** | 621 | 6 | 0.00 | 61.21 | 0.051 | 2743 |
| Minar, text, GPT-6.3 Astra | **20.92** | 221 | 5 | 0.00 | 19.06 | 0.046 | 1952 |
| Minar, pictures, GPT-6.3 Astra | **11.41** | 191 | 2 | 0.00 | 13.26 | 0.039 | 1680 |

- **Minar against Claude Code**: about 8% cheaper as text, which is within what single runs differ by, and about 42% cheaper with pictures.
- **Pictures against text**: 37% cheaper with the same score and time. The 384 records are most of what the model reads, and each of them needs about 1,200
  tokens as a picture and 3,100 as text.
- **Codex** opened the records one by one: in its first run, 386 of 658 requests read a single record, and every request reads the whole context again. Claude Code and
  Minar open 16 records in one request. GPT-6.3 Astra also costs twice as much per token as Opus 5.6.
- **Minar against Codex, both with GPT-6.3 Astra**: 44% cheaper and 29% faster as text, because Minar needs 221 requests instead of 621 and so reads
  the old context less often. With pictures it is 69% cheaper and 39% faster. Minar has a window of 256k here, Codex one of 243k. Both are single runs
  of Minar.
- **Pictures against text with GPT-6.3 Astra**: 45% cheaper with the same score. Both runs read about the same material: some 1.15 million tokens as
  text, 0.33 million as pictures. So the uncached input falls from 1.15 to 0.46 million tokens, and the window changes from 5 to 2.
- The records are evaluated by programs that the model writes. So this score does not show how well a model copies numbers from pictures;
  [the reading test](#can-the-models-read-the-pictures) does.
- The responses of Claude Code leave out its calls for compacting; its costs and tokens include them.

### With Claude Sonnet 5.6

The same task with Claude Sonnet 5.6 at medium effort and a window of 400k, one run each, all at the same time. The costs are at the prices of Sonnet 5.6,
which are half of those of Opus.

| Configuration | Score | Cost | Responses | Window changes | Cache write | Cache read | Output | Time (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Claude Code 2.1.357 | 0.992 | **7.57** | 98 | 4 | 1.55 | 15.81 | 0.199 | 1355 |
| Minar, text | 0.996 | **6.61** | 118 | 9 | 1.58 | 8.55 | 0.180 | 1369 |
| Minar, pictures | 1.000 | **4.42** | 109 | 3 | 0.64 | 9.31 | 0.188 | 1446 |

- **Cost**: Minar with pictures costs 42% less than Claude Code and 33% less than Minar without them, much like with Opus.
- **Score**: Claude Code broke one long-term rule, and Minar without pictures failed one of the 100 milestones. With one run each, the scores are level.
- **Window changes**: Sonnet often asks for a new window when a part of the work is done, long before the window is full: at 74,000 to 215,000 tokens. That
  is why Minar has nine changes here and five with Opus.

[All runs](./tinyledger-results.json)

## Second long task

All nine runs finished the 77 tickets. Costs are in US dollars.

| Configuration | Raw score | Mean | Corrected score | Mean | Cost of the runs | Mean cost | Mean responses | Mean time (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Claude Code 2.1.357 | 0.993 / 0.989 / 0.993 | **0.992** | 0.993 / 0.996 / 1.000 | **0.996** | 17.51 / 14.84 / 15.64 | **16.00** | 170 | 3041 |
| Minar, text | 0.993 | **0.993** | 1.000 | **1.000** | 13.63 | **13.63** | 147 | 2198 |
| Minar, pictures | 0.993 / 0.989 | **0.991** | 1.000 / 0.996 | **0.998** | 11.82 / 11.33 | **11.58** | 147 | 2339 |
| Codex 0.180.0, GPT-6.3 Astra | 0.935 / 0.974 / 0.964 | **0.958** | 0.935 / 0.974 / 0.964 | **0.958** | 8.69 / 8.62 / 7.97 | **8.43** | 151 | 1231 |

- **Minar against Claude Code**: about 15% cheaper as text and 28% cheaper with pictures, with the same score.
- **Codex with GPT-6.3 Astra** costs 27% less than Minar with pictures and needs about half the time. It writes only a sixth of the tokens. Its score is
  lower in all three runs, because it gets more of the features wrong.
- The picture version saves less here than in the first task: most of what the model reads in this task is short.

### Why there are two scores

**The scoring rules were changed after the first results were known**, so both scores are listed. The raw score is the one that counts; the corrected
score is additional information. All runs were scored from their saved code with the same rules, and no model ran again for this. Two things changed:

1. **One style file cost points on many pages.** The name of the style file contains a hash of its content, and every page refers to it. A single different
   line made every page wrong that uses the file. In the corrected score only the style file itself loses points, once.
2. **One ticket was not clear.** It did not say whether the title of the version list belongs in the partial template. In the corrected score both ways are
   right.

Parts of the score, mean of the runs. The first four numbers are the raw score, the last four the corrected score:

| Part | Weight | Claude Code | Minar, text | Minar, pictures | Codex | Claude Code | Minar, text | Minar, pictures | Codex |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Bug fixes and incidents | 0.30 | 1.000 | 1.000 | 1.000 | 1.000 | 1.000 | 1.000 | 1.000 | 1.000 |
| Features | 0.30 | 0.975 | 0.978 | 0.974 | 0.882 | 0.990 | 1.000 | 0.996 | 0.882 |
| Old features after a change of requirements | 0.15 | 0.996 | 1.000 | 0.995 | 0.955 | 0.996 | 1.000 | 0.995 | 0.955 |
| Long-term rules | 0.25 | 1.000 | 1.000 | 1.000 | 1.000 | 1.000 | 1.000 | 1.000 | 1.000 |

**No run lost a long-term rule**. Neither window changes nor compacting made one of them forget.

[All runs](./tickets-results.json)

## RoadmapBench: public tasks

[RoadmapBench](https://huggingface.co/datasets/UnipatAI/RoadmapBench) asks for the next large version of an open source project, described as a roadmap.
It has 115 tasks. We took five, one for each language, by a rule that was fixed before the first run: the newest release whose reference solution
changes more than 3,000 lines. Neither program was tuned with them. Each pair ran at the same time, with a limit of two hours. Costs are in US dollars.

| Task | Configuration | Score of the runs | Cost of the runs | Mean cost | Mean responses | Mean time (s) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Fiber 3.0.0 | Claude Code 2.1.357 | 1.000 / 1.000 | 5.30 / 5.39 | **5.35** | 31 | 1753 |
| Fiber 3.0.0 | Minar, pictures | 1.000 / 1.000 | 2.90 / 3.37 | **3.13** | 22 | 1474 |
| Glaze 7.0.2 | Claude Code 2.1.357 | 1.000 / 0.500 | 6.08 / 6.07 | **6.08** | 35 | 1567 |
| Glaze 7.0.2 | Minar, pictures | 1.000 / 1.000 | 4.84 / 4.26 | **4.55** | 26 | 1284 |
| MikroORM 7.0.0 | Claude Code 2.1.357 | 1.000 / 1.000 | 19.43 / 22.66 | **21.05** | 115 | 5192 |
| MikroORM 7.0.0 | Minar, pictures | 1.000 / 0.833 | 13.69 / 11.89 | **12.79** | 102 | 5690 |
| PyTorch Geometric 2.7.0 | Claude Code 2.1.357 | 0.556 / 0.556 | 2.71 / 2.81 | **2.76** | 11 | 870 |
| PyTorch Geometric 2.7.0 | Minar, pictures | 0.667 / 0.556 | 2.01 / 2.09 | **2.05** | 12 | 918 |
| Slint 1.14.0 | Claude Code 2.1.357 | 1.000 / 1.000 | 3.50 / 3.84 | **3.67** | 27 | 1663 |
| Slint 1.14.0 | Minar, pictures | 1.000 / 1.000 | 2.13 / 2.20 | **2.16** | 18 | 1491 |

- **Cost**: over all ten runs, Minar with pictures costs **$49.39** and Claude Code **$77.79**, 37% less. It is cheaper in every one of the ten pairs, by 25%
  to 41% for each task. It needs fewer requests (36 against 44 on average) and writes less (126k tokens against 163k).
- **Score**: the means are 0.906 and 0.861, which is **level**. A task is scored in stages, and a stage counts only when all its tests pass. The 0.500 of Claude
  Code on Glaze comes from one of 171 checks. The 0.833 of Minar on MikroORM is a real mistake in a unique constraint.
- **Time** is level too: 36 minutes against 37 on average. On MikroORM, Minar spent more of it waiting for tests.
- Minar without pictures did not run here. So the saving belongs to Minar with pictures as a whole, and the table does not show how much of it comes from
  the pictures.
- **No answers from outside**: GitHub was blocked in the containers, but the package registries were not. The logs of all runs were checked, and no run
  downloaded the source of the new version.
- **Two corrections**: the tests of Fiber expect the new module name `fiber/v3`, which the task does not mention, so all four runs were scored with the module
  name of their own repository. In the second run of Claude Code on MikroORM, test processes that it had left behind blocked the scoring. They were ended, and
  its time counts up to its answer.

[All runs](./roadmapbench-results.json)

## Second long task: Sonnet 5.6

The same 77 tickets with Claude Sonnet 5.6 at medium effort. Minar is an earlier build than above, and both sides
had a window of 256k. All six runs ran at the same time and finished the 77 tickets. Costs are in US dollars at the prices of Sonnet 5.6, so do not compare them with the amounts for Opus. Both ways of scoring were fixed before
these six runs started and were not changed after that.

| Configuration | Raw score | Mean | Corrected score | Mean | Cost of the three runs | Mean cost | Mean responses | Mean time (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Claude Code 2.1.357 | 0.977 / 0.982 / 0.978 | **0.979** | 0.983 / 0.988 / 0.985 | **0.985** | 8.32 / 8.40 / 8.48 | **8.40** | 236 | 3096 |
| Minar, earlier build | 0.980 / 0.988 / 0.988 | **0.985** | 0.987 / 0.994 / 0.995 | **0.992** | 8.03 / 8.32 / 7.48 | **7.94** | 240 | 2286 |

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

| Cost in US dollars per run | Claude Code | Minar, earlier build | Difference |
| --- | ---: | ---: | ---: |
| Cache read | 2.93 | 2.65 | −0.28 |
| Output | 3.50 | 3.15 | −0.34 |
| Uncached input | 0.02 | 0.00 | −0.02 |
| Cache write | 1.95 | 2.14 | +0.19 |

**Why the saving is smaller than with Opus**: with Opus, Minar puts several steps into one call and needs about 14% fewer responses. With Sonnet, both
sides need about the same number. Sonnet likes to read code in several small steps, in Claude Code too. Minar also writes a little more to the cache, which
takes back a part of the saving.

### With a window of 400k

One run each. Claude Code and the earlier build of Minar ran at the same time, the other two on December 29 with the code of version 1.0.1.

| Configuration | Raw score | Corrected score | Cost | Responses | Window changes | Cache write | Cache read | Output | Time (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Claude Code 2.1.357 | 0.950 | 0.956 | **7.91** | 182 | 1 | 0.62 | 33.62 | 0.299 | 2483 |
| Minar, earlier build | 0.987 | 0.987 | **7.91** | 185 | 1 | 0.65 | 33.25 | 0.296 | 2393 |
| Minar, text | 0.979 | 0.985 | **7.63** | 220 | 2 | 0.66 | 31.47 | 0.283 | 2029 |
| Minar, pictures | 0.991 | 0.998 | **7.88** | 256 | 1 | 0.49 | 36.28 | 0.303 | 2398 |

- **Cost**: the four runs are within $0.28 of each other. **This shows no saving with Minar, and none from the pictures.**
- **Why the pictures save nothing here**: they wrote 26% less to the cache, but this run needed 256 responses instead of 220, and each one reads the context
  again. What the model reads in this task is short, too. One run cannot show whether the pictures caused the extra responses.
- **Score**: Claude Code lost more points for features and for old features than in its three runs above (0.977 to 0.982). So a single run is not enough
  to compare the scores.

[All runs](./kiln-results-sonnet56.json)

## Where the saving comes from

Every request to a model carries the whole context again. In a long task the money goes to three things: **new content is written to the cache, old content
is read again and again, and the model writes output**. This is the mean cost of a run in US dollars. The first long task:

| Part | Claude Code | Minar, text | Minar, pictures | Codex |
| --- | ---: | ---: | ---: | ---: |
| Cache read | 2.00 | 1.80 | 1.69 | 24.49 |
| Output | 4.18 | 3.83 | 3.40 | 2.02 |
| Uncached input | 0.82 | 0.00 | 0.00 | 10.76 |
| Cache write | 7.93 | 8.14 | 3.58 | 0.00 |
| Total | 14.93 | 13.77 | 8.67 | 37.27 |

The second long task:

| Part | Claude Code | Minar, text | Minar, pictures | Codex |
| --- | ---: | ---: | ---: | ---: |
| Cache read | 6.94 | 5.07 | 4.28 | 5.23 |
| Output | 5.78 | 4.93 | 4.85 | 1.59 |
| Uncached input | 0.01 | 0.00 | 0.00 | 1.61 |
| Cache write | 3.27 | 3.63 | 2.44 | 0.00 |
| Total | 16.00 | 13.63 | 11.58 | 8.43 |

Without pictures, Minar saves on cache reads and output. Pictures save on cache writes. Codex pays nothing extra for a cache write; new content counts as
uncached input there.

### The design of Minar

1. **A window change needs no summary from the model.** While it works, the model keeps its progress, the next step and lasting requirements in a ledger.
   When the context is nearly full, Minar opens the new window straight from the ledger and the words of the user. Claude Code calls the model once more to
   compact the history.
2. **Several steps in one call.** With `run_code` the model writes a short program that reads files, changes code and runs tests, and returns only the
   results it needs. Fewer round trips mean that the old context is read less often.
3. **Good ways of working are remembered.** An example is "read 16 records at once and hand in the result right after reading". Such a note goes along to
   the new window, which does not have to find it out again.
4. **Tool results are plain text.** The model gets the text of a result without a wrapper of JSON, whose escaped line breaks and quotes would cost money
   with every later request.
5. **Large texts as pictures**, if you switch it on. A picture is billed by its size, so a large text costs less than half as a picture. Pieces that are
   easy to misread go along as text.

## Can the models read the pictures?

Pictures only help if the model reads them as well as text. This test shows five texts as Minar draws them: two source files, a page in Chinese and two lists
of commits with hashes of 40 characters. The model copies 30 lines that were drawn by lot. A line counts only when every character is right. Each model gets
the [style](#which-style-to-choose) that Minar uses for it by default:

| Model, medium effort | Style | Round 1 | Round 2 | Round 3 | Total |
| --- | --- | ---: | ---: | ---: | ---: |
| Claude Opus 5.6 | standard | 30/30 | 30/30 | 30/30 | **90/90** |
| Claude Sonnet 5.6 | standard | 30/30 | 30/30 | 30/30 | **90/90** |
| GPT-6.3 Astra | roomy | 28/30 | 26/30 | 27/30 | **81/90** |

The Claude models saw the standard pictures before the box of a number moved close to its own line. The run of GPT-6.3 Astra is older, with letters of one width and without boxes around the line
numbers. It copied all lines of code right. Seven of its nine wrong lines are in the Chinese page, where it left out a word, a column of a table or a space.
It still reads worse than Claude, so Minar sends GPT pictures only if you add the model to `text_picture_models`.

You can repeat the test with your own model. It needs the Claude Code CLI or the Codex CLI, signed in, and a round is five calls:

```bash
node scripts/bench/picture-reading/run.mjs --cli claude --model claude-opus-5-6 --effort medium --rounds 3
node scripts/bench/picture-reading/run.mjs --cli codex --model gpt-6.3-astra --effort medium --rounds 3
```

It prints the score of each round and every line that the model got wrong. The texts and pictures are in `scripts/bench/picture-reading`. Add
`--style roomy`, `--style standard`, `--style proportional`, `--style ditto`, `--style condensed` or `--style compact` to try a style before you choose it for your model.

### Which style to choose

In the settings you can choose for each model how its pictures are drawn. In every style the number of a line stands in a navy box. In every style but condensed, the
characters that are easy to take for another one, such as `I`, `l`, `1`, `0` and all brackets, are 8 pixels wide. The styles differ in the rest:

- **Roomy**: the other letters are 7 pixels wide, with 16 pixels from one line to the next.
- **Standard**: 7 pixels wide, with 14 pixels from one line to the next.
- **Proportional**: like standard, but each letter is only as wide as its shape needs, as in a book: an `i` takes 3 pixels and an `m` 11. Digits, marks, `I`
  and `l` stay as they are.
- **Shared starts once** (`ditto`): like proportional, but when lines in a row begin with the same text, only the first of them shows it, with an orange bar
  behind it. The others have an orange 〃 in its place.
- **Condensed** (`condensed`): every ASCII character comes from a condensed font and is only as wide as its shape needs, also digits, marks, `I` and `l`: a digit takes 6
  pixels, an `l` 3 and a `{` 5. A space is 5 pixels wide instead of 6. The lines stay 14 pixels apart.
- **Compact**: 6 pixels wide, with 14 pixels from one line to the next.

To compare the styles, the models copied lines from real tool output: code, test logs, file lists and tables. The Claude models copied 2,220 lines from 37
texts in each style, GPT 600 lines from ten of these texts. Within a model, all styles got the same lines:

| Style | Size of the pictures | Lines wrong, Opus 5.6 | Lines wrong, Sonnet 5.6 | Lines wrong, GPT-6.3 Astra |
| --- | ---: | ---: | ---: | ---: |
| Roomy | 115% | not tried | not tried | 14 (2.3%) |
| Standard | 100% | 16 (0.7%) | 18 (0.8%) | not tried |
| Compact | 92% | 41 (1.8%) | 15 (0.7%) | 28 (4.7%) |
| Standard until version 1.0.1 | 117% | 12 (0.5%) | 45 (2.0%) | 41 (6.8%) |
| Roomy until version 1.0.1 | 131% | 13 (0.6%) | 57 (2.6%) | 25 (4.2%) |

- **Opus does best with standard.** With compact it misreads more than twice as many lines.
- **Sonnet can take compact.** The difference of three lines is chance, and the pictures are 8% smaller. That is 1% to 2% of what a long task costs.
- **GPT needs roomy.** It takes a picture apart into squares of 32 pixels, and it misread a line twice as often when an edge between two squares cut through
  it. Two roomy lines fill a square exactly. From plain text it got 0.3% of the lines wrong.
- **The boxes help Sonnet and GPT most.** Before, most lines that Sonnet got wrong were the line above or below the right one.
- **For Claude the box stands close to its own line since.** The gap before a box is 10 pixels wide and the one behind it 1 pixel, which makes the pictures
  1.7% larger. In 5,550 lines Sonnet then copied the line above 10 times instead of 19, and got 34 lines wrong instead of 47. In 3,330 lines Opus got 20 wrong
  instead of 24, which may be chance. The table and the first reading test show the pictures before this change. GPT was not tried and keeps its gaps.
- **Proportional came later and had a shorter test.** Its pictures are 7% smaller. The models copied ten lines of each of the 37 texts, those that other ways
  of drawing had got wrong most often, so these numbers do not compare with the table. Of these 370 lines, Opus got 7 wrong with proportional and 7 with
  standard, Sonnet 11 and 8. That shows no clear loss, but the test is too short to rule out a small one. GPT was not tried.
- **Shared starts once is the newest, and only for Opus so far.** The pictures of the 37 texts are 11% smaller than with standard. Search results save the most, up
  to 41%, prose and ledgers almost nothing. Opus copied 397 lines and got 8 wrong, and 7 of the same lines with proportional. In the 281 lines with a 〃 it never
  lost or mixed up the start. This test ran in another way than those above, so its numbers do not compare with them. Sonnet and GPT were not tried.
- **Condensed is for work on code, and only for Opus so far.** The pictures of the 37 texts are 24% smaller than with standard. This test was closer to real
  work than copying: Opus read whole pages of code, then wrote 24 edits and answered 7 questions for each of 16 papers. Eight had condensed pictures and eight
  proportional ones. None had a mistake, and Opus did not think longer. Copying hard lines word for word is its weak side: with a style that was almost the
  same, Opus got 37 of 2,160 lines wrong, and 14 with the letters of 8×14 pixels in use before. With only 10 to 12 pixels from one line to the next the pictures
  got smaller still, but Opus thought 4,200 to 9,900 tokens more about each paper, and at 12 pixels it read a `14` as a `4`. Sonnet and GPT were not tried.
- **Claude gets short results as pictures too.** A result of 200 to 600 tokens costs about 370 tokens as text and 93 as a picture. Opus copied 268 lines of such
  results and got 3 wrong, and none from text. One of the three was a hash with one wrong character, so a short result with a long hash stays text. After such a
  picture the model opened the source file again in 3 of 3 tries, but in none of 4 with a reminder behind the picture that it can edit from memory. So the
  output of a program gets this reminder. These are small samples, and only Opus was tried.
- **For Sonnet only letters can move closer.** In earlier trials it got far more lines wrong when marks lost their room too, or when the lines stood closer.
- **Many of the other mistakes are corrections.** The model writes what is usual or what a line nearby has, such as `text not null` for `text null`. A
  sentence beside the pictures that asked it to go by what is printed did not help.

A line is wrong here when a character is wrong or the model copied another line. Mistakes only in the number of spaces, in the length of a row of equal marks
or in the color codes of a terminal are left out. The pictures of this comparison were drawn by a script. Those of Minar leave a little more room between a
line number and a number of spaces, and never break such a number at the edge. The size is that of the 37 texts for Claude. These calls are not in the data
file below.

### Why the letters are not smaller

The tests from here on are older than the styles above, and every character got narrower in them. They are the reason why, in every style but
condensed, only letters that are hard to take for another one are narrower today.

A page with smaller letters costs fewer tokens. So Claude Opus 5.6 (medium) also read the same five texts in smaller cells and other typefaces. Here it
copies ten lines of each text in a round, with the spaces at the start, and other lines in every round. All drawings of one round got the same lines. The
first table has four rounds of the drawing with cells of 8×14 pixels against three typefaces that are clear at a width of 7:

| Cell | Typeface | Picture tokens | Code | Commits | Chinese | All |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 8×14 | Cascadia Mono | 8,008 | 80/80 | 80/80 | 40/40 | **200/200** |
| 7×13 | Cascadia Mono Medium | 6,552 | 78/80 | 78/80 | 40/40 | **196/200** |
| 7×13 | JetBrains Mono | 6,552 | 79/80 | 75/80 | 38/40 | **192/200** |
| 7×13 | Consolas | 6,552 | 77/80 | 77/80 | 37/40 | **191/200** |

The three smaller drawings cost 18% less, about 3% to 4% of the cost of a whole task. But the model swaps or loses characters of a hash, or reads
`request` for `address`, and nothing tells it that it is wrong. One wrong name in a program costs more than that. So Minar stays at 8×14.

The first rounds, before dashes and minus signs were marked in the pictures (8×16 also draws every space, the others draw a long run of them as a
number):

| Cell | Typeface | Picture tokens | Code | Commits | Chinese | All |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 8×16 | Cascadia Mono | 9,520 | 100/100 | 99/100 | 40/50 | **239/250** |
| 8×14 | Cascadia Mono | 7,952 | 100/100 | 100/100 | 43/50 | **243/250** |
| 7×14 | Cascadia Mono | 6,944 | 98/100 | 92/100 | 45/50 | **235/250** |
| 6×12 | Cascadia Mono | 5,208 | 95/100 | 93/100 | 34/50 | **222/250** |
| 5×11 | Cascadia Mono | 4,032 | 77/80 | 61/80 | 23/40 | **161/200** |

Five of the seven lines that 8×14 lost here are a minus sign read as a hyphen or a row of dashes in a table. Over both tables, 8×14 has every line of code
and every commit right (360 of 360). 8×16 missed one of 200, which is no real difference.

More drawings with the dashes marked. They had other rounds, so compare them only roughly with the tables above:

| Cell | Typeface | Picture tokens | Code | Commits | Chinese | All |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 8×13 | Cascadia Mono | 7,448 | 98/100 | 98/100 | 45/50 | **241/250** |
| 8×12 | Cascadia Mono | 6,832 | 97/100 | 98/100 | 40/50 | **235/250** |
| 6×11 | Spleen 5×8 | — | 72/80 | — | — | **72/80** |
| 6×10 | Spleen 5×8 | 4,256 | 122/140 | 42/60 | 21/30 | **185/230** |
| 5×10 | Spleen 5×8 | 3,696 | 128/140 | 32/60 | 10/30 | **170/230** |

Spleen 5×8 is the typeface that [pxpipe](https://github.com/teamchong/pxpipe) draws with. This is a test of the letters and not of pxpipe, which also sends
exact pieces such as hashes as text beside the picture.

### A larger test with real tool output

The five texts above are clean. So we compared more than 40 other drawings on 39 texts: three of the five, and 36 pieces of what Minar had drawn in real
tasks (code, test logs, file lists, tables). A call copies 30 lines of one text. Of 12 of these texts Opus also copied 720 lines from plain text, all of them
right, so the mistakes below come from the pictures.

The best smaller drawing gives each letter its own width, about 6 pixels on average, in Atkinson Hyperlegible Next, and uses it only for texts with few
digits. Those texts then cost 24% fewer picture tokens:

| Model | Lines wrong, 8×14 | Lines wrong, smaller |
| --- | ---: | ---: |
| Claude Opus 5.6 | 19 of 1,680 (1.1%) | 45 of 1,650 (2.7%) |
| Claude Sonnet 5.6 | 17 of 840 (2.0%) | 30 of 840 (3.6%) |

That would save about 3% of a whole task and makes about twice as many mistakes, so Minar stays at 8×14. What we learned on the way:

- **Most mistakes are not a wrong letter.** The model takes the line beside the right one, leaves out a word, or completes a line the way such lines
  usually go. A clearer typeface does not help with that. The more characters a picture token holds, the more often it happens.
- **A row with the whole alphabet at the top** helps letters of 5 pixels a lot (56 wrong lines of 630 without it, 16 with it) and letters of 6 pixels not
  at all.
- **Characters as patterns of dots, with a table that explains them,** cannot be read: 0 of 20 lines, also at twice the size.
- **No help:** bolder letters, narrower pages, colored digits, a colored first word, and `‹=×40›` for a long row of the same mark.

These calls are not in the data file below.

A script drew these pictures with the rules of Minar, so single pixels can differ from what Minar draws. The [data
file](./picture-reading-results.json) has every call and every line that was read wrong. The texts are the ones in the folder above.

### Two sizes on one page

Then we mixed two sizes. Most words are small, about 5 pixels for a letter, in the narrowest design of Noto Sans. Words with a digit, such as hashes and
versions, and longer names of several parts, such as `payload_of`, keep the cells of 8×14 pixels. A row with every character stands above each half of a page.
Such pictures cost 23% fewer tokens than 8×14.

Lines drawn by lot are harder to copy than what a task needs. There, a model mostly quotes a passage that it wants to change. So the models quoted passages
from the output of real programs, the way an edit needs them. Here the mix is nearly as good as 8×14:

| Lines quoted wrong | 8×14 | Small letters only | Two sizes |
| --- | ---: | ---: | ---: |
| Claude Opus 5.6, of 4,373 | 9 (0.21%) | 27 (0.62%) | 15 (0.34%) |
| Claude Sonnet 5.6, of 3,345 | 6 (0.18%) | — | 13 (0.39%) |

**But no whole task got cheaper.** These are our runs of the [second long task](#second-long-task-1) with Claude Opus 5.6, pictures and a window of 400k:

| | 8×14, six runs | Two sizes, four runs |
| --- | ---: | ---: |
| Cost | $10.9 to $12.3, mean **$11.7** | $11.9 to $12.6, mean **$12.2** |
| Requests | 120 to 152, mean **139** | 155 to 193, mean **182** |
| Requests that only look again at a file from the same window | 11 to 24, mean **19** | 26 to 47, mean **36** |
| Score | 0.987 to 0.993 | 0.977 to 0.993 |

With small letters the model goes back to files that it has already seen, about twice as often. Every request reads the whole window again, and that costs
as much as the smaller pictures save. On the first long task there is no clear difference either: $7.3 to $8.6 in three runs with two sizes, $7.8 to $8.7 in
three runs with 8×14. So a test of copying alone does not show which size is cheaper, and Minar stays at 8×14.

- The first two of the four runs had an earlier mix, without the row of characters and with small longer names. The other two also had new instructions for
  programs, which were meant to save requests and did not.
- **A list of the longer names as text** beside the pictures helps, but costs more than to draw these names large.
- **No help:** a sample of the print beside its text, a warning about the usual mistakes, and telling the model how well it reads the pictures.

## Run the two long tasks yourself

Both long tasks are [public](https://github.com/wdsewdser-bit/minar/releases/tag/bench-tasks-1), with the scoring program and the reference solution. You need Linux (or WSL), Docker and
[Harbor](https://github.com/harbor-framework/harbor); the published runs used Harbor 0.28.0. **One run with Claude Opus 5.6 costs about $9 to $16** at API
prices and takes up to an hour.

```bash
base=https://github.com/wdsewdser-bit/minar/releases/download/bench-tasks-1
curl -fLO $base/minar-bench-tinyledger-v6s.tar.gz -fLO $base/minar-bench-kiln-77.tar.gz -fLO $base/SHA256SUMS
sha256sum -c SHA256SUMS && tar xzf minar-bench-tinyledger-v6s.tar.gz && tar xzf minar-bench-kiln-77.tar.gz

# Costs nothing: the reference solution must get 1, doing nothing 0.02 (in TinyLedger 0)
harbor run -p kiln -a oracle -n 1 -o jobs
harbor run -p kiln -a nop -n 1 -o jobs
```

**Claude Code**, with the settings used here (`claude setup-token` prints the token of a subscription):

```bash
harbor run -p kiln -a claude-code -m anthropic/claude-opus-5-6 -n 1 -o jobs \
  --ak version=2.1.357 --ak reasoning_effort=medium --ak disallowed_tools=Agent,Task \
  --ae CLAUDE_CODE_OAUTH_TOKEN="$CLAUDE_CODE_OAUTH_TOKEN" --ae CLAUDE_CODE_AUTO_COMPACT_WINDOW=400000
```

**Minar**, in a clone of this repository. The first command makes a folder with a published version of Minar, Node.js and the Claude Code CLI. The
credential is a file that only you can read; its content does not get into the job folder:

```bash
bash scripts/bench/minarbench/build_pack.sh ~/minar-pack
(umask 077; printf %s "$CLAUDE_CODE_OAUTH_TOKEN" > ~/minar-token)

export MINAR_PACK=~/minar-pack MINAR_AUTH=oauth MINAR_AUTH_FILE=~/minar-token JOBS_DIR=$PWD/jobs
bash scripts/bench/run_minar_main.sh path/to/kiln deny -n 1 \
  --ak route_model=claude-opus-5-6 --ak route_effort=medium --ak context_window=400000
```

- For an API key, put the key into the file and set `MINAR_AUTH=apikey`. For the pictures, add `--ak 'extra_features={"text_pictures":true}'`.
- The score is in `verifier/reward.json` of the run. Minar writes its tokens to `agent/usage.json`; the prices are [below](#prices-and-scope-of-the-data).
- **The packages contain the answers.** Do not let the tested model see `tests` and `solution`, and do not train on them.
- The runs on this page used builds between 1.0.0 and 1.0.1, so a run with a published version is not exactly the same program.
- The second task is in Chinese: the instruction, the tickets and the documents. Its package gives the raw score; a file for the corrected score is included.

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
or failed.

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
| Both long tasks and RoadmapBench, Opus 5.6 | 4 | 5 | 0.20 | 20 |
| Both long tasks, GPT-6.3 Astra | 10 | — | 0.40 | 40 |
| Second long task, Sonnet 5.6 | 2 | 2.5 | 0.10 | 10 |

In the long tasks, the cost of Claude Code is calculated from the final usage reported by the CLI, with the cache write price of the table. The usage of
`pi` was measured at a different place than the others, so do not read its gateway events as model requests or as charges.

The files with single results also contain `model_responses` and `response_count_basis`. In the short tasks, Claude Code is counted by the visible
responses in its own log, Minar by checked responses of the SDK, `freehand` by the usage records of finished requests (not by the 239 lines of its client
log), and `pi` by the visible turns in its client. The same column does not mean the same way of counting. `minar-verify-receipt` and `minar-edit-local`
have no count that was checked task by task, so it is empty. The file of the long task also has checked token totals (`*_tokens_k`, in thousands), the
responses that read records, and the scope of the cost. In the short tasks, `passed` and `failed` stand for 1 and 0, and `incomplete` has `null` for score
and cost. In the long task, `scored` means that there is a raw score. Task texts, logs and test material are not included; the two long tasks are
a separate download, see [Run the two long tasks yourself](#run-the-two-long-tasks-yourself).

`node --test scripts/bench/public-results.test.mjs`, run in the main folder of the repository, checks the fields, tasks, configurations and table totals
offline. It does not repeat the benchmarks.
