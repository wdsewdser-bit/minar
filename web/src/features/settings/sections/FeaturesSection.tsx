import { For, type JSX, Show } from "solid-js";
import { LoadError } from "../../../components/LoadError.tsx";
import { Select } from "../../../components/Select.tsx";
import { NumberRow, SettingsCard, SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import { validateHandoffThresholds } from "../../../state/features.ts";
import type { HarnessFeatures } from "../../../types.ts";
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
  saving: boolean;
}

/** The rows of a card that are no switch, by their names in the search. */
const OTHER_ROWS: Record<FeatureCategory, readonly SettingsRowId[]> = {
  context: ["global_context_window", "default_max_output_tokens", "handoff_percent", "image_ttl_turns"],
  tooling: ["tool_surface_mode"],
  routing: ["anti_slump_mode"],
  subagents: ["session_subagents"],
  experimental: [],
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
    <For each={flagsOf(props.category, props.query)}>
      {(flag) => (
        <SettingsRow
          title={
            <span class="settings-row-title">
              <span>{flag.zh}</span>
              <Show when={flag.group === "experimental"}>
                <span class="micro-badge">实验</span>
              </Show>
            </span>
          }
          desc={flag.descZh}
          note={
            <Show when={flag.key === "enable_tier2_preflight" && !props.features.current().enable_silent_preflight}>
              <div class="row-d warn-text">需先开启上方的「文件写入静默语法预检」才会生效。</div>
            </Show>
          }
        >
          <Toggle
            label={flag.zh}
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
          placeholder="自动"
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
            自动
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
          desc="未单独配置供应商或模型上限时的兜底值（支持 k 后缀，留空恢复 256k）。"
          placeholder="默认 256k"
          disabled={locked()}
        />
      </Show>
      <Show when={props.maxOutput.available() && showsRow(props.query, "default_max_output_tokens")}>
        <TokenLimitRow
          limit={props.maxOutput}
          desc="模型未声明输出上限时的单次回复上限（支持 k 后缀，留空恢复系统默认）。"
          placeholder="自动默认"
          disabled={locked()}
        />
      </Show>
      <Show when={showsRow(props.query, "handoff_percent")}>
        <PercentRow
          features={props.features}
          feature="handoff_soft_remind_percent"
          title="换窗软提醒阈值（%）"
          desc="上下文用量达到该比例时在回合间隙提示准备换窗（10–95）。留空按通道自动：Claude 75%，其他通道 65%。"
          min={10}
          max={95}
        />
        <PercentRow
          features={props.features}
          feature="handoff_force_percent"
          title="自动换窗阈值（%）"
          desc="上下文用量达到该比例时要求补账并触发换窗（15–99，须高于软提醒阈值）。留空按通道自动：Claude 90%，其他通道 75%。"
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
          title="历史图片跨窗留存轮数"
          desc="非钉住图片在换窗与历史压缩时最多保留的最近用户轮数（默认 3，0 表示换窗时全部折叠）；不会修改活跃窗口前缀以保护 KV-Cache。"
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
          title="工具面模式"
          desc="精简入口只暴露 run_code 与调档工具以大幅减少工具描述开销；传统工具集逐个展开读写与命令工具。"
        >
          <div title={props.features.current().tool_surface_mode}>
            <Select
              ariaLabel="工具面模式"
              placement="bottom-end"
              disabled={props.features.unsupported()}
              value={props.features.current().tool_surface_mode}
              onChange={(v) => props.features.edit({ tool_surface_mode: v as HarnessFeatures["tool_surface_mode"] })}
              options={[
                { value: "compact_2", label: "精简工具入口 (run_code)" },
                { value: "classic_tools", label: "传统独立工具集" },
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
          title="防滑坡接手方式"
          desc="轻量档触发防滑坡保护后，选择派主力档子代理协助还是下一轮临时借用主力档。"
        >
          <Select
            ariaLabel="防滑坡模式"
            placement="bottom-end"
            width={260}
            disabled={props.features.unsupported() || !props.features.current().enable_anti_slump}
            value={props.features.current().anti_slump_mode ?? "subagent"}
            onChange={(v) => props.features.edit({ anti_slump_mode: v as HarnessFeatures["anti_slump_mode"] })}
            options={[
              { value: "subagent", label: "派主力档子代理支援" },
              { value: "borrow", label: "下一轮临时借用主力档" },
            ]}
          />
        </SettingsRow>
      </Show>
    </FeatureCard>
  );
}

function SessionOverrides(props: { overrides: SessionOverrideDraft; locked: boolean }) {
  const { session, flags, loading, failed, retry, edit } = props.overrides;
  return (
    <div class="settings-subblock">
      <div class="settings-subblock-h">
        当前会话单独覆盖
        <Show when={session()?.title}>{(title) => <span class="muted"> · {title()}</span>}</Show>
      </div>
      <Show
        when={session()}
        fallback={<p class="row-d">打开或选中一个活跃会话后，可在此单独覆盖该会话的子代理开关。</p>}
      >
        {(open) => (
          <>
            <SettingsRow title="当前会话允许子代理" desc="只影响这个会话，不影响全局设置。">
              <Toggle
                label="当前会话允许子代理"
                checked={flags()?.enable_subagents ?? false}
                disabled={props.locked || !open().editable || !flags()}
                onChange={(v) => edit({ enable_subagents: v })}
              />
            </SettingsRow>
            <Show when={loading()}>
              <p class="row-d" role="status">
                正在读取会话设置…
              </p>
            </Show>
            <Show when={failed()}>
              <LoadError message="未能读取会话设置。" onRetry={retry} />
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
      <summary>查看内部特性标志（只读）</summary>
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
        <p class="inline-alert">当前服务不支持修改功能开关（features.set 不可用）</p>
      </Show>
      <Show when={!found()}>
        <div class="settings-empty-search">未找到与「{props.query.trim()}」匹配的功能或选项。</div>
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
      </FeatureCard>
      <FeatureFacts features={props.features} />
    </div>
  );
}
