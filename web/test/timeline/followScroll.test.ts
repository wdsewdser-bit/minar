import assert from "node:assert/strict";
import test from "node:test";
import { TimelineFollow } from "../../src/features/timeline/followScroll.ts";

test("timeline follows only while the user was already at bottom", () => {
  const follow = new TimelineFollow();
  const view = { scrollTop: 900, scrollHeight: 1000, clientHeight: 100 };
  follow.onScroll(view);
  view.scrollHeight = 1200;
  follow.onGrowth(view);
  assert.equal(view.scrollTop, 1200);
  view.scrollTop = 300;
  follow.onScroll(view);
  view.scrollHeight = 1600;
  follow.onGrowth(view);
  assert.equal(view.scrollTop, 300);
  view.scrollTop = 1500;
  follow.onScroll(view);
  view.scrollHeight = 1800;
  follow.onGrowth(view);
  assert.equal(view.scrollTop, 1800);
});
test("a queued bottom scroll event cannot detach on the next streamed part", () => {
  const follow = new TimelineFollow();
  const view = { scrollTop: 900, scrollHeight: 1000, clientHeight: 100 };
  follow.onScroll(view);
  follow.onGrowth(view);
  view.scrollHeight = 1300;
  follow.onScroll(view);
  assert.equal(follow.following, true);
  view.scrollTop = 250;
  follow.onScroll(view);
  follow.onGrowth(view);
  assert.equal(view.scrollTop, 250);
  // The user returns to the old bottom while a new chunk grows the layout.
  view.scrollTop = 1200;
  view.scrollHeight = 1550;
  follow.onGrowth(view);
  assert.equal(follow.following, true);
  assert.equal(view.scrollTop, 1550);
});
test("a programmatic jump releases bottom-follow even when it moves down toward a stale bottom", () => {
  const follow = new TimelineFollow();
  const view = { scrollTop: 0, scrollHeight: 1000, clientHeight: 100 };
  follow.onGrowth(view);
  view.scrollTop = 1000;
  view.scrollHeight = 3000;
  follow.release();
  view.scrollTop = 880;
  follow.onGrowth(view);
  assert.equal(view.scrollTop, 880);
  view.scrollTop = 2900;
  follow.onScroll(view);
  view.scrollHeight = 3200;
  follow.onGrowth(view);
  assert.equal(view.scrollTop, 3200);
});
test("prepending older history and compensating scrollTop never snaps back to bottom", () => {
  const follow = new TimelineFollow();
  const view = { scrollTop: 1200, scrollHeight: 2000, clientHeight: 800 };
  follow.onScroll(view);
  follow.onGrowth(view);
  assert.equal(follow.following, true);
  // User scrolls up near the top to load older history.
  view.scrollTop = 40;
  follow.onScroll(view);
  assert.equal(follow.following, false);
  // Older history prepends 2000px above and compensates scrollTop past the old bottom (1200).
  view.scrollHeight = 4000;
  follow.adjust(view, 2040, { unfollow: true });
  follow.onScroll(view);
  follow.onGrowth(view);
  assert.equal(follow.following, false);
  assert.equal(view.scrollTop, 2040);
  // Expanding an above-viewport slot compensates scrollTop again without re-attaching.
  view.scrollHeight = 5600;
  follow.adjust(view, 3640);
  follow.onScroll(view);
  follow.onGrowth(view);
  assert.equal(follow.following, false);
  assert.equal(view.scrollTop, 3640);
  // Even without explicit adjust(), a large downward jump far past stale lastBottom does not re-attach.
  const bare = new TimelineFollow();
  const v2 = { scrollTop: 1200, scrollHeight: 2000, clientHeight: 800 };
  bare.onScroll(v2);
  bare.onGrowth(v2);
  v2.scrollTop = 40;
  bare.onScroll(v2);
  v2.scrollHeight = 4500;
  v2.scrollTop = 2540;
  bare.onGrowth(v2);
  assert.equal(bare.following, false);
  assert.equal(v2.scrollTop, 2540);
  // Switching sessions resets follow intent back to bottom.
  follow.reset(view);
  assert.equal(follow.following, true);
});
