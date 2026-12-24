// Opt-in test of the actual pinned SDK/binary. The scripted endpoint never forwards.
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { PassThrough } from "node:stream";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createBridgeServer } from "./main.mjs";
import { ClaudeBridgeSession } from "./session.mjs";

const marker = "MINAR-ULTRA-WIRE-只给下一请求";
const toolId = "toolu_01TESTULTRAMARKER00000001";
const toolName = "mcp__harness__read";
const fakeKey = "sk-ant-minar-synthetic-not-a-secret";
const token = "synthetic-team-mcp";
const emit = (res, obj) => res.write(`event: ${obj.type}\ndata: ${JSON.stringify(obj)}\n\n`);

function modelReply(res, model, turn) {
  const first = turn === 1;
  res.writeHead(200, { "Content-Type": "text/event-stream", "request-id": `req_minar_${turn}` });
  emit(res, {
    type: "message_start",
    message: {
      id: `msg_minar_${turn}`,
      model,
      type: "message",
      role: "assistant",
      content: [],
      stop_reason: null,
      stop_sequence: null,
      usage: { input_tokens: 80, output_tokens: 1 },
    },
  });
  emit(res, {
    type: "content_block_start",
    index: 0,
    content_block: first ? { type: "tool_use", id: toolId, name: toolName, input: {} } : { type: "text", text: "" },
  });
  emit(res, {
    type: "content_block_delta",
    index: 0,
    delta: first
      ? { type: "input_json_delta", partial_json: '{"path":"fixture.txt"}' }
      : { type: "text_delta", text: "complete" },
  });
  emit(res, { type: "content_block_stop", index: 0 });
  emit(res, {
    type: "message_delta",
    delta: { stop_reason: first ? "tool_use" : "end_turn", stop_sequence: null },
    usage: { output_tokens: 12 },
  });
  emit(res, { type: "message_stop" });
  res.end();
}

