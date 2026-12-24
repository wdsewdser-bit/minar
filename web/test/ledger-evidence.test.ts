import assert from "node:assert/strict";
import test from "node:test";
import { citations, type EvidenceView, evidenceViewer } from "../src/ledgerEvidence.ts";
import { buildLedgerModel, ledgerItems } from "../src/ledgerView.ts";

test("only attested primary and bridge references become clickable, never list indices or child notes", () => {
  const content = JSON.stringify({ task_id: "t", title: "决定", evidence: [7, 8, 8, 0, "09", 9223372036854770000] });
  const main = ledgerItems([
    {
      note_id: "inline",
      session_id: "s",
      kind: "decision",
      content,
      evidence_seq: "987654321234567890",
      source: "inline_note",
      is_pinned: false,
    },
    {
      note_id: "bridge-ledger-a",
      session_id: "s",
      kind: "progress",
      content,
      evidence_seq: "7",
      source: "user_rpc",
      is_pinned: false,
    },
  ]);
  const [task] = buildLedgerModel(main).open;
  assert.deepEqual(citations(task.decisions[0]), [{ seq: "987654321234567890", readable: true }]);
  assert.deepEqual(citations(task.latest), [
    { seq: "7", readable: true },
    { seq: "8", readable: true },
  ]);
  assert.ok(citations({ ...task.latest, unverified: true }).every((ref) => !ref.readable));
  assert.deepEqual(citations({ ...task.latest, evidenceSeq: "9" }), [{ seq: "9", readable: true }]);
  const [child] = buildLedgerModel([{ seq: "22", content }]).open;
  assert.deepEqual(citations(child.latest), [
    { seq: "7", readable: false },
    { seq: "8", readable: false },
  ]);
  const [loose] = buildLedgerModel([{ seq: "12", content: "决定", noteId: "real", evidenceSeq: "99" }]).loose;
  assert.deepEqual(citations(loose), [{ seq: "99", readable: true }]);
  assert.deepEqual(citations({ ...loose, evidenceSeq: undefined }), []);
});

const address = { session_id: "session", note_id: "bridge-ledger-id", seq: "1234" };
const response = { seq: address.seq, status: "available", at_ms: 1700000000000, archived: true };

test("receipt shows provenance and folded status, never a body or an error dump", async () => {
  let current: EvidenceView | undefined;
  const viewer = evidenceViewer((view) => {
    current = view;
  });
  let calls = 0;
  assert.equal(current, undefined);
  await viewer.open(async (params) => {
    calls++;
    assert.deepEqual(params, address);
    return {
      ...response,
      kind: "tool",
      tool_name: "run_code",
      state: "completed",
      text: "private",
      output: "private",
      input: "private",
    };
  }, address);
  assert.equal(calls, 1);
  assert.match(current!.title, /run_code · 已完成/);
  assert.match(current!.meta!, /已折叠或回退/);
  assert.doesNotMatch(JSON.stringify(current), /private/);
  await viewer.open(async () => {
    throw new Error("private");
  }, address);
  assert.match(current!.title, /读取失败/);
  assert.doesNotMatch(JSON.stringify(current), /private/);
});

test("shows truncated source and separate unavailable states; rejects mismatched seq and hidden kinds", async () => {
  let current: EvidenceView | undefined;
  const viewer = evidenceViewer((view) => {
    current = view;
  });
  await viewer.open(
    async () => ({ ...response, kind: "user", text: "决定", display_seq: "1", truncated: true }),
    address,
  );
  assert.equal(current?.text, "决定");
  assert.match(current!.meta!, /原始输入 #1.*仅显示开头/);
  for (const [status, label] of [
    ["missing", "找不到"],
    ["evicted", "已清理"],
    ["unsupported", "安全"],
    ["unverified", "无法核实"],
  ]) {
    await viewer.open(async () => ({ ...response, status, text: "private" }), address);
    assert.ok(current!.title.includes(label));
    assert.equal(current?.text, undefined);
  }
  for (const invalid of [{ kind: "system" }, { kind: "assistant", seq: "2" }]) {
    await viewer.open(async () => ({ ...response, ...invalid, text: "private" }), address);
    assert.equal(current?.text, undefined);
  }
});

test("rapid changes, close and session disposal discard stale responses", async () => {
  let current: EvidenceView | undefined;
  const viewer = evidenceViewer((view) => {
    current = view;
  });
  let deliver!: (value: unknown) => void;
  const slow = () =>
    new Promise((resolve) => {
      deliver = resolve;
    });
  const pending = viewer.open(slow, address);
  assert.ok(current?.loading);
  await viewer.open(async () => ({ ...response, seq: "1235", kind: "assistant", text: "新答案" }), {
    ...address,
    seq: "1235",
  });
  deliver({ ...response, kind: "assistant", text: "旧答案" });
  await pending;
  assert.equal(current?.text, "新答案");
  const closed = viewer.open(slow, address);
  viewer.close();
  deliver({ ...response, kind: "assistant", text: "旧答案" });
  await closed;
  assert.equal(current, undefined);
});

test("the rendered main ledger advertises evidence on demand only; older servers keep plain references", async () => {
  const { createServer } = await import("./viteServer.ts");
  const { default: solid } = await import("vite-plugin-solid");
  const { renderToString } = await import("solid-js/web");
  const vite = await createServer({
    configFile: false,
    plugins: [solid({ ssr: true })],
    server: { middlewareMode: true, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
    appType: "custom",
  });
  try {
    const { LedgerPanel } = await vite.ssrLoadModule("/src/Ledger.tsx");
    const note = {
      session_id: "s",
      task_key: "t",
      kind: "decision",
      is_pinned: false,
      status: "active",
      source: "inline_note",
    };
    const session = {
      session_id: "s",
      pinnedItems: [],
      ledgerNotes: [
        { ...note, note_id: "old", content: "旧决定", evidence_seq: "2" },
        {
          ...note,
          note_id: "bridge-ledger-a",
          content: JSON.stringify({ task_id: "t", title: "任务", text: "最新", evidence: [7, 8] }),
          evidence_seq: "7",
          source: "user_rpc",
        },
        { ...note, note_id: "loose", task_key: undefined, content: "其他笔记", evidence_seq: "12" },
      ],
    };
    let calls = 0;
    const readEvidence = async () => {
      calls++;
    };
    const html = renderToString(() => LedgerPanel({ session, readEvidence }));
    for (const seq of ["2", "7", "8", "12"]) assert.ok(html.includes('aria-label="查看证据 #' + seq + '"'), html);
    assert.equal(calls, 0);
    const old = renderToString(() => LedgerPanel({ session })).replace(/<!--.*?-->/g, "");
    assert.match(old, /#8/);
    assert.doesNotMatch(old, /查看证据/);
  } finally {
    await vite.close();
  }
});
