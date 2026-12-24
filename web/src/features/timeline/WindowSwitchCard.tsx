import { createSignal, Show } from "solid-js";

export function WindowSwitchCard(props: { detail: string }) {
  const [open, setOpen] = createSignal(false);
  return (
    <div class="window-switch handoff-sep" role="note">
      <div class="handoff-line">
        <button type="button" class="handoff-pill" aria-expanded={open()} onClick={() => setOpen((v) => !v)}>
          <b>上下文换窗</b>
          <Show when={props.detail}>
            <span class="muted">{props.detail}</span>
          </Show>
          <span class="handoff-caret">{open() ? "收起 ▴" : "详情 ▾"}</span>
        </button>
      </div>
      <Show when={open()}>
        <div class="handoff-detail open">
          <div>
            <div class="hd-k">换窗说明</div>
            <div class="hd-v">{props.detail || "已自动折叠早期上下文并继承当前任务与结构化记忆"}</div>
          </div>
          <div>
            <div class="hd-k">历史消息</div>
            <div class="hd-v">页面完整保留可浏览，右侧上下文面板可查看当前窗口构成</div>
          </div>
        </div>
      </Show>
    </div>
  );
}
