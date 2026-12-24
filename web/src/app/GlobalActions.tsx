import { type JSX, Show } from "solid-js";
import { Icon } from "../components/Icon.tsx";
import { ThemeSwitcher } from "../components/ThemeSwitcher.tsx";
import type { SystemHealthInfo } from "../features/usage/systemHealth.ts";

/** 侧栏底部：宿主健康条、额度条、设置入口和三主题快速切换器 / Sidebar foot: health dock, quota card, Settings, and 3-theme switcher. */
export function GlobalActions(props: {
  quota?: JSX.Element;
  health?: SystemHealthInfo | null;
  onOpenHealth?: () => void;
  settingsActive?: boolean;
  onSettings: () => void;
}) {
  return (
    <nav class="global-actions" aria-label="全局">
      <Show when={props.health}>
        {(h) => (
          <button
            type="button"
            class={`health-dock severity-${h().dockSeverity}`}
            title={h().blockingReason ?? "点击在右侧检查器查看磁盘与数据库详情"}
            onClick={() => props.onOpenHealth?.()}
          >
            <span class={`health-dot ${h().dockSeverity}`} aria-hidden="true" />
            <span class="truncate mono">{h().dockSummary}</span>
          </button>
        )}
      </Show>
      {props.quota}
      <div class="foot-bar">
        <button
          type="button"
          class={props.settingsActive ? "nav-item foot-btn on" : "nav-item foot-btn"}
          aria-current={props.settingsActive ? "page" : undefined}
          onClick={props.onSettings}
        >
          <Icon name="gear" size={15} />
          <span>设置</span>
        </button>
        <ThemeSwitcher />
      </div>
    </nav>
  );
}
