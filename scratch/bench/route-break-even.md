# Offline cold-cache route worksheet

Use this for a **user-invoked** estimate, not as a router. It reads the JSON you supply and never calls a provider, reads credentials, launches work, or changes the active route. It ships with no rates or cache guarantees.

```sh
node scratch/bench/route-break-even-cli.mjs scratch/bench/route-break-even.example.json
# Or pass - instead of the filename and supply JSON on stdin.
node --test scratch/bench/route-break-even.test.mjs
```

Copy the example (all inputs are illustrative). Fill `routes.a` for the reference and `routes.b` for the alternative:

- **Same workload**: set the horizon in hours and expected completions of the same accepted task per hour, not calls or attempts. Enter only traffic you want attributed to these tasks. If the output units are comparable, a negative horizon delta (B minus A) means B costs less under those assumptions.
- **Effective route**: identify the provider/account profile, wire model, effort, and service tier/context bracket that actually apply to your inputs. Use `null` if the effective route is unknown; the calculator won't attribute costs to it. Do not enter credentials or copy a private trace.
- **Billing**: `direct_api_usd` is a marginal USD estimate from effective rates you supply, not a provider invoice. `subscription_weighted` uses a calibrated local quota/weight basis you supply as `billing.unit`, e.g. `"plan_x_points_v1"`. Only identical unit names within the same billing kind compare. Reuse a unit name only when the measurement basis is the same across routes. A quota gauge, a subscription fee, and a paid API rate are not interchangeable. Unknown billing or unit stays unpriced.
- **Event costs**: for each of `cold_start`, `warm_completion`, `refresh`, `failed_attempt`, and `redo`, enter a known total in the chosen unit or a fully inventoried object `{ "token_counts": {...}, "fixed_units": 0 }`. Token buckets pair with your `billing.rates_per_million_tokens` by exact name (e.g. `fresh_input`, `cache_read`, `cache_write_5m`, `cache_write_1h`, `output`); separate lifetime or tier-specific buckets when applicable. The entry's bucket inventory is a declaration of which categories can contribute. Include unknown categories as `null`, not as omissions; the tool does not infer a provider tariff or count absent from that inventory. Enter effective category rates, not stacking surcharges on the full rate or counting output twice. Missing/zero charges are different: `null` means unknown and `0` means observed or explicitly assumed absent. A *known* zero count or charge makes that component zero, even if its counterpart is unknown.
- **Refreshes, failures and redos**: enter refreshes per hour and expected additional failed attempts/redos **per accepted task**, not attempt probabilities. Use separate incremental costs and do not count an event twice. The warm completion is the cost of a normal successful task across all its requests. `cold_start` is the extra one-time startup cost at hour zero, above all warm work. Refreshes are calendar overhead that are not part of cold start or warm task cost. If a redo runs on a different route, only input its attributable cost when expressed in the same units.
- **Sensitivity**: add named rows under `sensitivity` to override one or more frequencies on either route, leaving all other inputs unchanged. There are no assumed low/high values. An explicit `null` override marks that estimate unknown.

For an entered horizon `h`, the calculation is:

```text
event = known total, or fixed_units + sum(tokens[category] × rate_per_million[category] / 1,000,000)
hourly = accepted_tasks_per_hour × (warm_completion + failures_per_task × failed_attempt + redos_per_task × redo)
         + refreshes_per_hour × refresh
horizon_units = cold_start + h × hourly
```

A break-even is the nonnegative crossing of the two cost lines (before or after the horizon), not an automatic route change. `tie_at_start` is a tie at hour zero only, `always_equal` has no unique crossing, and `no_crossing` means the cost lines never meet for nonnegative time. `comparison.status` describes the horizon comparison; `break_even.status` can still be known if the only missing field is the horizon. This is a constant-rate expectation, not an explicit cache TTL schedule, retry policy, latency model, or measured billing. If demand, cache uptime, first-task timing, rates or retry patterns change, run a separate worksheet instead of extrapolating.

In the synthetic example, route B starts 3 units higher and saves 0.6 units/hour after activation, crossing at 5 hours or 20 expected tasks. Extra refreshes or rework can remove the crossing; extra failed attempts can move it beyond the horizon. For real work, keep the evidence and dates for your counts and rate/weight basis outside the worksheet.
