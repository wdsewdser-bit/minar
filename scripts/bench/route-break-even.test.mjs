import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { calculateRouteBreakEven } from "./route-break-even.mjs";

const sample = new URL("./route-break-even.example.json", import.meta.url);
const cli = fileURLToPath(new URL("./route-break-even-cli.mjs", import.meta.url));
const worksheet = () => JSON.parse(readFileSync(sample, "utf8"));
const baseline = (input) => calculateRouteBreakEven(input).scenarios[0];
const closeTo = (actual, expected) => {
  assert.equal(typeof actual, "number");
  assert.ok(Math.abs(actual - expected) < 1e-10, `${actual} != ${expected}`);
};

test("token tariff uses distinct effective bucket rates and solves a known USD crossing", () => {
  const result = calculateRouteBreakEven(worksheet());
  const [base] = result.scenarios;
  assert.equal(result.workload.expected_completed_tasks, 40);
  closeTo(base.routes.a.event_units.warm_completion, 0.4);
  closeTo(base.routes.a.horizon_units, 16);
  closeTo(base.routes.b.event_units.cold_start, 3);
  closeTo(base.routes.b.horizon_units, 13);
  assert.deepEqual(base.comparison.billing, { kind: "direct_api_usd", unit: "USD" });
  assert.equal(base.comparison.horizon_delta_b_minus_a, -3);
  assert.equal(base.comparison.lower_cost_at_horizon, "b");
  assert.equal(base.comparison.break_even.status, "crosses");
  assert.equal(base.comparison.break_even.within_horizon, true);
  closeTo(base.comparison.break_even.hours, 5);
  closeTo(base.comparison.break_even.expected_completed_tasks, 20);
});

test("refresh, failed-attempt and redo alternatives change only the stated cost terms", () => {
  const input = worksheet();
  const untouched = structuredClone(input);
  const [base, refresh, failure, redo] = calculateRouteBreakEven(input).scenarios;
  assert.deepEqual(input, untouched);
  for (const variant of [refresh, failure, redo]) assert.deepEqual(variant.routes.a, base.routes.a);
  closeTo(refresh.routes.b.hourly_units_by_component.refreshes, 0.6);
  closeTo(refresh.routes.b.completion_units_before_time_overheads, 0.25);
  assert.equal(refresh.comparison.break_even.status, "no_crossing");
  closeTo(failure.routes.b.hourly_units_by_component.failed_attempts, 0.4);
  closeTo(failure.comparison.break_even.hours, 15);
  assert.equal(failure.comparison.break_even.within_horizon, false);
  closeTo(redo.routes.b.hourly_units_by_component.redos, 0.8);
  assert.equal(redo.comparison.break_even.status, "no_crossing");
});

test("unknown rates or counts are not zero; explicitly zero terms can be ignored", () => {
  const input = worksheet();
  delete input.routes.a.billing.rates_per_million_tokens.cache_read;
  const result = baseline(input);
  assert.equal(result.routes.a.event_units.warm_completion, null);
  assert.equal(result.routes.a.horizon_units, null);
  assert.ok(result.routes.a.missing_inputs.includes("billing.rates_per_million_tokens.cache_read"));
  assert.equal(result.comparison.horizon_delta_b_minus_a, null);
  assert.equal(result.comparison.break_even.status, "unknown");
  input.routes.a.event_costs.warm_completion.token_counts.cache_read = 0;
  closeTo(baseline(input).routes.a.event_units.warm_completion, 0.3);
  input.routes.a.event_costs.warm_completion.token_counts.cache_read = null;
  assert.equal(baseline(input).routes.a.event_units.warm_completion, null);
  input.routes.a.billing.rates_per_million_tokens.cache_read = 0;
  closeTo(baseline(input).routes.a.event_units.warm_completion, 0.3);
  input.routes.a.event_costs.warm_completion.fixed_units = null;
  assert.equal(baseline(input).routes.a.event_units.warm_completion, null);
});

test("missing refresh frequency blocks the total only when its possible cost is nonzero", () => {
  const input = worksheet();
  delete input.routes.b.frequencies.refreshes_per_hour;
  assert.equal(baseline(input).routes.b.horizon_units, null);
  input.routes.b.event_costs.refresh = 0;
  assert.equal(baseline(input).routes.b.horizon_units, 13);
  assert.equal(baseline(input).routes.b.frequencies.refreshes_per_hour, null);
  assert.equal(baseline(input).routes.b.missing_inputs.includes("frequencies.refreshes_per_hour"), false);
  input.routes.b.event_costs.refresh = 1;
  input.routes.b.frequencies.refreshes_per_hour = 0;
  input.sensitivity = [{ name: "unknown refresh", b: { refreshes_per_hour: null } }];
  assert.equal(calculateRouteBreakEven(input).scenarios[1].comparison.break_even.status, "unknown");
});

