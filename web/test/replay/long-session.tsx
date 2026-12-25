import { createSignal } from "solid-js";
import { render } from "solid-js/web";
import { followTimeline } from "../../src/features/timeline/followScroll.ts";
import { MessageList } from "../../src/features/timeline/MessageList.tsx";
import { revealMessage } from "../../src/features/timeline/WindowSlot.tsx";
import type { DurableEvent, SessionView } from "../../src/types.ts";
import "../../src/styles/index.css";

// 300 turns with answers of different lengths. Turn 100 and the last one ran tools; the last one was cut off.
const TURNS = 300;

function runEvents(turn: number, firstSeq: number, entries: [string, Record<string, unknown>][]) {
  return [
    ["input.enqueued", { message_id: `u${turn}`, input_id: `i${turn}` }],
    ["run.started", { input_ids: [`i${turn}`] }],
    ...entries,
  ].map(([type, data], index) => {
    const seq = String(firstSeq + index);
    return {
      event_id: `e${seq}`,
      stream_id: "long",
      seq,
      gseq: seq,
      type,
      event_version: 1,
      at_ms: Number(seq),
      run_id: `r${turn}`,
      data,
    } as DurableEvent;
  });
}
const tool = (call_id: string, name: string, state: string, rationale: string, fields = {}) =>
  ["tool.state", { call_id, name, state, rationale, duration_ms: 420, ...fields }] as [string, Record<string, unknown>];

const session = {
  id: "long",
  session_id: "long",
  title: "长会话",
  created_at_ms: 1,
  updated_at_ms: 2,
  liveBlocks: {},
  messages: Array.from({ length: TURNS }, (_, i) => [
    { message_id: `u${i}`, session_id: "long", role: "user", text: `问题 ${i}`, created_at_ms: i * 10 },
    {
      message_id: `a${i}`,
      session_id: "long",
      role: "assistant",
      run_id: `r${i}`,
      created_at_ms: i * 10 + 1,
      text: `回答 ${i}\n\n${"这是一段用来撑开高度的说明文字。".repeat(1 + (i % 7) * 3)}`,
    },
  ])
    .flat()
    .slice(0, -1),
  events: [
    ...runEvents(100, 1, [
      tool("m1", "read", "completed", "中段读取"),
      tool("m2", "grep", "completed", "中段搜索"),
      ["message.part", { message_id: "a100", kind: "text", text: "中段回答" }],
      ["run.finished", { status: "completed" }],
    ]),
    ...runEvents(TURNS - 1, 11, [
      tool("c1", "read", "completed", "读 Messages.tsx"),
      tool("c2", "grep", "completed", "查找 WindowSlot"),
      tool("c3", "bash", "failed", "跑测试", { error: "1 failed" }),
      tool("c4", "edit", "completed", "修正断言"),
      ["message.part", { message_id: "a299", kind: "text", text: "已经改好大部分，剩下的说明写到一半" }],
      ["run.finished", { status: "succeeded", reason: "truncated", truncation: "max_tokens" }],
    ]),
  ],
} as unknown as SessionView;

const [view, setView] = createSignal(session);
const [finding, setFinding] = createSignal(false);
let appended = 0;
const probe = {
  continues: 0,
  setFinding,
  appendTurn() {
    const n = ++appended;
    const at = { session_id: "long", created_at_ms: 100_000 + n };
    setView(
      (prev) =>
        ({
          ...prev,
          messages: [
            ...prev.messages,
            { ...at, message_id: `nu${n}`, role: "user", text: `追加 ${n}` },
            { ...at, message_id: `na${n}`, role: "assistant", run_id: `nr${n}`, text: "新内容。".repeat(80) },
          ],
        }) as SessionView,
    );
  },
  /** Tag of the element that a jump shows, which has to be the message and not its placeholder. */
  reveal(id: string) {
    const element = revealMessage(document.querySelector("#long-scroll")!, id);
    return element && element.tagName + (element.classList.contains("msg-slot-idle") ? ":idle" : "");
  },
};
Object.assign(window, { probe });

render(
  () => (
    <div class="chat-col" style={{ height: "100vh", display: "flex", "flex-direction": "column" }}>
      <div
        class="messages-scroll"
        id="long-scroll"
        ref={(scroller) =>
          queueMicrotask(() => {
            const content = scroller.firstElementChild as HTMLElement | null;
            if (content) followTimeline(scroller, content);
          })
        }
      >
        <div class="timeline-content col">
          <MessageList
            finding={finding()}
            onCloseFind={() => setFinding(false)}
            session={view()}
            live={[]}
            waiting={null}
            noProvider={false}
            unsupported={() => true}
            onConfigure={() => {}}
            onPin={() => {}}
            onRevert={() => {}}
            onLoadFull={() => {}}
            onSkipPrefetch={async () => undefined}
            onFeedback={() => {}}
            onContinue={() => {
              probe.continues++;
            }}
          />
        </div>
      </div>
    </div>
  ),
  document.getElementById("root")!,
);
