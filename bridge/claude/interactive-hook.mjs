// Publish an allowlisted subset of each hook input, never a raw payload.

import { createHash } from "node:crypto";
import fs from "node:fs";

export const stopTextHash = (text) => createHash("sha256").update(text).digest("hex");

export function samePtyPrompt(expected, received) {
  if (expected === received) return true;
  const opener = typeof received === "string" && received.match(/^\n\n<pasted_content id="([a-zA-Z0-9_-]+)">\n/);
  return Boolean(opener && received === opener[0] + expected + '\n</pasted_content id="' + opener[1] + '">\n');
}

export function statusQuota(rateLimits) {
  const rate_limits = {};
  for (const id of ["five_hour", "seven_day", "seven_day_opus", "seven_day_sonnet", "seven_day_oauth_apps"]) {
    const w = rateLimits?.[id];
    const utilization = w?.used_percentage ?? w?.utilization;
    if (typeof utilization !== "number" || !Number.isFinite(utilization)) continue;
    const at = w.resets_at;
    const ms = typeof at === "number" ? at * (at < 1e12 ? 1000 : 1) : Date.parse(at);
    const d = new Date(ms);
    rate_limits[id] = { utilization, resets_at: Number.isFinite(d.getTime()) ? d.toISOString() : null };
  }
  return { rate_limits };
}

if (
  process.env.HARNESS_PTY_EVENTS &&
  process.argv[2] &&
  ["start", "prompt", "stop", "failure", "notice", "status"].includes(process.argv[2])
) {
  const event = process.argv[2];
  try {
    const d = JSON.parse(fs.readFileSync(0, "utf8"));
    const payload = { event, session_id: d.session_id, prompt_id: d.prompt_id };
    if (event === "start")
      Object.assign(payload, { transcript_path: d.transcript_path, model: d.model, source: d.source });
    if (event === "prompt")
      payload.matches = samePtyPrompt(fs.readFileSync(process.env.HARNESS_PTY_EXPECTED, "utf8"), d.prompt);
    if (event === "stop" && typeof d.last_assistant_message === "string")
      payload.text_hash = stopTextHash(d.last_assistant_message);
    if (event === "failure")
      payload.kind = typeof d.error === "string" && /^[\w-]{1,60}$/.test(d.error) ? d.error : "api_error";
    if (event === "notice") {
      payload.asks = d.notification_type === "permission_prompt";
      payload.refused = d.message === "Session paused"; // the menu after an answer that the safeguards stopped
    }
    if (event === "status") payload.usage = statusQuota(d.rate_limits);
    fs.appendFileSync(process.env.HARNESS_PTY_EVENTS, JSON.stringify(payload) + "\n", {
      encoding: "utf8",
      mode: 0o600,
    });
    if (event === "prompt" && !payload.matches) {
      process.stderr.write("Harness rejected a prompt that ConPTY did not deliver verbatim.");
      process.exitCode = 2;
    }
    if (event === "status") process.stdout.write("Harness");
  } catch {
    if (event === "prompt") {
      process.stderr.write("Harness could not verify the submitted prompt.");
      process.exitCode = 2;
    } else process.exitCode = 1;
  }
}
