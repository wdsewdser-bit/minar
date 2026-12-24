import { Show } from "solid-js";
import { NumberRow, SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import type { DecisionSettings } from "../../../rpc/wire.ts";
import type { DecisionDraft } from "../drafts/createDecisionDraft.ts";
import { usesDecisionApi } from "./decision.ts";

/** Thresholds and switches that few people need. */
export function DecisionAdvanced(props: { settings: DecisionSettings; edit: DecisionDraft["edit"] }) {
  return (
    <details class="advanced">
      <summary>高级：技术参数与开发开关</summary>
      <div class="settings-group">
        <SettingsRow title="省钱预取第二阶段（开发）" desc="本地优先、显示进度并可跳过；默认关闭">
          <Toggle
            label="省钱预取第二阶段"
            checked={props.settings.prefetch_next ?? false}
            onChange={(prefetch_next) => props.edit({ prefetch_next })}
          />
        </SettingsRow>
        <Show when={props.settings.prefetch_next}>
          <SettingsRow title="净成本门槛（开发）" desc="价格未知、主模型并不更贵或预计没有净收益时，不派调查子代理。">
            <Toggle
              label="预取净成本门槛"
              checked={props.settings.prefetch_cost_gate ?? true}
              onChange={(prefetch_cost_gate) => props.edit({ prefetch_cost_gate })}
            />
          </SettingsRow>
        </Show>
        <NumberRow
          title="升档置信门槛"
          min={0}
          max={1}
          step={0.01}
          value={props.settings.tier_upgrade_threshold ?? 0.6}
          onChange={(tier_upgrade_threshold) => props.edit({ tier_upgrade_threshold })}
        />
        <NumberRow
          title="降档置信门槛"
          min={0}
          max={1}
          step={0.01}
          value={props.settings.tier_downgrade_threshold ?? 0.85}
          onChange={(tier_downgrade_threshold) => props.edit({ tier_downgrade_threshold })}
        />
        <NumberRow
          title="防滑坡保护轮数"
          min={0}
          max={20}
          value={props.settings.tier_slump_protection_turns ?? 3}
          onChange={(tier_slump_protection_turns) => props.edit({ tier_slump_protection_turns })}
        />
        <NumberRow
          title="净收益自动关统计窗口"
          desc="统计近 N 轮 prefetch.outcome（0 表示不自动关闭，默认 50）"
          min={0}
          max={500}
          value={props.settings.prefetch_auto_off_window ?? 50}
          onChange={(prefetch_auto_off_window) => props.edit({ prefetch_auto_off_window })}
        />
        <Show when={usesDecisionApi(props.settings)}>
          <NumberRow
            title="预取阈值"
            desc="prefetch_threshold"
            mono
            min={0}
            max={1}
            step={0.05}
            value={props.settings.prefetch_threshold}
            onChange={(prefetch_threshold) => props.edit({ prefetch_threshold })}
          />
          <NumberRow
            title="文件相关性阈值"
            desc="relevance_threshold"
            mono
            min={0}
            max={1}
            step={0.05}
            value={props.settings.relevance_threshold}
            onChange={(relevance_threshold) => props.edit({ relevance_threshold })}
          />
          <Show when={(props.settings.prefetch_mode ?? "agent") === "agent"}>
            <NumberRow
              title="子代理超时"
              desc="毫秒"
              min={100}
              max={120000}
              step={1000}
              value={props.settings.prefetch_subagent_timeout_ms ?? 30000}
              onChange={(prefetch_subagent_timeout_ms) => props.edit({ prefetch_subagent_timeout_ms })}
            />
          </Show>
          <Show when={props.settings.prefetch_next}>
            <SettingsRow
              title="净收益估算单价（USD / 百万 token）"
              desc="这些是可覆盖的费用假设，不是账单。配置键 prefetch_prices 使用精确 provider/model；未知价格不派子代理。调查预算：6500 缓存写入 + 1000 输出；另扣 1000 token 注入费用。可在 config.json 或 decision.set 中覆盖单价。"
              stack
            >
              <pre class="code-block">{JSON.stringify(props.settings.prefetch_prices ?? {}, null, 2)}</pre>
            </SettingsRow>
          </Show>
        </Show>
      </div>
    </details>
  );
}
