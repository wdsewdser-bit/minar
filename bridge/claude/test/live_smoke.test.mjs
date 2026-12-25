// 默认跳过的真实冒烟测试：仅当 HARNESS_LIVE_SMOKE=1 时执行。
// 使用默认 ~/.claude 登录（删除 API key 与配置目录覆盖），只清理核实属于本次输出会话的转写及同名附属目录。
// Default-skipped live smoke test (HARNESS_LIVE_SMOKE=1): default ~/.claude subscription login, temp cwd, precise cleanup.

import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { ClaudeBridgeSession } from "../session.mjs";
import { SessionState } from "../states.mjs";

import { createSmokeCleanup, withDefaultClaudeLogin } from "./live_smoke_helpers.mjs";

const RUN_LIVE = process.env.HARNESS_LIVE_SMOKE === "1";

// Haiku 有最小可缓存长度（~4k token）：基底过短时缓存读恒为 0，补到约 9k 才能验证缓存命中。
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

      // 1. 普通回合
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

      // 2. 显式开启尾部剥离
      const transcriptFile = path.join(targetProjDir, `${s1.session_id}.jsonl`);
      if (fs.existsSync(transcriptFile)) {
        const stripRes = await session.stripTail({ transcript_path: transcriptFile });
        console.log("[live-smoke] tail_strip:", JSON.stringify(stripRes));
      }

      // 3. 干扰回合 + 闪回回到 turn1 安全锚点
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
