// Compares the sandbox with node: a case is a function that runs in both, in the sandbox by its text.
import assert from "node:assert/strict";
import { startRunner } from "./helpers.mjs";

/** A value as JSON that keeps apart what JSON does not: classes, undefined, -0, holes, and one that comes again. */
function show(value, seen = new Set()) {
  if (value === null || typeof value === "string" || typeof value === "boolean") return value;
  if (typeof value === "number") {
    return Number.isFinite(value) && !Object.is(value, -0)
      ? value
      : ["number", Object.is(value, -0) ? "-0" : String(value)];
  }
  if (typeof value !== "object") return [typeof value, typeof value === "function" ? value.name : String(value)];
  if (seen.has(value)) return ["again"];
  seen.add(value);
  const inside = (list) => Array.from(list, (item) => show(item, seen));
  if (value instanceof Error) return ["error", String(value), show(value.code), show(value.cause, seen)];
  if (value instanceof ArrayBuffer) return ["ArrayBuffer", ...new Uint8Array(value)];
  if (value instanceof DataView) return ["DataView", value.byteOffset, value.byteLength];
  if (ArrayBuffer.isView(value)) return [value.constructor.name, ...inside(value)];
  if (value instanceof Map || value instanceof Set) return [value.constructor.name, ...inside(value)];
  if (Array.isArray(value))
    return Array.from({ length: value.length }, (_, i) => (i in value ? show(value[i], seen) : ["hole"]));
  const fields = Object.keys(value).map((key) => [key, show(value[key], seen)]);
  const isPlain = Object.getPrototypeOf(value) === Object.prototype;
  return isPlain ? Object.fromEntries(fields) : [Object.prototype.toString.call(value), String(value), fields];
}

/** What a function gives for each of the values, or the name of the error that it throws. */
export function each(values, run) {
  return values.map((value) => {
    try {
      return run(value);
    } catch (error) {
      return ["throws", error.name];
    }
  });
}

/** The error of a function that must fail, with its code and its words. */
export function failure(run) {
  try {
    return ["no error", run()];
  } catch (error) {
    return [error.name, error.code, error.message];
  }
}

async function outcomes(cases) {
  const results = [];
  for (const run of cases) {
    try {
      results.push(show(await run()));
    } catch (error) {
      results.push(["throws", error.name]);
    }
  }
  return results;
}

/** Each case must give the same in the sandbox as here, or an error of the same name. */
export async function sameAsNode(t, cases) {
  const runner = await startRunner(t);
  const script = [show, each, failure, outcomes, `return outcomes([${cases.join(",\n")}]);`].join("\n");
  const { value } = await runner.run(script);
  const byCase = (results) => Object.fromEntries(results.map((result, i) => [String(cases[i]), result]));
  assert.deepEqual(byCase(value), byCase(await outcomes(cases)));
}
