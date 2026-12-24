import assert from "node:assert/strict";

const base = "http://127.0.0.1:" + (process.env.AGY_GW_PORT ?? 8790) + "/v1beta/models/gemini-4-hydrogen:";
const user = (text) => ({ role: "user", parts: [{ text }] });
const initial = [user("Call the probe tool with value 815. After the result, tell me its value in one sentence.")];
const tools = [
  {
    functionDeclarations: [
      {
        name: "probe",
        description: "Returns a value without side effects",
        parametersJsonSchema: {
          $schema: "https://json-schema.org/draft/2020-12/schema",
          type: "object",
          properties: { value: { type: "integer" } },
          required: ["value"],
        },
      },
    ],
  },
];
async function request(stream, body) {
  const r = await fetch(base + (stream ? "streamGenerateContent?alt=sse" : "generateContent"), {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ generationConfig: { thinkingConfig: { thinkingLevel: "LOW" } }, ...body }),
    signal: AbortSignal.timeout(35000),
  });
  const raw = await r.text();
  assert.equal(r.status, 200, raw.slice(0, 1600));
  return stream
    ? raw
        .split("\n")
        .filter((s) => s.startsWith("data: "))
        .map((s) => JSON.parse(s.slice(6)))
    : [JSON.parse(raw)];
}
const first = await request(true, { contents: initial, tools, toolConfig: { functionCallingConfig: { mode: "ANY" } } });
assert.ok(first.every((x) => !x.error && !x.response));
const parts = first.flatMap((x) => x.candidates?.[0]?.content?.parts ?? []);
const call = parts.find((p) => p.functionCall);
assert.ok(call?.thoughtSignature, "Expected an upstream part-level thoughtSignature");
console.log(
  JSON.stringify({
    stream: "ok",
    functionCall: call.functionCall,
    signatureLength: call.thoughtSignature.length,
    usage: first.findLast((x) => x.usageMetadata)?.usageMetadata,
  }),
);
const { id, name } = call.functionCall;
const second = await request(false, {
  contents: [
    ...initial,
    { role: "model", parts },
    { role: "user", parts: [{ functionResponse: { id, name, response: { value: 815 } } }] },
  ],
  tools,
});
assert.ok(second[0].usageMetadata);
console.log(
  JSON.stringify({
    json: "ok",
    usage: second[0].usageMetadata,
    text: second[0].candidates?.[0]?.content?.parts
      ?.filter((x) => !x.thought)
      .map((x) => x.text)
      .join(""),
  }),
);
if (process.argv.includes("--audit")) {
  const fs = await import("node:fs/promises"),
    path = await import("node:path");
  const dir = process.env.AGY_GW_STATE;
  const catalog = JSON.parse(await fs.readFile(path.join(dir, "exported-compact-2.json"), "utf8"));
  const declarations = catalog.tools.map(({ parameters, ...d }) => ({ ...d, parametersJsonSchema: parameters }));
  declarations.push({
    name: "synthetic_edge_schema",
    description: "Synthetic compatibility control; do not call.",
    parametersJsonSchema: {
      type: "object",
      properties: { url: { $ref: "#/$defs/url" }, choice: { type: ["string", "null"] }, kind: { const: "fixed" } },
      $defs: { url: { type: "string", format: "uri" } },
    },
  });
  const check = await request(false, {
    contents: [
      user(
        "Call run_code with code return 815; and rationale Read-only compatibility probe. Do not call any other tool.",
      ),
    ],
    tools: [{ functionDeclarations: declarations }],
    toolConfig: { functionCallingConfig: { mode: "ANY", allowedFunctionNames: ["run_code"] } },
  });
  assert.ok(check[0].candidates?.[0]?.content?.parts?.some((p) => p.functionCall?.name === "run_code"));
  console.log(
    JSON.stringify({
      schema: "real compact_2 plus synthetic edge schema accepted",
      tools: declarations.map((d) => d.name),
    }),
  );
  const logName = (await fs.readdir(dir)).find((n) => n.endsWith(".out.log"));
  const rows = async () =>
    (await fs.readFile(path.join(dir, logName), "utf8"))
      .split("\n")
      .filter((l) => l.startsWith("{"))
      .map(JSON.parse);
  const idSet = new Set((await rows()).map((r) => r.id));
  const controller = new AbortController();
  const abandoned = fetch(base + "streamGenerateContent?alt=sse", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ contents: [user("Write 100 short sentences about musical instruments.")] }),
    signal: controller.signal,
  })
    .then((r) => r.text())
    .catch((e) => e.name);
  const sleep = (ms) => new Promise((ok) => setTimeout(ok, ms));
  const pick = async (cb) => {
    for (let i = 0; i < 240; i++) {
      const r = (await rows()).find(cb);
      if (r) return r;
      await sleep(40);
    }
    throw Error("Expected diagnostic event not found");
  };
  const agy = await pick((r) => !idSet.has(r.id) && r.event === "agy_spawn");
  await pick((r) => r.id === agy.id && r.stream === true);
  controller.abort();
  assert.equal(await abandoned, "AbortError");
  const cancelled = await pick((r) => r.id === agy.id && r.code === "CLIENT_DISCONNECTED");
  const exited = await pick((r) => r.id === agy.id && r.event === "agy_exit");
  assert.equal(agy.pid, exited.pid);
  console.log(
    JSON.stringify({ cancellation: "ok", pid: agy.pid, killMs: Date.parse(exited.time) - Date.parse(cancelled.time) }),
  );
}
