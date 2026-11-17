import { For, Show, createEffect } from "solid-js";
import { syncSelection } from "./interactionCore.ts";
import type { ThinkingLevel, TierBindingTarget } from "./types.ts";
import { autoThinkingReason, modelChoices, modelOptionLabel, normalizeTarget, thinkingChoices, type ProviderStatus } from "./providerCore.ts";
import { Icon } from "./ui.tsx";
import { zhOnly } from "./prefs.ts";

export const THINKING_LABELS: Record<ThinkingLevel, string> = { off: "关闭", low: "低", medium: "中", high: "高", xhigh: "极高" };
export const thinkingLabel = (level: string | undefined) => (level && level in THINKING_LABELS ? THINKING_LABELS[level as ThinkingLevel] : level ?? "");

const SEP = "\u0001";
const optionKey = (provider: string, model: string) => provider + SEP + model;

/**
 * 按供应商分组的单一模型选择器 + 思考强度 + 供应商状态 / Provider-grouped model picker with thinking and status.
 * 一次选择即确定供应商与模型；当前保存但不在发现列表里的模型仍保留并标“未验证” /
 * The saved model stays selectable even when discovery no longer lists it.
 */
export function ModelChoice(props: {
  target: TierBindingTarget;
  providers: ProviderStatus[];
  disabled?: boolean;
  compact?: boolean;
  autoThinkingEnabled?: boolean;
  autoThinking?: boolean;
  thinkingBaseline?: TierBindingTarget["default_thinking"];
  onAutoThinking?: () => void;
  onChange: (t: TierBindingTarget) => void;
  onConfigure: () => void;
  onRecheck: (id: string) => Promise<void>;
}) {
  let modelSelect: HTMLSelectElement | undefined, thinkingSelect: HTMLSelectElement | undefined;
  createEffect(() => {
    const target = { ...props.target };
    const thinking = props.autoThinkingEnabled && props.autoThinking ? "auto" : target.default_thinking;
    props.providers.map((p) => p.models.join(","));
    queueMicrotask(() => {
      if (modelSelect) syncSelection(modelSelect, optionKey(target.provider_id, target.model_id));
      if (thinkingSelect) syncSelection(thinkingSelect, thinking);
    });
  });
  const selected = () => props.providers.find((p) => p.provider_id === props.target.provider_id);
  const models = () => modelChoices(selected());
  const levels = () => thinkingChoices(selected(), props.target.model_id);
  const unverified = () => !!props.target.model_id && !models().includes(props.target.model_id);
  const remembered = new Map<string, TierBindingTarget>();
  const choose = (value: string) => {
    const at = value.indexOf(SEP);
    if (at < 0) return;
    const providerId = value.slice(0, at);
    const modelId = value.slice(at + 1);
    const p = props.providers.find((x) => x.provider_id === providerId);
    if (providerId !== props.target.provider_id) {
      remembered.set(props.target.provider_id, { ...props.target });
      const back = remembered.get(providerId);
      props.onChange(normalizeTarget(back && back.model_id === modelId ? back : { ...props.target, provider_id: providerId, model_id: modelId }, p));
      return;
    }
    props.onChange(normalizeTarget({ ...props.target, model_id: modelId }, p));
  };
  const autoReason = () => (props.autoThinkingEnabled ? autoThinkingReason(selected(), props.target.model_id) : null);

  return (
    <Show
      when={props.providers.some((p) => p.available)}
      fallback={
        <span class="mc-warn warn-text">
          未配置可用供应商
          <button type="button" class="btn-link" onClick={props.onConfigure}>去配置供应商</button>
        </span>
      }
    >
      <span class={props.compact ? "mc mc-compact" : "mc"}>
        <label class="pill-select mc-model" title={selected() ? `${selected()!.provider_id}：${zhOnly(selected()!.reason)}` : "供应商未配置"}>
          <Show when={!props.compact}><span class="pill-k">模型</span></Show>
          <select ref={modelSelect} aria-label="模型" disabled={props.disabled} value={optionKey(props.target.provider_id, props.target.model_id)} onChange={(e) => choose(e.currentTarget.value)}>
            <option value="" disabled>选择模型</option>
            <For each={props.providers}>
              {(p) => (
                <optgroup label={p.available ? p.provider_id : `${p.provider_id} · 不可用：${zhOnly(p.reason)}`}>
                  <Show when={p.provider_id === props.target.provider_id && unverified()}>
                    <option value={optionKey(p.provider_id, props.target.model_id)}>{modelOptionLabel(props.target.model_id, p)} · 当前保存值</option>
                  </Show>
                  <For each={modelChoices(p)}>
                    {(m) => <option value={optionKey(p.provider_id, m)} disabled={!p.available}>{modelOptionLabel(m, p)}</option>}
                  </For>
                </optgroup>
              )}
            </For>
          </select>
          <Icon name="down" size={13} class="pill-caret" />
        </label>
        <label class="pill-select mc-thinking" title="思考强度">
          <span class="pill-k">思考</span>
          <select
            ref={thinkingSelect}
            aria-label="思考强度"
            disabled={props.disabled || !selected()?.available}
            value={props.autoThinkingEnabled && props.autoThinking ? "auto" : props.target.default_thinking}
            onChange={(e) => e.currentTarget.value === "auto" ? props.onAutoThinking?.() : props.onChange({ ...props.target, default_thinking: e.currentTarget.value as TierBindingTarget["default_thinking"] })}
          >
            <Show when={props.autoThinkingEnabled}>
              <option value="auto" disabled={!!autoReason()}>自动（基准 {thinkingLabel(props.thinkingBaseline ?? props.target.default_thinking)}）</option>
            </Show>
            <Show when={!levels().includes(props.target.default_thinking)}>
              <option value={props.target.default_thinking} title="当前保存值；此模型未声明支持该强度">{thinkingLabel(props.target.default_thinking)}（当前）</option>
            </Show>
            <For each={levels()}>{(t) => <option value={t}>{THINKING_LABELS[t]}</option>}</For>
          </select>
          <Icon name="down" size={13} class="pill-caret" />
        </label>
        <Show when={selected()}>
          {(p) => (
            <button type="button" class="icon-btn mc-recheck" disabled={props.disabled} aria-label={`重新检测 ${p().provider_id}`} title={`重新检测 ${p().provider_id}（当前：${zhOnly(p().reason)}）`} onClick={() => void props.onRecheck(p().provider_id)}>
              <Icon name="refresh" size={14} />
            </button>
          )}
        </Show>
      </span>
      <Show when={unverified() || selected()?.models_source === "fallback" || selected()?.models_error || !selected()?.available || autoReason()}>
        <span class="mc-warn">
          <Show when={!selected()?.available}>
            <span class="warn-text">{zhOnly(selected()?.reason ?? "供应商未配置")}</span>
            <button type="button" class="btn-link" onClick={props.onConfigure}>供应商与账户</button>
          </Show>
          <Show when={unverified()}><span class="warn-text">当前模型未验证</span></Show>
          <Show when={selected()?.models_source === "fallback"}><span class="tag">回退列表</span></Show>
          <Show when={selected()?.models_error}>
            <label class="inline-field">
              <span>手动输入模型 ID（拉取失败，未验证）</span>
              <input aria-label="未验证模型" value={props.target.model_id} disabled={props.disabled} onChange={(e) => props.onChange(normalizeTarget({ ...props.target, model_id: e.currentTarget.value }, selected()))} />
            </label>
          </Show>
          <Show when={autoReason()}><span class="muted">自动不可用：{autoReason()}</span></Show>
        </span>
      </Show>
    </Show>
  );
}
