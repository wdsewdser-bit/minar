// Pure, offline estimates. No provider selection, rates, or network dependencies.
const EVENTS = ["cold_start", "warm_completion", "refresh", "failed_attempt", "redo"];
const EVENT_FREQUENCIES = {
  refresh: "refreshes_per_hour",
  failed_attempt: "failed_attempts_per_completion",
  redo: "redos_per_completion",
};
const FREQUENCIES = Object.values(EVENT_FREQUENCIES);
const ROUTES = ["a", "b"];
const BUCKET_NAME = /^[a-z][a-z0-9_]{0,63}$/;

function object(value, path, allowed) {
  if (
    !value ||
    typeof value !== "object" ||
    Array.isArray(value) ||
    ![Object.prototype, null].includes(Object.getPrototypeOf(value))
  ) {
    throw new TypeError(`${path}: expected an object`);
  }
  if (allowed) {
    for (const key of Object.keys(value)) {
      if (!allowed.includes(key)) throw new TypeError(`${path}.${key}: unknown field`);
    }
  }
  return value;
}

function nonnegative(value, path) {
  if (value == null) return null;
  if (typeof value !== "number" || !Number.isFinite(value) || value < 0) {
    throw new TypeError(`${path}: expected a finite nonnegative number or null`);
  }
  return value === 0 ? 0 : value;
}

function text(value, path) {
  if (value == null) return null;
  if (typeof value !== "string" || !value.trim() || value !== value.trim()) {
    throw new TypeError(`${path}: expected nonempty text without surrounding whitespace or null`);
  }
  return value;
}

function bucketMap(value, path) {
  if (value == null) return null;
  const record = object(value, path);
  return new Map(
    Object.entries(record).map(([name, amount]) => {
      if (!BUCKET_NAME.test(name)) throw new TypeError(`${path}.${name}: invalid token bucket name`);
      return [name, nonnegative(amount, `${path}.${name}`)];
    }),
  );
}

function finite(number) {
  if (!Number.isFinite(number)) throw new RangeError("An estimate exceeds numeric range; use smaller inputs.");
  return number;
}

function plus(...numbers) {
  if (numbers.includes(null)) return null;
  return finite(numbers.reduce((total, number) => total + number, 0));
}

function times(...numbers) {
  // A known zero workload causes no charge even if a unit cost is unknown.
  if (numbers.includes(0)) return 0;
  if (numbers.includes(null)) return null;
  return finite(numbers.reduce((total, number) => total * number, 1));
}

function delta(a, b) {
  if (a === null || b === null) return null;
  const difference = b - a;
  return Math.abs(difference) <= Math.max(a, b) * Number.EPSILON * 8 ? 0 : difference;
}

function frequencies(value, path) {
  const record = object(value ?? {}, path, FREQUENCIES);
  return Object.fromEntries(
    Object.entries(record).map(([key, amount]) => [key, nonnegative(amount, `${path}.${key}`)]),
  );
}

function eventCost(value, path, routePath, rates) {
  const fullPath = `${routePath}.${path}`;
  if (value == null || typeof value === "number") {
    return { units: nonnegative(value, fullPath), missing_inputs: value == null ? [path] : [] };
  }
  object(value, fullPath, ["token_counts", "fixed_units"]);
  const counts = bucketMap(value.token_counts, `${fullPath}.token_counts`);
  const fixed = nonnegative(value.fixed_units, `${fullPath}.fixed_units`);
  const missing = [];
  if (fixed === null) missing.push(`${path}.fixed_units`);
  if (counts === null) missing.push(`${path}.token_counts`);
  const parts =
    counts === null
      ? []
      : [...counts].map(([name, count]) => {
          const rate = rates?.get(name) ?? null;
          const units =
            count === 0 || rate === 0 ? 0 : count === null || rate === null ? null : finite((count / 1e6) * rate);
          if (units === null) {
            if (count === null) missing.push(`${path}.token_counts.${name}`);
            if (rate === null) missing.push(`billing.rates_per_million_tokens.${name}`);
          }
          return units;
        });
  return { units: counts === null ? null : plus(fixed, ...parts), missing_inputs: missing };
}

