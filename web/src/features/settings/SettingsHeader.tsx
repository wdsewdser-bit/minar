import { createMemo, For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { t } from "../../i18n/translate.ts";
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
    <header class="settings-heading">
      <div class="settings-heading-main">
        <div class="settings-heading-title-row">
          <h2>{section().title}</h2>
          <Show when={section().advanced}>
            <span class="micro-badge">{t("Advanced")}</span>
          </Show>
        </div>
        <p class="lead">{section().lead}</p>
      </div>
      <label class="settings-search" aria-label={t("Filter the settings")}>
        <Icon name="search" size={14} />
        <input
          type="search"
          placeholder={t("Search for a setting, a switch or a key name…")}
          value={props.query}
          onInput={(e) => props.onQuery(e.currentTarget.value)}
        />
        <Show when={props.query}>
          <button
            type="button"
            class="icon-btn settings-search-clear"
            aria-label={t("Clear the search")}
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
      <div class="settings-search-results" role="region" aria-label={t("Found settings")}>
        <Show
          when={hits().length > 0}
          fallback={<div class="muted">{t("No settings found for “{query}”.", { query: props.query.trim() })}</div>}
        >
          <For each={hits()}>
            {(hit) => (
              <button
                type="button"
                class="settings-search-hit"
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
