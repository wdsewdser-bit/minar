import { For, type JSX, Show } from "solid-js";
import { Icon, type IconName } from "./Icon.tsx";
import { type Placement, Popover } from "./Popover.tsx";

export interface MenuItem {
  label: string;
  icon?: IconName;
  danger?: boolean;
  disabled?: boolean;
  hint?: string;
  onSelect: () => void;
}

/** ⋯ 菜单：菜单项是真正的按钮，键盘上下键可切换 / Kebab menu with real buttons and arrow-key navigation. */
export function MoreMenu(props: {
  items: MenuItem[];
  ariaLabel: string;
  triggerClass?: string;
  placement?: Placement;
  label?: JSX.Element;
}) {
  return (
    <Popover
      role="menu"
      ariaLabel={props.ariaLabel}
      title={props.ariaLabel}
      triggerClass={props.triggerClass ?? "icon-btn more-btn"}
      placement={props.placement ?? "bottom-end"}
      width={200}
      label={props.label ?? <Icon name="more" />}
    >
      {(close) => (
        <div class="menu" role="menu" aria-label={props.ariaLabel}>
          <For each={props.items}>
            {(item) => (
              <>
                <Show when={item.danger}>
                  <hr />
                </Show>
                <button
                  type="button"
                  role="menuitem"
                  class={item.danger ? "menu-item danger" : "menu-item"}
                  disabled={item.disabled}
                  title={item.hint}
                  onClick={() => {
                    close();
                    item.onSelect();
                  }}
                >
                  <Show when={item.icon}>
                    <Icon name={item.icon!} size={15} />
                  </Show>
                  <span>{item.label}</span>
                  <Show when={item.hint && item.disabled}>
                    <small class="menu-hint">{item.hint}</small>
                  </Show>
                </button>
              </>
            )}
          </For>
        </div>
      )}
    </Popover>
  );
}