for (const mode of ["ordinary", "rollover", "rollover_images", "hot", "hot_wait"])
  test({
    ordinary: "locked SDK sends the Ultra fact in the next request body",
    rollover: "locked SDK sends a pending team offer once in the first request of the next window",
    rollover_images: "locked SDK preserves the original images but sends one copy and all origins at handoff",
    hot: "locked SDK holds the same query at the deployer batch fence before sending another request",
    hot_wait: "locked SDK can fence an open MCP wait after the upstream message ends",
  }[mode], {
    skip: (mode.startsWith("hot") ? process.env.MINAR_HOT_WIRE_TEST : process.env.MINAR_ULTRA_WIRE_TEST) !== "1",
    timeout: 45_000,
  }, async () => {
    const rollover = mode.startsWith("rollover"),
      withImages = mode === "rollover_images";
    const hot = mode.startsWith("hot"),
      wait = mode === "hot_wait";
    const { query } = await import("@anthropic-ai/claude-agent-sdk");
    const packages = fileURLToPath(new URL("./node_modules/@anthropic-ai/", import.meta.url));
    const manifest = (dir) => JSON.parse(readFileSync(join(dir, "package.json"), "utf8"));
    const lock = JSON.parse(readFileSync(new URL("./package-lock.json", import.meta.url), "utf8"));
    const version = lock.packages["node_modules/@anthropic-ai/claude-agent-sdk"].version;
    assert.equal(manifest(join(packages, "claude-agent-sdk")).version, version);
    const platformPackage = join(packages, `claude-agent-sdk-${process.platform}-${process.arch}`);
    assert.equal(manifest(platformPackage).version, version);
    const binary = join(platformPackage, process.platform === "win32" ? "claude.exe" : "claude");
    const cwd = mkdtempSync(join(tmpdir(), "minar-ultra-wire-"));
    const requests = [],
      operations = [],
      frames = [],
      failures = [];
    let calls = 0,
      queries = 0,
      session,
      oldNative,
      switched = false,
      serverIO;
    const control = new PassThrough();
    const stdout = new PassThrough();
    const events = [];
    const waiters = new Map();
    const deployLine = "[deploy 7] switched to synthetic-next; verify.";
    const controlFrame = (op, params = {}) => {
      const id = "keeper-" + op;
      const response = new Promise((resolve) => waiters.set(id, resolve));
      control.write(JSON.stringify({ id, op, params: { deploy_id: 7, ...params } }) + "\n");
      return response;
    };
    const onPark = Promise.withResolvers();
    const modelStopped = Promise.withResolvers(),
      finishTool = Promise.withResolvers();
    const lines = createInterface({ input: stdout });
    lines.on("line", (text) => {
      const frame = JSON.parse(text);
      // The keeper passes this entire control line through, then withholds the
      // raw suffix. The canonical BOL prefix is the transport delimiter.
      if (frame.event === "hot_fence") assert.ok(text.startsWith('{"type":"event","event":"hot_fence",'));
      if (
        frame.event === "stream_message" &&
        !frame.data?.parent_tool_use_id &&
        frame.data?.event?.type === "message_stop"
      )
        modelStopped.resolve();
      events.push(frame);
      if (frame.type === "response") waiters.get(frame.id)?.(frame);
      else {
        frames.push(frame);
        if (frame.event === "hot_parked") onPark.resolve(frame);
      }
    });
    const handoff = "Continue the synthetic work in a new window.";
    const initial = "Use the supplied probe then finish.";
    const pixel = {
      type: "image",
      source: {
        type: "base64",
        media_type: "image/png",
        data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
      },
    };
    const origins = ["[Image from an earlier message]", "[Earlier tool result: 样例.png]"];
    const refs = [
      "[Original image #1]",
      "[Original image #2: same bytes as #1]",
      "[Original image #3: same bytes as #1]",
    ];
    const prompt = withImages
      ? [
          { type: "text", text: initial },
          { type: "text", text: origins[0] },
          pixel,
          { type: "text", text: origins[1] },
          pixel,
          pixel,
        ]
      : initial;
    // Nine pending facts exercise the ordinary eight-item page boundary.
    const facts = Array.from({ length: 9 }, (_, i) => `synthetic-directed-fact-${i + 1}:`);
    facts[8] += marker;
    const windowOffer = "[Team updates]\n" + facts.join("\n");
    const server = createServer(async (req, res) => {
      try {
        const route = new URL(req.url, "http://127.0.0.1").pathname;
        let raw = "";
        req.setEncoding("utf8");
        for await (const chunk of req) raw += chunk;
        const body = raw ? JSON.parse(raw) : {};
        if (req.method === "POST" && route === "/team") {
          assert.equal(req.headers["x-harness-mcp-token"], token);
          operations.push({ ...body, requests: requests.length });
          const reply =
            !operations.some((op) => op.op === "sent") && body.op === (rollover ? "offer_window" : "offer")
              ? rollover
                ? { through: 9, text: windowOffer }
                : { through: 1, text: marker }
              : {};
          res.writeHead(200, { "Content-Type": "application/json" }).end(JSON.stringify(reply));
        } else if (rollover && route === "/window") {
          assert.equal(req.headers["x-harness-window-nonce"], "fixture");
          let reply = {};
          if (body.op === "prepare" && !switched) {
            oldNative = body.native;
            reply = { switch: true, token: "candidate", prompt: handoff, limit_tokens: 100000, old: oldNative };
          }
          if (body.op === "commit") {
            assert.notEqual(body.native, oldNative);
            assert.equal(body.first_sdk_request.team_bytes, Buffer.byteLength("\n\n" + windowOffer));
            const imageBytes = withImages ? Buffer.byteLength([...origins, ...refs].join("")) : 0;
            assert.equal(body.first_sdk_request.image_reference_bytes ?? 0, imageBytes);
            assert.equal(body.first_sdk_request.image_count, withImages ? 1 : 0);
            assert.equal(
              body.first_sdk_request.text_utf8_bytes,
              Buffer.byteLength(handoff + "\n\n" + windowOffer) + imageBytes,
            );
            assert.equal(requests.length, 2, "activation is after the second query actually sent its first request");
            reply = { committed: (switched = true) };
          }
          res.writeHead(200, { "Content-Type": "application/json" }).end(JSON.stringify(reply));
        } else if (route === "/mcp/tool") {
          assert.equal(req.headers["x-harness-mcp-token"], token);
          assert.equal(req.headers["x-harness-mcp-catalog"], "fixture-catalog");
          const reply =
            req.method === "GET"
              ? {
                  tools: [
                    {
                      name: "read",
                      description: "Read synthetic fixture",
                      inputSchema: {
                        type: "object",
                        properties: { path: { type: "string" } },
                        required: ["path"],
                      },
                    },
                  ],
                }
              : { ok: true, output: "tool result fixture" };
          if (req.method === "POST") {
            assert.equal(body.name, "read");
            assert.deepEqual(body.arguments, { path: "fixture.txt" });
            calls++;
            if (hot) {
              const arm = await controlFrame("hot_arm", { turn_id: "synthetic-hot-turn" });
              assert.deepEqual(arm.result, { armed: true, turn_id: "synthetic-hot-turn" });
              if (wait) {
                const sdkId = req.headers["x-harness-sdk-tool-use-id"];
                assert.equal(sdkId, toolId);
                // The real CLI must deliver message_stop without waiting for this tool's HTTP result.
                await modelStopped.promise;
                assert.equal((await controlFrame("hot_park_wait", { tool_use_ids: [sdkId] })).result.parked, true);
                await finishTool.promise;
              }
            }
          } else assert.equal(req.method, "GET");
          res.writeHead(200, { "Content-Type": "application/json" }).end(JSON.stringify(reply));
        } else if (req.method === "POST" && route === "/v1/messages") {
          assert.equal(req.headers["x-api-key"], fakeKey);
          assert.equal(body.stream, true);
          requests.push(body);
          assert.ok(requests.length <= 2, "Unexpected extra model request");
          modelReply(res, body.model, requests.length);
        } else if (req.method === "POST" && route === "/v1/messages/count_tokens") {
          res.writeHead(200, { "Content-Type": "application/json" }).end('{"input_tokens":80}');
        } else {
          res
            .writeHead(404, { "Content-Type": "application/json" })
            .end('{"type":"error","error":{"type":"not_found_error","message":"synthetic fixture"}}');
        }
      } catch (error) {
        failures.push(error);
        if (!res.headersSent) res.writeHead(500);
        res.end();
      }
    });
    try {
      await new Promise((resolve, reject) => {
        server.once("error", reject);
        server.listen(0, "127.0.0.1", resolve);
      });
      const origin = `http://127.0.0.1:${server.address().port}`;
      const env = Object.fromEntries(
        Object.keys(process.env)
          .filter((key) =>
            /ANTHROPIC_|CLAUDE_CODE_USE_|CLAUDE_CONFIG_DIR|CLAUDE_CODE_(OAUTH_TOKEN|CUSTOM_OAUTH_URL|PROVIDER_MANAGED_BY_HOST)|.*_PROXY/i.test(
              key,
            ),
          )
          .map((key) => [key, ""]),
      );
      Object.assign(env, {
        ANTHROPIC_BASE_URL: origin,
        ANTHROPIC_API_KEY: fakeKey,
        CLAUDE_CONFIG_DIR: join(cwd, "config"),
        DISABLE_TELEMETRY: "1",
        DISABLE_ERROR_REPORTING: "1",
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
        ENABLE_TOOL_SEARCH: "false",
        NO_PROXY: "127.0.0.1",
      });
      const mcp = {
        type: "stdio",
        command: process.execPath,
        args: [fileURLToPath(new URL("../mcp/harness-tools.mjs", import.meta.url))],
        env: {
          HARNESS_MCP_TOKEN: token,
          HARNESS_MCP_ENDPOINT: `${origin}/mcp/tool`,
          HARNESS_MCP_CATALOG: "fixture-catalog",
          HARNESS_MCP_BUILTINS_ONLY: "true",
          HARNESS_READONLY: "true",
        },
      };
      const options = {
        cwd,
        env,
        channel: "sdk",
        cliExecutable: binary,
        sdkQuery: (options) => {
          queries++;
          return query(options);
        },
        selfCheckFn: async () => ({ preferred_transport: "sdk" }),
        emitEvent: (event) => frames.push(event),
      };
      if (hot) {
        serverIO = createBridgeServer({ stdin: control, stdout, sessionOptions: options });
        session = serverIO.session;
      } else session = new ClaudeBridgeSession(options);
      await session.initialize();
      const turn = await session.sendTurn({
        prompt,
        model: "claude-haiku-5-5",
        poll_quota: false,
        ...(hot ? { turn_id: "synthetic-hot-turn" } : {}),
        mcp_servers: { harness: mcp },
        team_updates_endpoint: `${origin}/team`,
        ...(rollover
          ? { context_handoff: { endpoint: `${origin}/window`, nonce: "fixture", catalog_id: "fixture-catalog" } }
          : {}),
      });
      if (hot) {
        const parked = await Promise.race([
          onPark.promise,
          turn.completion.then(() => {
            throw Error("turn ended without reaching the requested batch hold");
          }),
        ]);
        assert.equal(parked.turn_id, turn.turn_id);
        assert.equal(parked.data.deploy_id, 7);
        const reply = await controlFrame("hot_fence");
        assert.equal(reply.result.fenced, true);
        const fenceIndex = events.findIndex((e) => e.event === "hot_fence");
        assert.ok(fenceIndex > events.indexOf(reply), "RPC reply precedes its fence in real stdout order");
        assert.equal(events[fenceIndex].session_id, parked.session_id);
        assert.equal(events[fenceIndex].turn_id, parked.turn_id);
        await new Promise((resolve) => setTimeout(resolve, 100));
        assert.equal(requests.length, 1, "no model request while parked");
        assert.equal((await controlFrame("hot_release", { line: deployLine })).result.released, true);
        if (wait) finishTool.resolve();
      }
      const summary = await turn.completion;
      assert.deepEqual(failures, []);
      assert.equal(summary.is_error, false);
      assert.equal(queries, rollover ? 2 : 1);
      assert.equal(calls, 1);
      assert.equal(requests.length, 2);
      assert.ok(requests[0].tools.some((t) => t.name === toolName));
      assert.equal(JSON.stringify(requests[0]).includes(marker), false);
      const messages = requests[1].messages;
      if (hot) {
        assert.equal(JSON.stringify(requests[0]).includes(deployLine), false);
        assert.equal(JSON.stringify(messages).split(deployLine).length - 1, 1);
      }
      if (rollover) {
        assert.equal(switched, true);
        assert.ok(JSON.stringify(messages).includes(handoff));
        if (withImages) {
          const images = (req) => req.messages.flatMap((m) => m.content).filter((b) => b.type === "image");
          assert.equal(images(requests[0]).length, 3);
          assert.equal(images(requests[1]).length, 1);
          assert.equal(images(requests[1])[0].source.data, images(requests[0])[0].source.data);
          for (const label of [...origins, ...refs]) assert.equal(JSON.stringify(messages).split(label).length - 1, 1);
        }
        for (const fact of facts) assert.equal(JSON.stringify(messages).split(fact).length - 1, 1);
        assert.ok(!JSON.stringify(messages).includes(toolId), "an old-window tool result is not replayed");
        assert.ok(!JSON.stringify(requests[1].system).includes(marker), "the offer is not in the cached system");
      } else {
        assert.deepEqual(requests[1].system, requests[0].system);
        const toolResultIndex = messages.findIndex(
          (m) =>
            m.role === "user" &&
            Array.isArray(m.content) &&
            m.content.some((b) => b.type === "tool_result" && b.tool_use_id === toolId),
        );
        assert.ok(toolResultIndex >= 0, "The second request must contain the original tool result");
        // Claude 5.5 places PostToolBatch additionalContext after the tool-result message.
        assert.equal(
          JSON.stringify(messages.slice(toolResultIndex + 1)).split(marker).length - 1,
          1,
          "The marker must occur once in the messages after the tool result",
        );
      }
      assert.deepEqual(requests[1].tools, requests[0].tools);
      assert.equal(
        JSON.stringify(messages).split(marker).length - 1,
        1,
        "The marker must not also occur elsewhere in the request messages",
      );
      const nativeFrames = frames
        .map((f) => f.event === "stream_message" && f.data)
        .filter(
          (m) =>
            m &&
            m.type === "stream_event" &&
            m.event?.type === "message_start" &&
            /^msg_minar_[12]$/.test(m.event.message?.id),
        );
      assert.deepEqual(
        nativeFrames.map((x) => x.event.message.id),
        ["msg_minar_1", "msg_minar_2"],
      );
      assert.equal(nativeFrames[1].session_id, summary.session_id);
      assert.equal(nativeFrames[0].session_id === summary.session_id, !rollover);
      assert.deepEqual(operations, [
        { op: rollover ? "offer_window" : "offer", requests: 1 },
        { op: "sent", through: rollover ? 9 : 1, requests: 2 },
      ]);
    } finally {
      finishTool.resolve();
      await session?.stop();
      serverIO?.cleanup();
      lines.close();
      server.closeAllConnections();
      await new Promise((resolve) => server.close(resolve));
      rmSync(cwd, { recursive: true, force: true });
    }
  });
