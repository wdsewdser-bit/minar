import { createMemo, For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { SETTINGS_SECTIONS, type SettingsSection, searchSettings } from "./settingsIndex.ts";

interface SearchProps {
  section: SettingsSection;
  query: string;
  onQuery: (query: string) => void;
}

/** What the section is about, and the search over all settings. */
export function SettingsHeader(props: SearchProps) {
  const section = () => SETTINGS_SECTIONS.find((item) => item.id === props.section)!;
  return (
    <header class="settings-heading sv2-heading">
      <div class="sv2-heading-main">
        <div class="sv2-heading-title-row">
          <h2>{section().title}</h2>
          <Show when={section().advanced}>
            <span class="micro-badge">高级</span>
          </Show>
        </div>
        <p class="lead">{section().lead}</p>
      </div>
      <label class="sv2-search" aria-label="筛选设置项">
        <Icon name="search" size={14} />
        <input
          type="search"
          placeholder="快速搜索设置项、开关或键名…"
          value={props.query}
          onInput={(e) => props.onQuery(e.currentTarget.value)}
        />
        <Show when={props.query}>
          <button
            type="button"
            class="icon-btn sv2-search-clear"
            aria-label="清空搜索"
            onClick={() => props.onQuery("")}
          >
            <Icon name="close" size={13} />
          </button>
        </Show>
      </label>
    </header>
  );
}

/** Leads to the section of a setting. The section "advanced" filters its own rows instead. */
export function SettingsSearchResults(props: SearchProps & { onSection: (section: SettingsSection) => void }) {
  const hits = createMemo(() => searchSettings(props.query));
  return (
    <Show when={props.query.trim() && props.section !== "advanced"}>
      <div class="sv2-search-results" role="region" aria-label="设置搜索结果">
        <Show
          when={hits().length > 0}
          fallback={
            <div class="muted" style={{ "font-size": "12.5px" }}>
              未找到与「{props.query.trim()}」相关的设置项。
            </div>
          }
        >
          <For each={hits()}>
            {(hit) => (
              <button
                type="button"
                class="sv2-search-hit"
                onClick={() => {
                  props.onSection(hit.section);
                  if (hit.section !== "advanced") props.onQuery("");
                }}
              >
                <span>{hit.label}</span>
                <span class="micro-badge">{hit.sub}</span>
              </button>
            )}
          </For>
        </Show>
      </div>
    </Show>
  );
}
