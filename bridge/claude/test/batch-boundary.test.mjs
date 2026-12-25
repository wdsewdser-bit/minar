// A turn that ends between two steps: the host has new input, and Claude stops when a batch of tools is complete.

import assert from "node:assert/strict";
import { appendFileSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { listen } from "../../test/listen.mjs";
import { ClaudeBridgeSession } from "../session.mjs";
import { CUT, cutNotice, cutResult, selfCheckFn, server, usage } from "./window-fixture.mjs";

const deferred = () => {
  let resolve;
  const promise = new Promise((r) => {
    resolve = r;
  });
  return { promise, resolve };
};

const toolResultLine = (id) =>
  JSON.stringify({ type: "user", message: { content: [{ type: "tool_result", tool_use_id: id, content: id }] } }) +
  "\n";

test("queued SDK input stops only at the completed batch and resumes after result on the same UUID", async () => {
  const dir = mkdtempSync(join(tmpdir(), "batch-transcript-"));
  const transcript_path = join(dir, "native.jsonl");
  // At hook time the transcript lags: only the first result has landed.
  writeFileSync(transcript_path, toolResultLine("one"));
  let landed = false;
  const beforeBatch = deferred(),
    finishBatch = deferred(),
    hookReturned = deferred(),
    finishResult = deferred();
  const requests = [],
    events = [];
  let waiting = false,
    polls = 0;
  const endpoint = http.createServer((req, res) => {
    polls++;
    assert.equal(req.headers["x-harness-mcp-token"], "test");
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ waiting }));
  });
  const input_boundary_endpoint = await listen(endpoint);
  const native = "e4dbb679-0634-429c-97b1-a27c65df2607";
  const bridge = new ClaudeBridgeSession({
    selfCheckFn,
    emitEvent: (e) => events.push(e),
    sdkQuery: ({ options }) =>
      (async function* () {
        const n = requests.push(options);
        yield { type: "system", subtype: "init", session_id: native };
        if (n === 1) {
          const ids = ["one", "two"];
          yield {
            type: "assistant",
            uuid: "uses",
            session_id: native,
            message: {
              id: "req-1",
              usage,
              content: ids.map((id) => ({ type: "tool_use", id, name: "Read", input: {} })),
            },
          };
          const result = (id) => ({
            type: "user",
            session_id: native,
            message: { content: [{ type: "tool_result", tool_use_id: id, content: id }] },
          });
          yield result(ids[0]);
          beforeBatch.resolve();
          await finishBatch.promise;
          yield result(ids[1]);
          assert.deepEqual(
            await options.hooks.PostToolBatch[0].hooks[0]({ session_id: native, agent_id: "child" }),
            {},
          );
          const decision = await options.hooks.PostToolBatch[0].hooks[0]({
            session_id: native,
            transcript_path,
            tool_calls: ids.map((tool_use_id) => ({ tool_use_id })),
          });
          hookReturned.resolve(decision);
          await finishResult.promise;
          yield {
            type: "result",
            subtype: "success",
            session_id: native,
            is_error: false,
            stop_reason: "tool_use",
            usage,
          };
          return;
        }
        yield {
          type: "result",
          subtype: "success",
          session_id: native,
          is_error: false,
          stop_reason: "end_turn",
          result: "next",
          usage,
        };
      })(),
  });
  try {
    await bridge.initialize({ model: "claude-haiku-5-5" });
    const first = await bridge.sendTurn({
      turn_id: "initial",
      prompt: "first",
      poll_quota: false,
      input_boundary_endpoint,
      mcp_servers: server("base"),
    });
    await beforeBatch.promise;
    assert.equal(polls, 0, "no boundary query between tool results");
    waiting = true;
    finishBatch.resolve();
    assert.equal((await hookReturned.promise).continue, false);
    assert.equal(events.filter((e) => e.event === "turn_completed").length, 0);
    assert.equal(requests.length, 1);
    finishResult.resolve();
    setTimeout(() => {
      landed = true;
      appendFileSync(transcript_path, toolResultLine("two"));
    }, 150);
    const summary = await first.completion;
    assert.equal(landed, true, "completion waits for the stopped batch to land in the transcript");
    assert.equal(events.filter((e) => e.event === "warning").length, 0);
    assert.equal(summary.batch_boundary_end, true);
    assert.equal(summary.is_error, false);
    const next = await bridge.sendTurn({
      turn_id: "following",
      session_id: native,
      prompt: "second",
      poll_quota: false,
    });
    assert.notEqual((await next.completion).batch_boundary_end, true);
    assert.equal(requests[1].resume, native);
    const resultFrames = events.filter((e) => e.event === "stream_message" && e.data.type === "user");
    assert.deepEqual(
      resultFrames.flatMap((e) => e.data.message.content.map((b) => b.tool_use_id)),
      ["one", "two"],
    );
    assert.equal(events.filter((e) => e.event === "turn_completed").length, 2);
  } finally {
    finishBatch.resolve();
    finishResult.resolve();
    await bridge.stop();
    await new Promise((resolve) => endpoint.close(resolve));
    rmSync(dir, { recursive: true, force: true });
  }
});

