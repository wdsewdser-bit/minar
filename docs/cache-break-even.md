# Cache break-even worksheet

Compare the same **accepted task** under the same constraints. A cheaper
cached token is not necessarily a cheaper task: a failed run, lost prefix,
different tool loop or full redo can dominate the result. This worksheet
neither schedules a request nor recommends an automatic route change.

## Inputs and units

| Input | Record |
| --- | --- |
| Route | Effective provider, local account or account profile if known, wire model, effort, actual service tier, and prefix cohort. Keep the requested route separately. |
| Attempt | Reported ordinary input, cache read, separately reported writes by lifetime, and billed-output token count if provided. Do not add reasoning tokens twice. Keep estimated or partial counts labeled. |
| Cache cohort | Same prompt prefix/ordering, tool catalog, route, model and effort; note measured gap, refresh and cold starts. A fallback's cache must be established separately. |
| Outcome | Accepted tasks, calls and retries per task, failure/redo cost, and p50/p95 task latency. Include background and keepalive cost only when separately counted and attributable. |

Use a versioned tariff snapshot for a **direct paid API** estimate. Key it to
the effective route/model, service tier and context bracket, and record its
source/effective date. Where a quoted tariff applies a threshold to total
request input, select the bracket using reported total input (including
cache reads and writes), not just uncached input. Keep OpenAI Responses
30-minute/12-hour and Anthropic API 5-minute/1-hour write counters separate.
Rates are category replacements, not markups to apply twice.

For attempt `j` with rates per million, estimate:

```text
estimated_usd_j = (ordinary_j × ordinary_rate
                 + cache_read_j × read_rate
                 + sum(write_j[ttl] × write_rate[ttl])
                 + reported_output_j × output_rate) / 1,000,000
```

Compute each attempt on the route that **actually sent it**, then sum
attempts. Report “billed” only when reconciled with provider billing, not
from local token totals. If the effective route, applied tier, rate or
required count is unknown, show the missing field or a bounded scenario, not
zero. A usage row can describe one host-metered request or an SDK aggregate;
it is not proof that every upstream HTTP attempt was counted.

For a **subscription**, report measured counters or quota-weight units from
an explicit local profile supplied by the operator, not a dollar estimate.
Keep the profile scoped to that route, account and observation window.
Measure cache behavior and quota weights separately; neither a cache hit nor
a window gauge demonstrates the cost of one attempt. Never assume a cache
will persist or apply vendor direct API tariffs to a subscription. No profile
or insufficient observations means unknown.

## Same route: move existing stable developer guidance

For a fixed-size eligible prefix `P`, define `U`, `W` and `R` as ordinary,
cache-write and cache-read rates in the same units. Assume its old placement
is always uncached, the first new request writes it, each later miss rewrites
it, and other input/output, tier, and bracket are unchanged. These equations
apply to the prefix only, not the rest of the conversation:

```text
old_prefix_cost = P × N × U
new_prefix_cost = P × [W + (N−1) × (h × R + (1−h) × W)]
```

`N` includes the first cold request and `h` is the measured or assumed hit
probability across the later requests. Use rates per token (or divide both
costs by a million if using rates per million). If `W > U > R` and `N > 1`, new
is cheaper only when:

```text
h > N/(N−1) × (W−U)/(W−R)
```

With **illustrative** normalized rates `U=1`, `R=0.05`, `W=1.25`, two calls
require a follow-up hit rate above **41.67%**; nine require above **23.44%**.
With `W=2.5` under the same assumptions, two calls cannot break even even with
a guaranteed hit. A zero or insufficiently long prefix, tier/threshold changes,
more broad cache writes or unknown hit rates need a different comparison.

## Different routes: what does one accepted task cost?

Hypothetical example in USD, not provider prices. Warm route A costs $0.08 per
request. A cold fallback B costs $0.60 for the first request (including writing
its prefix) and $0.05 for later warm requests of the same shape:

| Calls for a task | Stay warm on A | Cold start on B |
| ---: | ---: | ---: |
| 8 | $0.64 | $0.95 |
| 19 | $1.52 | $1.50 |
| 20 | $1.60 | $1.55 |

`B = 0.60 + (N−1) × 0.05`; the first integer `N` where B costs less is **19**.
If B sometimes fails and a full replay on A (assumed successful here) is
needed, compare `B + (1−p_success_B) × A` against `A`. At 20 calls B must
complete the task without that redo more than **96.875%** of the time. If B
has multiple cold starts, takes more calls, or has a slower time to an accepted
result, include that before deciding. Do not transfer A's hit rate to B.

Before using such an estimate, replay synthetic rows model-free: requested A
but effective B, known zero vs unknown, separate lifetime counters, one retry
or redo, and an SDK-aggregate subscription. Assert that unsupported comparisons
stay unpriced and that the tool never dispatches work or selects a route.