test("compare USD only with USD and local weights only with the identical unit basis", () => {
  const input = worksheet();
  input.routes.b.billing.kind = "subscription_weighted";
  input.routes.b.billing.unit = "five_hour_local_profile_v1";
  let result = baseline(input);
  assert.equal(result.routes.b.horizon_units, 13);
  assert.equal(result.comparison.status, "incompatible_units");
  assert.equal(result.comparison.horizon_delta_b_minus_a, null);
  assert.equal(result.comparison.break_even.hours, null);
  input.routes.a.billing.kind = "subscription_weighted";
  input.routes.a.billing.unit = "daily_local_profile_v1";
  assert.equal(baseline(input).comparison.status, "incompatible_units");
  input.routes.a.billing.unit = input.routes.b.billing.unit;
  result = baseline(input);
  assert.equal(result.comparison.status, "comparable");
  assert.equal(result.comparison.billing.kind, "subscription_weighted");
  assert.equal(result.comparison.billing.unit, "five_hour_local_profile_v1");
  closeTo(result.comparison.break_even.hours, 5);
  input.routes.b.billing.unit = null;
  assert.equal(baseline(input).comparison.status, "unknown");
  assert.equal(baseline(input).routes.b.horizon_units, null);
  assert.equal(baseline(input).routes.b.event_units.warm_completion, null);
});

test("unknown effective route and unknown billing kind cannot get priced from known-looking inputs", () => {
  const input = worksheet();
  input.routes.b.effective_route = null;
  const result = baseline(input);
  assert.equal(result.routes.b.hourly_units, null);
  assert.equal(result.routes.b.event_units.cold_start, null);
  assert.equal(result.comparison.break_even.status, "unknown");
  assert.ok(result.routes.b.missing_inputs.includes("effective_route"));
  input.routes.b.effective_route = "Known route without billing basis";
  input.routes.b.billing.kind = null;
  assert.equal(baseline(input).routes.b.event_units.warm_completion, null);
});

test("unentered time horizon does not erase an independently known crossing", () => {
  const input = worksheet();
  input.workload.horizon_hours = null;
  const result = baseline(input);
  assert.equal(result.comparison.horizon_delta_b_minus_a, null);
  assert.equal(result.comparison.break_even.status, "crosses");
  assert.equal(result.comparison.break_even.within_horizon, null);
  closeTo(result.comparison.break_even.hours, 5);
  input.workload.horizon_hours = 0;
  input.workload.completed_tasks_per_hour = null;
  assert.equal(baseline(input).comparison.horizon_delta_b_minus_a, 3);
  assert.equal(baseline(input).comparison.break_even.status, "unknown");
});

test("a cheaper start may become more expensive later; tie is reported at the crossing", () => {
  const input = worksheet();
  input.routes.a.event_costs = { cold_start: 3, warm_completion: 0.25 };
  input.routes.b.event_costs = { cold_start: 0, warm_completion: 0.4 };
  const result = baseline(input);
  assert.equal(result.comparison.break_even.status, "crosses");
  closeTo(result.comparison.break_even.hours, 5);
  assert.equal(result.comparison.lower_cost_at_horizon, "a");
  input.workload.horizon_hours = 5;
  assert.equal(baseline(input).comparison.lower_cost_at_horizon, "tie");
});

test("equal or initially tied estimates do not invent a crossing or completed tasks", () => {
  const input = worksheet();
  input.routes.b.event_costs.cold_start = 0;
  assert.equal(baseline(input).comparison.break_even.status, "tie_at_start");
  assert.equal(baseline(input).comparison.break_even.hours, 0);
  input.routes.b.event_costs.warm_completion = 0.4;
  input.workload.completed_tasks_per_hour = 0;
  const result = baseline(input);
  assert.equal(result.comparison.break_even.status, "always_equal");
  assert.equal(result.comparison.break_even.hours, null);
  assert.equal(result.comparison.break_even.expected_completed_tasks, null);
  assert.equal(result.comparison.lower_cost_at_horizon, "tie");
  input.routes.b.event_costs.cold_start = 1;
  assert.equal(baseline(input).comparison.break_even.status, "no_crossing");
});

test("malformed schema, negative/overflow inputs and ambiguous sensitivity labels fail clearly", () => {
  const input = worksheet();
  assert.throws(() => calculateRouteBreakEven({ ...input, schema_version: 2 }), /schema_version/);
  assert.throws(() => calculateRouteBreakEven({ ...input, routes: {} }), /routes.a/);
  input.routes.b.event_costs.cold_start = -1;
  assert.throws(() => calculateRouteBreakEven(input), /routes.b.event_costs.cold_start/);
  input.routes.b.event_costs.cold_start = 0;
  input.routes.b.event_costs.warm_completion = 1e308;
  assert.throws(() => calculateRouteBreakEven(input), /numeric range/);
  input.routes.b.event_costs.warm_completion = 0.25;
  input.sensitivity = [{ name: "baseline" }];
  assert.throws(() => calculateRouteBreakEven(input), /unique scenario name/);
  input.sensitivity = [{ name: "wrong key", b: { refresh_per_hour: 2 } }];
  assert.throws(() => calculateRouteBreakEven(input), /refresh_per_hour: unknown field/);
});

test("Node CLI accepts a local worksheet or stdin and fails closed on broken JSON", () => {
  const file = spawnSync(process.execPath, [cli, fileURLToPath(sample)], { encoding: "utf8" });
  assert.equal(file.status, 0, file.stderr);
  const stream = spawnSync(process.execPath, [cli, "-"], {
    encoding: "utf8",
    input: "\uFEFF" + readFileSync(sample, "utf8"),
  });
  assert.equal(stream.status, 0, stream.stderr);
  assert.deepEqual(JSON.parse(file.stdout), JSON.parse(stream.stdout));
  const malformed = spawnSync(process.execPath, [cli, "-"], { encoding: "utf8", input: "not valid JSON" });
  assert.equal(malformed.status, 2);
  assert.equal(malformed.stdout, "");
  assert.match(malformed.stderr, /not valid JSON/);
});
