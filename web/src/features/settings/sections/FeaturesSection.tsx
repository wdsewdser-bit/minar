import { createMemo, For, type JSX, Show } from "solid-js";
import { LoadError } from "../../../components/LoadError.tsx";
import { Select, type SelectOption } from "../../../components/Select.tsx";
import { NumberRow, SettingsCard, SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import { t } from "../../../i18n/translate.ts";
import { validateHandoffThresholds } from "../../../state/features.ts";
import type { HarnessFeatures, ModelPoolItem, PictureStyle } from "../../../types.ts";
import { modelLabel } from "../../providers/providerStatus.ts";
import { CacheKeepaliveCard } from "../cards/CacheKeepaliveCard.tsx";
import type { FeatureDraft } from "../drafts/createFeatureDraft.ts";
import type { KeepaliveDraft } from "../drafts/createKeepaliveDraft.ts";
import type { SessionOverrideDraft } from "../drafts/createSessionOverrideDraft.ts";
import type { TokenLimitDraft } from "../drafts/createTokenLimitDraft.ts";
import { FEATURE_CATEGORIES, FEATURE_FLAGS_META, type FeatureCategory } from "../featureMeta.ts";
import { type SettingsRowId, showsFlag, showsRow } from "../settingsIndex.ts";

interface CardProps {
  /** Only the rows that match it are shown. */
  query: string;
  features: FeatureDraft;
}

export interface FeaturesSectionProps extends CardProps {
  contextWindow: TokenLimitDraft;
  maxOutput: TokenLimitDraft;
  overrides: SessionOverrideDraft;
  keepalive: KeepaliveDraft;
  models: ModelPoolItem[];
  saving: boolean;
}

/** The rows of a card that are no switch, by their names in the search. */
const OTHER_ROWS: Record<FeatureCategory, readonly SettingsRowId[]> = {
  context: ["global_context_window", "default_max_output_tokens", "handoff_percent", "image_ttl_turns"],
  tooling: ["tool_surface_mode"],
  routing: ["anti_slump_mode"],
  subagents: ["session_subagents"],
  experimental: ["text_picture_models"],
};

const flagsOf = (category: FeatureCategory, query: string) =>
  FEATURE_FLAGS_META.filter((flag) => flag.category === category && showsFlag(query, flag));
const showsCard = (category: FeatureCategory, query: string) =>
  flagsOf(category, query).length > 0 || OTHER_ROWS[category].some((row) => showsRow(query, row));

function FeatureCard(props: { category: FeatureCategory; query: string; children: JSX.Element }) {
  const meta = () => FEATURE_CATEGORIES.find(({ id }) => id === props.category)!;
  return (
    <Show when={showsCard(props.category, props.query)}>
      <SettingsCard title={meta().title} sub={meta().sub}>
        <div class="settings-card-body">{props.children}</div>
      </SettingsCard>
    </Show>
  );
}

function FlagRows(props: CardProps & { category: FeatureCategory }) {
  return (
    <For
      each={flagsOf(props.category, props.query).filter(
        // Without pictures there is nothing to choose here.
        (flag) => flag.key !== "program_pictures" || props.features.current().text_pictures,
      )}
    >
      {(flag) => (
        <SettingsRow
          title={
            <span class="settings-row-title">
              <span>{flag.name}</span>
              <Show when={flag.group === "experimental"}>
                <span class="micro-badge">{t("experiment")}</span>
              </Show>
            </span>
          }
          desc={flag.about}
          note={
            <Show when={flag.key === "enable_tier2_preflight" && !props.features.current().enable_silent_preflight}>
              <div class="row-d warn-text">{t("Works only when “Silent syntax check after writing” above is on.")}</div>
            </Show>
          }
        >
          <Toggle
            label={flag.name}
            disabled={props.features.unsupported()}
            checked={Boolean(props.features.current()[flag.key])}
            onChange={(v) => props.features.edit({ [flag.key]: v })}
          />
        </SettingsRow>
      )}
    </For>
  );
}

function TokenLimitRow(props: { limit: TokenLimitDraft; desc: string; placeholder: string; disabled: boolean }) {
  return (
    <SettingsRow title={props.limit.label} desc={props.desc}>
      <div class="settings-window">
        <input
          class="ctx-win-input"
          type="text"
          aria-label={props.limit.label}
          placeholder={props.placeholder}
          disabled={props.disabled}
          value={props.limit.text()}
          onInput={(e) => props.limit.setText(e.currentTarget.value)}
        />
        <Show when={props.limit.error()}>
          <div class="inline-alert" role="alert">
            {props.limit.error()}
          </div>
        </Show>
      </div>
    </SettingsRow>
  );
}

/** A percentage that the channel decides while the field is empty. */
function PercentRow(props: {
  features: FeatureDraft;
  feature: "handoff_soft_remind_percent" | "handoff_force_percent";
  title: string;
  desc: string;
  min: number;
  max: number;
  note?: JSX.Element;
}) {
  const value = () => props.features.current()[props.feature];
  const read = (text: string) => {
    const number = Number(text);
    return text.trim() && Number.isFinite(number) ? Math.floor(number) : null;
  };
  return (
    <SettingsRow title={props.title} desc={props.desc} note={props.note}>
      <div class="settings-num-inline">
        <input
          class="num"
          type="number"
          min={props.min}
          max={props.max}
          step="1"
          aria-label={props.title}
          placeholder={t("Automatic")}
          disabled={props.features.unsupported()}
          value={value() ?? ""}
          onInput={(e) => props.features.edit({ [props.feature]: read(e.currentTarget.value) })}
        />
        <Show when={value() !== null}>
          <button
            type="button"
            class="btn-ghost btn-sm"
            disabled={props.features.unsupported()}
            onClick={() => props.features.edit({ [props.feature]: null })}
          >
            {t("Automatic")}
          </button>
        </Show>
      </div>
    </SettingsRow>
  );
}

function ContextCard(props: FeaturesSectionProps) {
  const locked = () => props.features.unsupported();
  const thresholdError = () => {
    const { handoff_soft_remind_percent, handoff_force_percent } = props.features.current();
    return validateHandoffThresholds(handoff_soft_remind_percent, handoff_force_percent);
  };
  return (
    <FeatureCard category="context" query={props.query}>
      <Show when={showsRow(props.query, "global_context_window")}>
        <TokenLimitRow
          limit={props.contextWindow}
          desc={t(
            "Counts where neither the provider nor the model has a limit of its own. A k at the end is fine, empty = 256k.",
          )}
          placeholder={t("256k by default")}
          disabled={locked()}
        />
      </Show>
      <Show when={props.maxOutput.available() && showsRow(props.query, "default_max_output_tokens")}>
        <TokenLimitRow
          limit={props.maxOutput}
          desc={t(
            "Longest answer of a model that does not name its own limit. A k at the end is fine, empty = the standard of the system.",
          )}
          placeholder={t("automatic")}
          disabled={locked()}
        />
      </Show>
      <Show when={showsRow(props.query, "handoff_percent")}>
        <PercentRow
          features={props.features}
          feature="handoff_soft_remind_percent"
          title={t("Reminder before a new window (%)")}
          desc={t(
            "When the context is this full, the assistant is told between two turns to get ready for a new window (10–95). Empty = the channel decides: 75% for Claude, 65% for the others.",
          )}
          min={10}
          max={95}
        />
        <PercentRow
          features={props.features}
          feature="handoff_force_percent"
          title={t("Automatic new window (%)")}
          desc={t(
            "When the context is this full, the ledger must be brought up to date and a new window starts (15–99, above the reminder). Empty = the channel decides: 90% for Claude, 75% for the others.",
          )}
          min={15}
          max={99}
          note={
            <Show when={thresholdError()}>
              {(error) => (
                <div class="inline-alert" role="alert">
                  {error()}
                </div>
              )}
            </Show>
          }
        />
      </Show>
      <Show when={showsRow(props.query, "image_ttl_turns")}>
        <NumberRow
          title={t("Turns whose images are kept")}
          desc={t(
            "How many of the last turns keep their images in a new window or when the history is shortened, except pinned ones. 3 by default, 0 folds them all in a new window. The running window does not change, so the prompt cache stays valid.",
          )}
          min={0}
          max={50}
          disabled={locked()}
          value={props.features.current().image_ttl_turns}
          onChange={(n) => props.features.edit({ image_ttl_turns: n })}
        />
      </Show>
      <FlagRows {...props} category="context" />
    </FeatureCard>
  );
}

function ToolingCard(props: CardProps) {
  return (
    <FeatureCard category="tooling" query={props.query}>
      <Show when={showsRow(props.query, "tool_surface_mode")}>
        <SettingsRow
          title={t("Tool surface")}
          desc={t(
            "The small entry offers only run_code and the tool for the tier, which keeps the descriptions of the tools short. The classic set lists every tool for reading, writing and commands.",
          )}
        >
          <div title={props.features.current().tool_surface_mode}>
            <Select
              ariaLabel={t("Tool surface")}
              placement="bottom-end"
              disabled={props.features.unsupported()}
              value={props.features.current().tool_surface_mode}
              onChange={(v) => props.features.edit({ tool_surface_mode: v as HarnessFeatures["tool_surface_mode"] })}
              options={[
                { value: "compact_2", label: t("Small entry (run_code)") },
                { value: "classic_tools", label: t("Classic tools, one by one") },
              ]}
            />
          </div>
        </SettingsRow>
      </Show>
      <FlagRows {...props} category="tooling" />
    </FeatureCard>
  );
}

function RoutingCard(props: CardProps) {
  return (
    <FeatureCard category="routing" query={props.query}>
      <FlagRows {...props} category="routing" />
      <Show when={showsRow(props.query, "anti_slump_mode")}>
        <SettingsRow
          title={t("How the low tier gets help")}
          desc={t(
            "When the low tier is stuck: a subagent of the med tier helps, or the next turn runs on the med tier.",
          )}
        >
          <Select
            ariaLabel={t("Kind of help")}
            placement="bottom-end"
            width={260}
            disabled={props.features.unsupported() || !props.features.current().enable_anti_slump}
            value={props.features.current().anti_slump_mode ?? "subagent"}
            onChange={(v) => props.features.edit({ anti_slump_mode: v as HarnessFeatures["anti_slump_mode"] })}
            options={[
              { value: "subagent", label: t("A subagent of the med tier helps") },
              { value: "borrow", label: t("The next turn runs on the med tier") },
            ]}
          />
        </SettingsRow>
      </Show>
    </FeatureCard>
  );
}

const PICTURE_STYLES: SelectOption[] = [
  { value: "auto", label: t("Automatic") },
  { value: "roomy", label: t("Roomy"), hint: t("15% larger") },
  { value: "standard", label: t("Standard") },
  { value: "proportional", label: t("Proportional"), hint: t("7% smaller") },
  { value: "ditto", label: t("Shared starts once"), hint: t("11% smaller") },
  { value: "condensed", label: t("Condensed"), hint: t("24% smaller") },
  { value: "compact", label: t("Compact"), hint: t("8% smaller") },
];

/** The models that get large texts as pictures, on every channel, and how the pictures are drawn for each of them. */
function PictureModels(props: { features: FeatureDraft; models: ModelPoolItem[] }) {
  const chosen = () => props.features.current().text_picture_models;
  const styles = () => props.features.current().text_picture_styles;
  // A larger window (`[1m]`) and a dated release are the same model, and so is one that several channels offer.
  const baseName = (id: string) => id.replace(/(-\d{8})?(\[.*)?$/, "");
  const names = createMemo(() => {
    const offered = props.models.filter((model) => model.supports_vision && model.enabled !== false);
    return [...new Set([...offered.map((model) => baseName(model.model_id)), ...chosen()])];
  });
  const label = (name: string) =>
    modelLabel(name, props.models, props.models.find((model) => baseName(model.model_id) === name)?.provider_id);
  const choose = (name: string, on: boolean) => {
    const others = chosen().filter((other) => other !== name);
    props.features.edit({ text_picture_models: on ? [...others, name].sort() : others });
  };
  const draw = (name: string, style: string) => {
    const { [name]: _, ...others } = styles();
    const next = style === "auto" ? others : { ...others, [name]: style as PictureStyle };
    props.features.edit({ text_picture_styles: Object.fromEntries(Object.entries(next).sort()) });
  };
  return (
    <SettingsRow
      stack
      title={t("Models that get pictures")}
      desc={t(
        "Opus 5.6 and Sonnet 5.6 read the pictures reliably, GPT-6.3 Astra a little less so. Others may mix up lines and digits, so choose them only to try it. Each model can have its own style. Roomy has more space between the lines, which GPT needs. Proportional gives each letter only the width it needs: it costs a little less, and Opus and Sonnet read it about as well as standard. Shared starts once is proportional too, and draws the start that lines in a row share only in the first of them: it saves the most in search results, and only Opus was tried with it. Condensed makes digits and marks narrow, too: it saves the most in code, and only Opus was tried with it. Compact costs as little as proportional, but Opus and GPT misread about twice as many lines. Automatic is roomy for GPT and standard for the others.",
      )}
    >
      <div class="settings-checks" role="group" aria-label={t("Models that get pictures")}>
        <For each={names()}>
          {(name) => (
            <div class="settings-check">
              <label>
                <input
                  type="checkbox"
                  checked={chosen().includes(name)}
                  disabled={props.features.unsupported()}
                  onChange={(e) => choose(name, e.currentTarget.checked)}
                />
                {label(name)}
              </label>
              <Show when={chosen().includes(name)}>
                <Select
                  ariaLabel={t("Style of the pictures for {model}", { model: label(name) })}
                  value={styles()[name] ?? "auto"}
                  options={PICTURE_STYLES}
                  disabled={props.features.unsupported()}
                  onChange={(style) => draw(name, style)}
                />
              </Show>
            </div>
          )}
        </For>
      </div>
    </SettingsRow>
  );
}

function SessionOverrides(props: { overrides: SessionOverrideDraft; locked: boolean }) {
  const { session, flags, loading, failed, retry, edit } = props.overrides;
  return (
    <div class="settings-subblock">
      <div class="settings-subblock-h">
        {t("Only for this session")}
        <Show when={session()?.title}>{(title) => <span class="muted"> · {title()}</span>}</Show>
      </div>
      <Show
        when={session()}
        fallback={<p class="row-d">{t("Open a session to set here whether it may use subagents.")}</p>}
      >
        {(open) => (
          <>
            <SettingsRow
              title={t("Subagents in this session")}
              desc={t("Only for this session, the global setting stays.")}
            >
              <Toggle
                label={t("Subagents in this session")}
                checked={flags()?.enable_subagents ?? false}
                disabled={props.locked || !open().editable || !flags()}
                onChange={(v) => edit({ enable_subagents: v })}
              />
            </SettingsRow>
            <Show when={loading()}>
              <p class="row-d" role="status">
                {t("Reading the settings of the session…")}
              </p>
            </Show>
            <Show when={failed()}>
              <LoadError message={t("The settings of the session could not be read.")} onRetry={retry} />
            </Show>
          </>
        )}
      </Show>
    </div>
  );
}

/** Every feature under the name that the server gives it. */
function FeatureFacts(props: { features: FeatureDraft }) {
  const features = () => props.features.current();
  return (
    <details class="advanced">
      <summary>{t("Show the internal feature flags (read only)")}</summary>
      <dl class="facts mono">
        <For each={FEATURE_FLAGS_META}>
          {(flag) => (
            <>
              <dt>{flag.key}</dt>
              <dd>{String(Boolean(features()[flag.key]))}</dd>
            </>
          )}
        </For>
        <dt>anti_slump_mode</dt>
        <dd>{features().anti_slump_mode ?? "subagent"}</dd>
        <dt>tool_surface_mode</dt>
        <dd>{features().tool_surface_mode}</dd>
        <dt>text_picture_models</dt>
        <dd>{features().text_picture_models.join(", ")}</dd>
        <dt>text_picture_styles</dt>
        <dd>{JSON.stringify(features().text_picture_styles)}</dd>
        <dt>image_ttl_turns</dt>
        <dd>{String(features().image_ttl_turns)}</dd>
        <dt>handoff_soft_remind_percent</dt>
        <dd>{String(features().handoff_soft_remind_percent ?? "auto (Claude 75, others 65)")}</dd>
        <dt>handoff_force_percent</dt>
        <dd>{String(features().handoff_force_percent ?? "auto (Claude 90, others 75)")}</dd>
        <dt>active_preset</dt>
        <dd>{props.features.activePreset() ?? "custom"}</dd>
      </dl>
    </details>
  );
}

/** The features and limits of this machine, and what the open session sets for itself. */
export function FeaturesSection(props: FeaturesSectionProps) {
  const showsKeepalive = () => props.keepalive.available() && showsRow(props.query, "cache_keepalive");
  const found = () => showsKeepalive() || FEATURE_CATEGORIES.some(({ id }) => showsCard(id, props.query));
  return (
    <div class="settings-stack">
      <Show when={props.features.unsupported()}>
        <p class="inline-alert">{t("This server cannot change the features (features.set is missing)")}</p>
      </Show>
      <Show when={!found()}>
        <div class="settings-empty-search">
          {t("No feature or setting matches “{query}”.", { query: props.query.trim() })}
        </div>
      </Show>
      <ContextCard {...props} />
      <ToolingCard {...props} />
      <RoutingCard {...props} />
      <FeatureCard category="subagents" query={props.query}>
        <FlagRows {...props} category="subagents" />
        <Show when={showsRow(props.query, "session_subagents")}>
          <SessionOverrides overrides={props.overrides} locked={props.saving || props.features.unsupported()} />
        </Show>
      </FeatureCard>
      <Show when={showsKeepalive()}>
        <section class="settings-card settings-card-embed">
          <CacheKeepaliveCard state={props.keepalive} saving={props.saving} />
        </section>
      </Show>
      <FeatureCard category="experimental" query={props.query}>
        <FlagRows {...props} category="experimental" />
        <Show
          when={
            (props.features.current().text_pictures || props.features.current().handoff_pictures) &&
            showsRow(props.query, "text_picture_models")
          }
        >
          <PictureModels features={props.features} models={props.models} />
        </Show>
      </FeatureCard>
      <FeatureFacts features={props.features} />
    </div>
  );
}