test("an unconfirmed stopped batch is reported explicitly instead of resuming silently", async () => {
  const endpoint = http.createServer((_req, res) => {
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ waiting: true }));
  });
  const hostUrl = await listen(endpoint);
  const events = [];
  const native = "5b0c4a52-7a43-4a55-9f53-6b0e2a0c6f11";
  const bridge = new ClaudeBridgeSession({
    selfCheckFn,
    batchTranscriptTimeoutMs: 100,
    emitEvent: (e) => events.push(e),
    sdkQuery: ({ options }) =>
      (async function* () {
        yield { type: "system", subtype: "init", session_id: native };
        yield {
          type: "assistant",
          uuid: "use",
          session_id: native,
          message: { id: "req-1", usage, content: [{ type: "tool_use", id: "only", name: "Read", input: {} }] },
        };
        yield {
          type: "user",
          session_id: native,
          message: { content: [{ type: "tool_result", tool_use_id: "only", content: "x" }] },
        };
        const decision = await options.hooks.PostToolBatch[0].hooks[0]({
          session_id: native,
          transcript_path: join(tmpdir(), "missing-" + native + ".jsonl"),
          tool_calls: [{ tool_use_id: "only" }],
        });
        assert.equal(decision.continue, false);
        yield {
          type: "result",
          subtype: "success",
          session_id: native,
          is_error: false,
          stop_reason: "tool_use",
          usage,
        };
      })(),
  });
  try {
    await bridge.initialize({ model: "claude-haiku-5-5" });
    const turn = await bridge.sendTurn({
      turn_id: "only",
      prompt: "p",
      poll_quota: false,
      input_boundary_endpoint: hostUrl,
      mcp_servers: server("base"),
    });
    assert.equal((await turn.completion).batch_boundary_end, true);
    assert.deepEqual(
      events.filter((e) => e.event === "warning").map((e) => e.data?.code ?? e.code),
      ["BATCH_TRANSCRIPT_UNCONFIRMED"],
    );
  } finally {
    await bridge.stop();
    await new Promise((resolve) => endpoint.close(resolve));
  }
});

for (const quota_run_id of [undefined, "quota-run"])
  test(
    "a stop behind a response cut off mid-stream still ends at the batch boundary" +
      (quota_run_id ? " (quota sampled)" : ""),
    async () => {
      const dir = mkdtempSync(join(tmpdir(), "cut-batch-"));
      const transcript_path = join(dir, "native.jsonl");
      writeFileSync(transcript_path, toolResultLine("only"));
      const endpoint = http.createServer((_req, res) => {
        res.writeHead(200, { "Content-Type": "application/json" });
        res.end(JSON.stringify({ waiting: true }));
      });
      const hostUrl = await listen(endpoint);
      const events = [];
      const native = "0d6c7a0e-2f0b-4d0e-8f3b-7f6f5a3c9d21";
      const bridge = new ClaudeBridgeSession({
        selfCheckFn,
        emitEvent: (e) => events.push(e),
        sdkQuery: ({ options }) =>
          (async function* () {
            yield { type: "system", subtype: "init", session_id: native };
            yield {
              type: "assistant",
              uuid: "use",
              session_id: native,
              message: { id: "req-1", usage, content: [{ type: "tool_use", id: "only", name: "Read", input: {} }] },
            };
            yield {
              type: "user",
              session_id: native,
              message: { content: [{ type: "tool_result", tool_use_id: "only", content: "x" }] },
            };
            yield cutNotice(native);
            assert.equal(
              (
                await options.hooks.PostToolBatch[0].hooks[0]({
                  session_id: native,
                  transcript_path,
                  tool_calls: [{ tool_use_id: "only" }],
                })
              ).continue,
              false,
            );
            yield cutResult(native);
            throw Error("Claude Code returned an error result: " + CUT);
          })(),
      });
      try {
        await bridge.initialize({ model: "claude-haiku-5-5" });
        const turn = await bridge.sendTurn({
          turn_id: "only",
          prompt: "p",
          poll_quota: Boolean(quota_run_id),
          quota_run_id,
          input_boundary_endpoint: hostUrl,
          mcp_servers: server("base"),
        });
        const summary = await turn.completion;
        assert.equal(summary.batch_boundary_end, true);
        assert.equal(summary.is_error, false);
        assert.deepEqual(
          events.filter((e) => e.event === "error"),
          [],
        );
        const result = events.find((e) => e.event === "stream_message" && e.data.type === "result").data;
        assert.deepEqual([result.is_error, result.harness_batch_boundary_end], [false, true]);
        assert.doesNotMatch(JSON.stringify(result), /API Error/, "the notice is not the answer of the turn");
      } finally {
        await bridge.stop();
        await new Promise((resolve) => endpoint.close(resolve));
        rmSync(dir, { recursive: true, force: true });
      }
    },
  );
