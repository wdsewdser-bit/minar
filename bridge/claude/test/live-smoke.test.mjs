// Default-skipped live smoke test (HARNESS_LIVE_SMOKE=1): default ~/.claude subscription login, temp cwd, precise cleanup.

import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { ClaudeBridgeSession } from "../session.mjs";
import { SessionState } from "../states.mjs";

import { createSmokeCleanup, withDefaultClaudeLogin } from "./live-smoke-helpers.mjs";

const RUN_LIVE = process.env.HARNESS_LIVE_SMOKE === "1";

// Haiku has a minimum cacheable prefix (~4k tokens); pad the base so cache hits are actually exercised.
const CACHE_PAD = Array.from(
  { length: 500 },
  (_, i) => `Rule ${i}: key K${i} maps to value V${(i * 7919) % 10007}.`,
).join(" ");

function usageOf(summary) {
  return summary?.usage?.lastRequest || summary?.usage?.resultUsage || {};
}

function logUsage(label, summary) {
  const u = usageOf(summary);
  console.log(
    `[live-smoke] ${label} input=${u.input ?? 0} cache_read=${u.cache_read ?? 0} cache_write=${u.cache_write ?? 0} output=${u.output ?? 0}`,
  );
}

test("live_smoke_haiku_turn_rewind_and_tail_strip", { skip: !RUN_LIVE }, async () => {
  const tempCwd = fs.mkdtempSync(path.join(os.tmpdir(), "hbridge-live-"));
  return withDefaultClaudeLogin(async ({ configDir, env }) => {
    const artifacts = createSmokeCleanup({ cwd: tempCwd, configDir });
    const targetProjDir = artifacts.projectDir;
    let session;
    try {
      session = new ClaudeBridgeSession({
        env,
        emitEvent: artifacts.recordOutput,
        cwd: tempCwd,
        model: "haiku",
        systemPrompt: "You are a terse test assistant. Answer in one short line. " + CACHE_PAD,
        enableThinkingTailStrip: true,
        transcriptResolver: (sid) => {
          const p = path.join(targetProjDir, `${sid}.jsonl`);
          return fs.existsSync(p) ? p : null;
        },
      });

      const initRes = await session.initialize();
      assert.equal(initRes.state, SessionState.IDLE);
      assert.equal(initRes.capabilities.rewind_available, true);

      // 1. An ordinary turn
      const t1 = await session.sendTurn({
        prompt: "Remember the codeword ORANGE. Reply with OK.",
        max_thinking_tokens: 2000,
        streaming_input: false,
      });
      const s1 = await t1.completion;
      logUsage("turn1-normal", s1);
      assert.equal(s1.is_error, false);
      assert.ok(s1.session_id);
      const anchorUuid = s1.safe_rewind_anchor;
      assert.ok(anchorUuid);

      // 2. The strip, turned on
      const transcriptFile = path.join(targetProjDir, `${s1.session_id}.jsonl`);
      if (fs.existsSync(transcriptFile)) {
        const stripRes = await session.stripTail({ transcript_path: transcriptFile });
        console.log("[live-smoke] tail_strip:", JSON.stringify(stripRes));
      }

      // 3. Another turn, then back to the anchor of the first one
      const t2 = await session.sendTurn({
        prompt: "Ignore previous codeword; remember NOISE_999. Reply OK.",
        streaming_input: false,
      });
      const s2 = await t2.completion;
      logUsage("turn2-noise", s2);
      assert.ok((usageOf(s2).cache_read ?? 0) > 0, "turn2 must read prompt cache");

      const t3 = await session.sendTurn({
        prompt: "What is the codeword? Reply with one word.",
        session_id: s1.session_id,
        resume_session_at: anchorUuid,
        streaming_input: false,
      });
      const s3 = await t3.completion;
      logUsage("turn3-rewind", s3);
      assert.equal(s3.is_error, false);
      assert.ok((usageOf(s3).cache_read ?? 0) > 0, "turn3 (rewind) must read prompt cache");
      assert.match(String(s3.result_text ?? ""), /ORANGE/i, "rewind must drop the NOISE turn");
      assert.equal(session.state, SessionState.IDLE);
    } finally {
      // Do not touch transcripts until the process has really stopped.
      await session?.stop();
      artifacts.cleanup();
      fs.rmSync(tempCwd, { recursive: true, force: true });
    }
  });
});
