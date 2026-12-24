import { Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";

/**
 * 顶栏子代理入口。徽标只数运行中的子代理，没有运行中就不显示数字：
 * 一个数字只表达一种意思，和列表顶部的"运行中"一致 / Top-bar entry; the badge counts running
 * children only and hides at zero so it always matches the list's "running" group.
 */
export function SubagentButtons(props: { running: number; total: number; active?: boolean; onOpen: () => void }) {
  const label = () => `子代理：${props.running} 个运行中，共 ${props.total} 个`;
  return (
    <>
      <button
        type="button"
        class={`ledger-btn desktop-only${props.active ? " on" : ""}`}
        aria-pressed={props.active === true}
        aria-label={label()}
        title={label()}
        onClick={() => props.onOpen()}
      >
        <Icon name="agents" />
        <span>子代理</span>
        <Show when={props.running > 0}>
          <span class="count">{props.running}</span>
        </Show>
      </button>
      <button
        type="button"
        class="ledger-btn mobile-only subagent-mobile-btn"
        aria-label={label()}
        title={label()}
        onClick={() => props.onOpen()}
      >
        <Icon name="agents" size={17} />
        <Show when={props.running > 0}>
          <span class="subagent-pill">{props.running}</span>
        </Show>
      </button>
    </>
  );
}
