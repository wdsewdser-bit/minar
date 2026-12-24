import assert from "node:assert/strict";
import { test } from "node:test";
import { listHighlight } from "../../src/components/listHighlight.ts";
import { computePopoverStyle, popoverInteractions } from "../../src/components/popoverPosition.ts";

function setup(explicitDismissal: boolean) {
  const trigger = new EventTarget(),
    panel = new EventTarget(),
    other = new EventTarget(),
    page = new EventTarget();
  let open = false,
    moves = 0;
  const focusRestored: boolean[] = [];
  const actions = popoverInteractions({
    isOpen: () => open,
    open: () => {
      open = true;
    },
    close: (restore) => {
      open = false;
      focusRestored.push(restore);
    },
    contains: (target) => target === panel || target === trigger,
    isInPanel: (target) => target === panel,
    movesTrigger: (target) => target === page,
    reposition: () => {
      moves++;
    },
    explicitDismissal: () => explicitDismissal,
  });
  return { trigger, panel, other, page, actions, focusRestored, open: () => open, moves: () => moves };
}

test("model capsule toggles on click; inside clicks and viewport changes do not dismiss it", () => {
  const p = setup(true);
  assert.equal(p.open(), false);
  p.actions.toggle();
  assert.equal(p.open(), true);
  p.actions.outside(p.panel); // model/effort selection within the panel
  p.actions.viewport(p.panel); // scrolling the model list
  p.actions.viewport(p.other); // layout change or page scroll
  assert.equal(p.moves(), 1);
  assert.equal(p.open(), true);
  p.actions.outside(p.trigger);
  p.actions.toggle();
  assert.equal(p.open(), false);
  assert.deepEqual(p.focusRestored, [true]);
});

test("model capsule closes on outside click or Esc, restoring focus only for Esc", () => {
  const p = setup(true);
  p.actions.toggle();
  p.actions.outside(p.other);
  assert.equal(p.open(), false);
  p.actions.toggle();
  assert.equal(p.actions.escape(), true);
  assert.equal(p.open(), false);
  assert.equal(p.actions.escape(), false);
  assert.deepEqual(p.focusRestored, [false, true]);
});

test("shared popovers close only when a viewport change moves their trigger", () => {
  const p = setup(false);
  p.actions.toggle();
  p.actions.viewport(p.other); // streaming output scrolls the chat behind a composer menu
  assert.equal(p.open(), true);
  p.actions.viewport(p.page); // window resize, or a scroller that holds the trigger
  assert.equal(p.open(), false);
  assert.equal(p.moves(), 0);
});

test("model list highlight follows mouse, stays consistent with arrow keys, and clears or falls back on leave", () => {
  const keys = ["anthropic\u0001haiku-5.5", "anthropic\u0001sonnet-4", "openai\u0001gpt-5"];
  const h = listHighlight();

  // 打开弹窗时不预设常驻高亮项
  assert.equal(h.active(keys), null);

  // 悬停高亮跟随鼠标
  h.hover(keys[1]);
  assert.equal(h.active(keys), keys[1]);
  h.hover(keys[2]);
  assert.equal(h.active(keys), keys[2]);

  // 鼠标移出列表且之前未用键盘时，不显示高亮
  h.leave();
  assert.equal(h.active(keys), null);

  // 键盘上下键从当前活动项继续移动，最后一次操作为准
  h.hover(keys[1]);
  assert.equal(h.active(keys), keys[1]);
  assert.equal(h.move(keys, 1), keys[2]);
  assert.equal(h.active(keys), keys[2]);

  // 鼠标再次移入另一项，覆盖键盘高亮
  h.hover(keys[0]);
  assert.equal(h.active(keys), keys[0]);

  // 鼠标移出列表后回到最近的键盘活动项
  h.leave();
  assert.equal(h.active(keys), keys[2]);

  // 向上键正常回绕；搜索过滤掉当前活动项时不返回无效 key
  assert.equal(h.move(keys, -1), keys[1]);
  assert.equal(h.active([keys[0], keys[2]]), null);
});

test("computePopoverStyle positions below trigger and auto-flips upward when bottom space is cramped", () => {
  const below = computePopoverStyle(
    { top: 240, bottom: 284, left: 320, right: 364 },
    { width: 390, height: 844 },
    { placement: "bottom-end", width: 200 },
  );
  assert.equal(below.position, "fixed");
  assert.equal(below.top, "290px");
  assert.equal(below.bottom, undefined);
  assert.equal(below.left, "164px");

  const flippedUp = computePopoverStyle(
    { top: 720, bottom: 764, left: 16, right: 60 },
    { width: 390, height: 844 },
    { placement: "bottom-start", width: 200 },
  );
  assert.equal(flippedUp.top, undefined);
  assert.equal(flippedUp.bottom, "130px");
  assert.equal(flippedUp.left, "16px");
});
