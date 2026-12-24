import { Show } from "solid-js";
import { LoadError } from "../../../components/LoadError.tsx";
import { Select } from "../../../components/Select.tsx";
import { NumberRow, SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import type { DecisionSettings } from "../../../rpc/wire.ts";
import type { DecisionDraft } from "../drafts/createDecisionDraft.ts";
import { DecisionAdvanced } from "./DecisionAdvanced.tsx";
import { DecisionKeys } from "./DecisionKeys.tsx";
import { decisionNotice, prefetchAutoOffNotice, usesDecisionApi } from "./decision.ts";

/** One topic of the decision settings. */
interface TopicProps {
  settings: DecisionSettings;
  edit: DecisionDraft["edit"];
}

/** What the decision service may do. */
export function DecisionCard(props: { decision: DecisionDraft; saving: boolean }) {
  const { settings, error, loading, edit, refresh } = props.decision;
  const locked = () => props.saving || loading();
  return (
    <>
      <div class="note-box">
        使用 Gemini 做决策时，可能按请求发送相关对话、账本或代码片段。开启前请确认允许将这些数据发给 Google。
      </div>
      <Show when={error()}>
        <LoadError message={error()} busy={locked()} onRetry={() => void refresh()} />
      </Show>
      <Show when={settings()}>
        {(current) => (
          <>
            <Notices settings={current()} edit={edit} />
            <h3 class="group-h">后端</h3>
            <div class="settings-group">
              <SettingsRow title="预取分流后端" desc="回答前的预取分流由谁来判断">
                <Select
                  ariaLabel="预取分流后端"
                  placement="bottom-end"
                  value={current().prefetch_backend}
                  onChange={(v) => edit({ prefetch_backend: v as DecisionSettings["prefetch_backend"] })}
                  options={[
                    { value: "low", label: "low 档模型（默认）" },
                    { value: "gemini", label: "Gemini 决策 API" },
                  ]}
                />
              </SettingsRow>
            </div>
            <AutoTier settings={current()} edit={edit} />
            <AutoContinue settings={current()} edit={edit} />
            <Show when={usesDecisionApi(current())}>
              <DecisionKeys decision={props.decision} settings={current()} />
              <PrefetchMode settings={current()} edit={edit} />
            </Show>
            <DecisionAdvanced settings={current()} edit={edit} />
            <div class="section-tools">
              <button type="button" class="btn-secondary btn-sm" disabled={locked()} onClick={() => void refresh()}>
                刷新配置状态
              </button>
              <span class="muted">只读取服务端当前配置，不保存</span>
            </div>
          </>
        )}
      </Show>
    </>
  );
}

function Notices(props: TopicProps) {
  return (
    <>
      <Show when={decisionNotice(props.settings)}>
        {(notice) => (
          <p class="inline-alert" role="status">
            {notice()}；自动选择回退到保存的基准值；预取按原规则回退，发送不受影响。
          </p>
        )}
      </Show>
      <Show when={prefetchAutoOffNotice(props.settings)}>
        {(notice) => (
          <div class="inline-alert" role="status">
            <span>{notice()}</span>{" "}
            <button
              type="button"
              class="btn-secondary btn-sm"
              onClick={() => props.edit({ prefetch_backend: "gemini" })}
            >
              手动重新开启决策 API
            </button>
          </div>
        )}
      </Show>
    </>
  );
}

const DOWNGRADE_CONFIRMATIONS = [
  { value: "0", label: "只升不降" },
  ...[2, 3, 4, 5, 6, 7, 8, 9, 10].map((n) => ({ value: String(n), label: `连续 ${n} 次相同建议才降档` })),
];

function AutoTier(props: TopicProps) {
  return (
    <>
      <h3 class="group-h">自动选档</h3>
      <div class="settings-group">
        <SettingsRow
          title="自动决策"
          desc="默认关闭；仅在会话选择器设为“自动”时生效。开启并保存后，会话的档位或思考选择器里会出现“自动”项。"
        >
          <Toggle
            label="自动选档"
            checked={props.settings.auto_tier ?? false}
            onChange={(auto_tier) => props.edit({ auto_tier })}
          />
        </SettingsRow>
        <Show when={props.settings.auto_tier}>
          <SettingsRow title="自动模式">
            <Select
              ariaLabel="自动模式"
              placement="bottom-end"
              width={280}
              value={props.settings.auto_tier_mode ?? "effort"}
              onChange={(v) => props.edit({ auto_tier_mode: v as DecisionSettings["auto_tier_mode"] })}
              options={[
                { value: "effort", label: "仅调整当前模型思考强度（默认）" },
                { value: "tier", label: "切换 low / med / high 档位" },
              ]}
            />
          </SettingsRow>
          <SettingsRow
            title="降档保守策略"
            desc="同一模型仅调思考时，Claude / GPT 订阅可自由升降；换模型、第三方或 AGY 改思考会重建缓存，默认连续两轮同一降档建议才采用。0 表示只升不降。未知模型或不支持独立 effort 的后端保留现状，仅在回合开始时调整。"
          >
            <Select
              ariaLabel="降档保守策略"
              placement="bottom-end"
              width={260}
              value={String(props.settings.tier_downgrade_confirmations ?? 2)}
              onChange={(v) => props.edit({ tier_downgrade_confirmations: Number(v) })}
              options={DOWNGRADE_CONFIRMATIONS}
            />
          </SettingsRow>
        </Show>
        <SettingsRow title="影子模式" desc="只记录建议，不改变手选；在同一次回合前请求">
          <Toggle
            label="影子模式"
            checked={props.settings.auto_tier_shadow ?? false}
            onChange={(auto_tier_shadow) => props.edit({ auto_tier_shadow })}
          />
        </SettingsRow>
      </div>
    </>
  );
}

function AutoContinue(props: TopicProps) {
  return (
    <>
      <h3 class="group-h">自动续跑</h3>
      <div class="settings-group">
        <SettingsRow title="提前停止时自动续跑一次" desc="只在符合提前停止条件且不需要用户补充信息时续跑。">
          <Toggle
            label="提前停止自动续跑"
            checked={props.settings.early_stop ?? false}
            onChange={(early_stop) => props.edit({ early_stop })}
          />
        </SettingsRow>
        <Show when={props.settings.early_stop}>
          <NumberRow
            title="续跑阈值"
            desc="至少 0.85"
            label="自动续跑概率阈值"
            min={0.85}
            max={1}
            step={0.01}
            value={props.settings.early_stop_threshold ?? 0.9}
            onChange={(early_stop_threshold) => props.edit({ early_stop_threshold })}
          />
          <NumberRow
            title="回合末决策超时"
            desc="毫秒"
            min={100}
            max={8000}
            step={100}
            value={props.settings.early_stop_timeout_ms ?? 6000}
            onChange={(early_stop_timeout_ms) => props.edit({ early_stop_timeout_ms })}
          />
        </Show>
      </div>
    </>
  );
}

function PrefetchMode(props: TopicProps) {
  return (
    <>
      <h3 class="group-h">预取方式</h3>
      <div class="settings-group">
        <SettingsRow
          title="先判断要不要预取，需要时由低价模型只读调查"
          desc="决策 API 不可用时，按当前配置和任务条件走其他预取路径，也可能跳过预取。"
        >
          <Show
            when={(props.settings.prefetch_mode ?? "agent") !== "agent"}
            fallback={<span class="tag ok">默认</span>}
          >
            <button type="button" class="btn-secondary btn-sm" onClick={() => props.edit({ prefetch_mode: "agent" })}>
              恢复默认
            </button>
          </Show>
        </SettingsRow>
      </div>
    </>
  );
}