function readRoute(value, path) {
  object(value, path, ["effective_route", "billing", "event_costs", "frequencies"]);
  const effective = text(value.effective_route, `${path}.effective_route`);
  const billing = object(value.billing ?? {}, `${path}.billing`, ["kind", "unit", "rates_per_million_tokens"]);
  const kind = billing.kind ?? null;
  if (![null, "direct_api_usd", "subscription_weighted"].includes(kind)) {
    throw new TypeError(`${path}.billing.kind: expected direct_api_usd, subscription_weighted, or null`);
  }
  const unit = text(billing.unit, `${path}.billing.unit`);
  if (kind === "direct_api_usd" && unit !== null && unit !== "USD") {
    throw new TypeError(`${path}.billing.unit: direct_api_usd uses USD`);
  }
  if (kind === "subscription_weighted" && unit?.toUpperCase() === "USD") {
    throw new TypeError(`${path}.billing.unit: use a local quota unit, not USD`);
  }
  const rateMap = bucketMap(billing.rates_per_million_tokens, `${path}.billing.rates_per_million_tokens`);
  const shapes = object(value.event_costs ?? {}, `${path}.event_costs`, EVENTS);
  return {
    effective_route: effective,
    billing: { kind, unit: kind === "direct_api_usd" ? "USD" : unit },
    event_costs: Object.fromEntries(
      EVENTS.map((name) => [name, eventCost(shapes[name], `event_costs.${name}`, path, rateMap)]),
    ),
    frequencies: frequencies(value.frequencies, `${path}.frequencies`),
  };
}

function estimate(route, overrides, workload) {
  const { effective_route, billing } = route;
  const available = effective_route !== null && billing.kind !== null && billing.unit !== null;
  const freq = { ...Object.fromEntries(FREQUENCIES.map((key) => [key, null])), ...route.frequencies, ...overrides };
  const event_units = Object.fromEntries(EVENTS.map((key) => [key, available ? route.event_costs[key].units : null]));
  const missing_inputs = new Set();
  if (effective_route === null) missing_inputs.add("effective_route");
  if (billing.kind === null) missing_inputs.add("billing.kind");
  if (billing.kind === "subscription_weighted" && billing.unit === null) missing_inputs.add("billing.unit");
  for (const name of EVENTS) {
    const key = EVENT_FREQUENCIES[name];
    const factor = key ? freq[key] : 1;
    if (factor !== 0) {
      for (const missing of route.event_costs[name].missing_inputs) missing_inputs.add(missing);
    }
    if (factor === null && route.event_costs[name].units !== 0) missing_inputs.add(`frequencies.${key}`);
  }
  const demand = workload.completed_tasks_per_hour;
  const perCompletion = {
    warm_completion: event_units.warm_completion,
    failed_attempts: times(freq.failed_attempts_per_completion, event_units.failed_attempt),
    redos: times(freq.redos_per_completion, event_units.redo),
  };
  const perHour = {
    warm_completions: times(demand, perCompletion.warm_completion),
    failed_attempts: times(demand, perCompletion.failed_attempts),
    redos: times(demand, perCompletion.redos),
    refreshes: times(freq.refreshes_per_hour, event_units.refresh),
  };
  const hourly = available ? plus(...Object.values(perHour)) : null;
  const horizonUnits = available ? plus(event_units.cold_start, times(workload.horizon_hours, hourly)) : null;

  return {
    effective_route,
    billing,
    frequencies: freq,
    event_units,
    completion_units_before_time_overheads: available ? plus(...Object.values(perCompletion)) : null,
    hourly_units_by_component: available ? perHour : Object.fromEntries(Object.keys(perHour).map((key) => [key, null])),
    hourly_units: hourly,
    horizon_units: horizonUnits,
    missing_inputs: [...missing_inputs].sort(),
  };
}

