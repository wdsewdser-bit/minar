// Normalization reads only fields projected by Minar's metering collector.
// This is intentionally separate from SDK frames, usage rows and HTTP attempts.
const safe = (n) => Number.isSafeInteger(n) && n >= 0;
const numeric = (n) => (safe(n) ? n : null);
const labels = new Set(["read", "edit", "execute", "verify", "ledger", "handoff", "other"]);
const total = (values) => (values.length && values.every(Number.isFinite) ? values.reduce((a, b) => a + b, 0) : null);

export function analyzeSamples(rows, marks, rates, origin) {
  const seen = new Set();
  const samples = [];
  let represented = 0,
    balanced = 0,
    truncated = false;
  for (const row of rows.filter((r) => r.purpose === "main")) {
    const facts = row.samples && JSON.parse(row.samples);
    if (!Array.isArray(facts?.samples)) continue;
    const before = samples.length;
    let full = !facts.truncated && !row.partial && row.source === "reported";
    truncated ||= Boolean(facts.truncated);
    for (const s of facts.samples) {
      if (samples.length >= 10000) {
        truncated = true;
        full = false;
        break;
      }
      if (typeof s?.key !== "string" || !/^[0-9a-f]{64}$/.test(s.key) || !safe(s.observed_at_ms)) {
        full = false;
        continue;
      }
      const key = JSON.stringify([row.run_id, row.provider_id, s.key]);
      if (seen.has(key)) {
        full = false;
        continue;
      }
      seen.add(key);
      const tools =
        !s.unknown_tools && s.has_content && s.calls && typeof s.calls === "object"
          ? Object.values(s.calls).map((k) => (labels.has(k) ? k : "other"))
          : null;
      const kind = !tools ? "unknown" : !tools.length ? "no_tool" : new Set(tools).size > 1 ? "mixed" : tools[0];
      const at_ms = safe(origin) && s.observed_at_ms >= origin ? s.observed_at_ms - origin : null;
      const duration_ms =
        safe(s.started_at_ms) && s.observed_at_ms >= s.started_at_ms ? s.observed_at_ms - s.started_at_ms : null;
      const input = numeric(s.input),
        output = numeric(s.output),
        read = numeric(s.read);
      const write = numeric(s.write) ?? (safe(s.short) && safe(s.long) ? s.short + s.long : null);
      const split = write !== null && (numeric(s.short) ?? 0) + (numeric(s.long) ?? 0) === write;
      const writeCost = split
        ? (s.short ?? 0) * rates.cache_write_5m + (s.long ?? 0) * rates.cache_write_1h
        : write != null && rates.cache_write_5m === rates.cache_write_1h
          ? write * rates.cache_write_5m
          : null;
      const estimated_usd = [input, read, output, writeCost].every(Number.isFinite)
        ? (input * rates.input_uncached + read * rates.cache_read + output * rates.output_total + writeCost) / 1e6
        : null;
      samples.push({
        at_ms,
        duration_ms,
        timing: s.direct ? "dispatch" : "stream",
        kind,
        batch: tools?.length ?? null,
        input,
        output,
        read,
        write,
        estimated_usd,
      });
    }
    if (samples.length > before) {
      represented++;
      const part = samples.slice(before);
      if (
        full &&
        [
          ["input", "input_uncached"],
          ["read", "cache_read"],
          ["write", "cache_write_total"],
          ["output", "output_total"],
        ].every(
          ([field, col]) => total(part.map((s) => s[field])) === row[col] && (field === "write" || safe(row[col])),
        )
      )
        balanced++;
    }
  }
  samples.sort((a, b) => (a.at_ms ?? Infinity) - (b.at_ms ?? Infinity));
  const timeline = marks.map((m) => ({
    kind: m.kind,
    at_ms: safe(origin) && m.at_ms >= origin ? m.at_ms - origin : null,
  }));
  const mainRows = rows.filter((r) => r.purpose === "main").length;
  const count = samples.length && !truncated && balanced === mainRows ? samples.length : null;
  return {
    main_rows: mainRows,
    rows_with_ids: represented,
    balanced_rows: balanced,
    truncated,
    observed: samples.length || null,
    reconciled_count: count,
    http_attempts: null,
    samples,
    markers: timeline,
  };
}

export function range(values) {
  if (!values.length || !values.every(Number.isFinite)) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const mid = Math.floor(values.length / 2);
  return {
    min: sorted[0],
    median: values.length % 2 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2,
    max: sorted.at(-1),
  };
}

export function distribution(runs) {
  const m = runs.map((r) => r.evidence.metrics);
  return {
    n: m.length,
    reward: range(m.map((x) => x.launch?.reward)),
    elapsed_ms: range(m.map((x) => x.launch?.elapsed_ms)),
    responses: range(m.map((x) => x.responses?.reconciled_count)),
    normalized_usd: range(
      m.map((x) => (x.normalized_usd_by_component ? total(Object.values(x.normalized_usd_by_component)) : null)),
    ),
  };
}
