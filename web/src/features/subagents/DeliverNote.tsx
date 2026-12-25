import { DELIVER_AFTER_TURN_HINT } from "./subagents.ts";

/** The child is done, but its result reaches the parent only when the parent's current turn ends. */
export function DeliverNote() {
  return (
    <div class="subagent-deliver">
      <span>已完成，结果还没送进主会话</span>
      <span class="subagent-deliver-hint" title={DELIVER_AFTER_TURN_HINT}>
        · 结束当前回合后送达
      </span>
    </div>
  );
}