function compare(a, b, workload) {
  const unavailable = { hours: null, expected_completed_tasks: null, within_horizon: null };
  const left = a.billing;
  const right = b.billing;
  const same = left.kind !== null && left.kind === right.kind && left.unit !== null && left.unit === right.unit;
  if (!same) {
    const incompatible =
      left.kind !== null &&
      right.kind !== null &&
      (left.kind !== right.kind || (left.unit !== null && right.unit !== null && left.unit !== right.unit));
    const status = incompatible ? "incompatible_units" : "unknown";
    return {
      status,
      billing: null,
      horizon_delta_b_minus_a: null,
      lower_cost_at_horizon: null,
      break_even: { status, ...unavailable },
    };
  }
  const atHorizon = delta(a.horizon_units, b.horizon_units);
  const offset = delta(a.event_units.cold_start, b.event_units.cold_start);
  const slope = delta(a.hourly_units, b.hourly_units);
  let status = "unknown";
  let hours = null;
  if (offset !== null && slope !== null) {
    if (offset === 0 && slope === 0) status = "always_equal";
    else if (offset === 0) {
      status = "tie_at_start";
      hours = 0;
    } else if (slope === 0 || Math.sign(offset) === Math.sign(slope)) status = "no_crossing";
    else {
      status = "crosses";
      hours = finite(-offset / slope);
    }
  }
  return {
    status: atHorizon === null ? "unknown" : "comparable",
    billing: left,
    horizon_delta_b_minus_a: atHorizon,
    lower_cost_at_horizon: atHorizon === null ? null : atHorizon > 0 ? "a" : atHorizon < 0 ? "b" : "tie",
    break_even: {
      status,
      hours,
      expected_completed_tasks: hours === null ? null : times(hours, workload.completed_tasks_per_hour),
      within_horizon:
        hours === null || workload.horizon_hours === null ? null : delta(hours, workload.horizon_hours) >= 0,
    },
  };
}

export function calculateRouteBreakEven(input) {
  object(input, "input", ["schema_version", "workload", "routes", "sensitivity"]);
  if (input.schema_version !== 1) throw new TypeError("schema_version: expected 1");
  const work = object(input.workload ?? {}, "workload", ["horizon_hours", "completed_tasks_per_hour"]);
  const workload = {
    horizon_hours: nonnegative(work.horizon_hours, "workload.horizon_hours"),
    completed_tasks_per_hour: nonnegative(work.completed_tasks_per_hour, "workload.completed_tasks_per_hour"),
  };
  workload.expected_completed_tasks = times(workload.horizon_hours, workload.completed_tasks_per_hour);
  const routes = object(input.routes, "routes", ROUTES);
  const a = readRoute(routes.a, "routes.a");
  const b = readRoute(routes.b, "routes.b");
  const variants = input.sensitivity ?? [];
  if (!Array.isArray(variants)) throw new TypeError("sensitivity: expected an array");
  const seen = new Set(["baseline"]);
  const scenarios = [
    { name: "baseline", a: {}, b: {} },
    ...variants.map((variant, i) => {
      const path = `sensitivity[${i}]`;
      object(variant, path, ["name", ...ROUTES]);
      const name = text(variant.name, `${path}.name`);
      if (name === null || seen.has(name)) throw new TypeError(`${path}.name: expected a unique scenario name`);
      seen.add(name);
      return { name, a: frequencies(variant.a, `${path}.a`), b: frequencies(variant.b, `${path}.b`) };
    }),
  ].map(({ name, a: aOverride, b: bOverride }) => {
    const left = estimate(a, aOverride, workload);
    const right = estimate(b, bOverride, workload);
    return { name, routes: { a: left, b: right }, comparison: compare(left, right, workload) };
  });
  return { schema_version: 1, workload, scenarios };
}
