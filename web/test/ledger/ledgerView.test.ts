import assert from "node:assert/strict";
import test from "node:test";
import {
  buildLedgerModel,
  ledgerItems,
  previewCount,
  recordLine,
  segmentText,
} from "../../src/features/ledger/ledgerView.ts";
import type { LedgerNote } from "../../src/types.ts";

const compact = (value: string) => value.replace(/\s+/g, "");
const rebuilt = (value: string) =>
  compact(
    segmentText(value)
      .map((block) => (block.label ?? "") + block.text)
      .join(""),
  );

const note = (i: number, over: Partial<LedgerNote>): LedgerNote => ({
  note_id: "n" + i,
  session_id: "ses",
  kind: "note",
  content: "x" + i,
  is_pinned: false,
  source: "model",
  ...over,
});

test("segmentation keeps every character and only moves whitespace", () => {
  const samples = [
    "架构: 把渲染和逻辑拆开。Decision: 用固定步长 1/60；输入走事件队列。风险：低。",
    "06:55 开始跑构建，日志在 D:\\a\\b.log。http://127.0.0.1:1/x 可访问；127.0.0.1:8787 是正式服务。",
    "第一阶段 → 第二阶段 → 第三阶段。完成。",
    "Fix applied. Tests pass! Next: ship it? yes. decision : keep going.",
    "他说“好了。”然后走了。（备注；其余不变）\n\n  缩进行  \r\n下一行",
    "长".repeat(400) + "。" + "短。".repeat(40),
    "Decision:",
    "   ",
    "",
  ];
  for (const sample of samples) assert.equal(rebuilt(sample), compact(sample), JSON.stringify(sample));
});

test("decisions, labels and arrow plans get their own blocks; times and addresses are not labels", () => {
  const blocks = segmentText("架构: 把渲染和逻辑拆开。Decision: 用固定步长。");
  assert.deepEqual(blocks, [
    { kind: "p", label: "架构:", text: "把渲染和逻辑拆开。" },
    { kind: "decision", label: "Decision:", text: "用固定步长。" },
  ]);
  for (const plain of [
    "06:55 开始。",
    "127.0.0.1:8787 是正式服务。",
    "localhost:5173 被占用。",
    "C:\\work 里有日志。",
    "http://example.test/a 可访问。",
  ]) {
    assert.deepEqual(segmentText(plain), [{ kind: "p", text: plain }], plain);
  }
  assert.deepEqual(
    segmentText("读取配置 → 生成场景 → 导出结果。").map((block) => block.text),
    ["读取配置", "→ 生成场景", "→ 导出结果。"],
  );
  assert.ok(segmentText("一句话说明。".repeat(30)).length > 2, "long prose is broken into paragraphs");
});

test("tasks group by id; open ones stay visible with their older decisions and flagged records", () => {
  const model = buildLedgerModel(
    ledgerItems([
      note(1, { task_key: "t1", status: "active", content: "Decision: 用方案甲。" }),
      note(2, { task_key: "t2", status: "active", content: "started" }),
      note(3, { task_key: "t1", status: "active", content: "钉住的进展", is_pinned: true }),
      note(4, { content: "零散一" }),
      note(5, { task_key: "t1", status: "blocked", content: "to be checked", evidence_status: "unverified" }),
      note(6, { task_key: "t2", status: "done", content: "done" }),
      note(7, {
        task_key: "t1",
        status: "active",
        content: JSON.stringify({
          task_id: "t1",
          title: "任务一",
          status: "active",
          text: "newest",
          next_step: "跑测试",
        }),
      }),
      note(8, { content: "零散二" }),
    ]),
  );
  assert.deepEqual(
    model.open.map((card) => card.id),
    ["t1"],
  );
  assert.deepEqual(
    model.closed.map((card) => card.id),
    ["t2"],
  );
  const [task] = model.open;
  assert.equal(task.title, "任务一");
  assert.equal(task.status, "active");
  assert.equal(task.latest.text, "newest");
  assert.equal(task.latest.entry?.next_step, "跑测试");
  assert.deepEqual(
    task.history.map((record) => record.noteId),
    ["n5", "n3", "n1"],
  );
  assert.deepEqual(
    task.decisions.map((record) => record.noteId),
    ["n1"],
  );
  assert.deepEqual(
    task.flagged.map((record) => record.noteId),
    ["n5", "n3"],
  );
  assert.deepEqual(
    model.loose.map((record) => record.noteId),
    ["n8", "n4"],
    "notes without a task are listed one by one",
  );
  assert.equal(recordLine(task.decisions[0]), "Decision: 用方案甲。");
});

test("collapsed long text shows about the requested amount", () => {
  const blocks = segmentText(["甲".repeat(60) + "。", "乙".repeat(60) + "。", "丙".repeat(60) + "。"].join("\n"));
  assert.equal(blocks.length, 3);
  assert.equal(previewCount(blocks, 100), 2);
  assert.equal(previewCount(blocks, 1000), 3);
});
