import { createMemo, For, Show } from "solid-js";
import { CacheKeepaliveSettings, type createKeepaliveDraft } from "../CacheKeepaliveSettings.tsx";
import { parseOutputLimitInput } from "../outputLimitCore.ts";
import {
  detectPreset,
  FEATURE_CATEGORIES,
  FEATURE_FLAGS_META,
  type FeatureCategory,
  type FeatureFlagMeta,
  validateHandoffThresholds,
} from "../settingsCore.ts";
import { parseContextWindowInput } from "../turnCore.ts";
import type { FeaturePreset, HarnessFeatures } from "../types.ts";
import { Select, Toggle } from "../ui.tsx";

export type SessionExperimentFlags = {
  enable_mistake_notes?: boolean;
  enable_subagents?: boolean;
  enable_claude_in_turn_handoff?: boolean;
  enable_skeletal_handoff?: boolean;
};

export interface FeaturesSectionProps {
  query: string;
  features: HarnessFeatures;
  savedFeatures: HarnessFeatures;
  activePreset: FeaturePreset | null;
  featuresUnavailable: boolean;
  saving: boolean;
  onPatchFeatures: (patch: Partial<HarnessFeatures>) => void;
  globalWindowValue: string;
  globalWindowError: string;
  onGlobalWindowInput: (raw: string, error: string) => void;
  globalMaxOutputValue: string;
  globalMaxOutputError: string;
  hasGlobalMaxOutput: boolean;
  onGlobalMaxOutputInput: (raw: string, error: string) => void;
  sessionExperiment?: { id: string; title: string; editable: boolean };
  sessionFlagsLoading: boolean;
  sessionFlagsError: boolean;
  currentSessionFlags?: SessionExperimentFlags;
  onChangeSessionExperiment: (patch: SessionExperimentFlags) => void;
  onRetrySessionFlags: () => void;
  keepalive?: ReturnType<typeof createKeepaliveDraft>;
  hasCacheKeepalive: boolean;
  onSave: () => void;
}

function matchesQuery(q: string, ...fields: Array<string | undefined>): boolean {
  if (!q) return true;
  const hay = fields.filter(Boolean).join(" ").toLowerCase();
  return hay.includes(q);
}

function parseOptionalPercent(raw: string): number | null {
  const s = raw.trim();
  if (!s) return null;
  const n = Number(s);
  return Number.isFinite(n) ? Math.floor(n) : null;
}

export function FeaturesSection(props: FeaturesSectionProps) {
  const q = () => props.query.trim().toLowerCase();

  const flagsByCategory = (cat: FeatureCategory): FeatureFlagMeta[] =>
    FEATURE_FLAGS_META.filter((f) => f.category === cat && matchesQuery(q(), f.zh, f.en, f.descZh, f.key));

  const handoffError = createMemo(() =>
    validateHandoffThresholds(props.features.handoff_soft_remind_percent, props.features.handoff_force_percent),
  );

  const showGlobalWindow = () => matchesQuery(q(), "全局默认上下文上限", "context_window", "256k", "上下文上限");
  const showGlobalOutput = () =>
    props.hasGlobalMaxOutput &&
    matchesQuery(q(), "全局默认最大输出上限", "default_max_output_tokens", "max_output", "输出上限");
  const showHandoffThresholds = () =>
    matchesQuery(q(), "换窗阈值", "软提醒", "自动换窗", "handoff_soft_remind_percent", "handoff_force_percent");
  const showImageTtl = () => matchesQuery(q(), "图片跨窗留存轮数", "image_ttl_turns", "图片", "TTL");
  const showToolSurface = () =>
    matchesQuery(q(), "工具面模式", "tool_surface_mode", "compact_2", "classic_tools", "run_code");
  const showAntiSlumpMode = () =>
    matchesQuery(q(), "防滑坡接手方式", "防滑坡模式", "anti_slump_mode", "subagent", "borrow");
  const showSessionOverrides = () => matchesQuery(q(), "当前会话", "允许子代理", "enable_subagents");
  const showKeepalive = () =>
    props.hasCacheKeepalive && matchesQuery(q(), "提示缓存保活", "cache", "keepalive", "TTL", "空闲保活");

  const anyMatched = createMemo(() => {
    if (!q()) return true;
    return (
      FEATURE_CATEGORIES.some((c) => flagsByCategory(c.id).length > 0) ||
      showGlobalWindow() ||
      showGlobalOutput() ||
      showHandoffThresholds() ||
      showImageTtl() ||
      showToolSurface() ||
      showAntiSlumpMode() ||
      showSessionOverrides() ||
      showKeepalive()
    );
  });

  const renderFlagRow = (flag: FeatureFlagMeta) => {
    const tier2Blocked = () => flag.key === "enable_tier2_preflight" && !props.features.enable_silent_preflight;
    return (
      <div class="row">
        <div class="row-l">
          <div class="sv2-row-title">
            <span>{flag.zh}</span>
            <Show when={flag.group === "experimental"}>
              <span class="micro-badge">实验</span>
            </Show>
          </div>
          <div class="row-d">{flag.descZh}</div>
          <Show when={tier2Blocked()}>
            <div class="row-d warn-text">需先开启上方的「文件写入静默语法预检」才会生效。</div>
          </Show>
        </div>
        <Toggle
          label={flag.zh}
          disabled={props.featuresUnavailable}
          checked={Boolean(props.features[flag.key])}
          onChange={(v) => props.onPatchFeatures({ [flag.key]: v })}
        />
      </div>
    );
  };

  return (
    <div class="settings-v2-stack">
      <Show when={props.featuresUnavailable}>
        <p class="inline-alert">当前服务不支持修改功能开关（features.set 不可用）</p>
      </Show>

      <Show when={!anyMatched()}>
        <div class="sv2-empty-search">未找到与「{props.query.trim()}」匹配的功能或选项。</div>
      </Show>

      {/* ==================== 1. 上下文与换窗 ==================== */}
      <Show
        when={
          flagsByCategory("context").length > 0 ||
          showGlobalWindow() ||
          showGlobalOutput() ||
          showHandoffThresholds() ||
          showImageTtl()
        }
      >
        <section class="sv2-card">
          <div class="sv2-card-head">
            <div>
              <h3 class="sv2-card-title">上下文与换窗</h3>
              <p class="sv2-card-sub">管理上下文窗口上限、自动换窗阈值、图片跨窗留存与历史压缩。</p>
            </div>
          </div>
          <div class="sv2-card-body">
            <Show when={showGlobalWindow()}>
              <div class="row">
                <div class="row-l">
                  <div>全局默认上下文上限</div>
                  <div class="row-d">未单独配置供应商或模型上限时的兜底值（支持 k 后缀，留空恢复 256k）。</div>
                </div>
                <div class="settings-window">
                  <input
                    class="ctx-win-input"
                    type="text"
                    aria-label="全局默认上下文上限"
                    placeholder="默认 256k"
                    disabled={props.featuresUnavailable}
                    value={props.globalWindowValue}
                    onInput={(e) => {
                      const raw = e.currentTarget.value;
                      const parsed = parseContextWindowInput(raw);
                      props.onGlobalWindowInput(raw, parsed.ok ? "" : parsed.error);
                    }}
                  />
                  <Show when={props.globalWindowError}>
                    <div class="inline-alert" role="alert">
                      {props.globalWindowError}
                    </div>
                  </Show>
                </div>
              </div>
            </Show>

            <Show when={showGlobalOutput()}>
              <div class="row">
                <div class="row-l">
                  <div>全局默认最大输出上限</div>
                  <div class="row-d">模型未声明输出上限时的单次回复上限（支持 k 后缀，留空恢复系统默认）。</div>
                </div>
                <div class="settings-window">
                  <input
                    class="ctx-win-input"
                    type="text"
                    aria-label="全局默认最大输出上限"
                    placeholder="自动默认"
                    disabled={props.featuresUnavailable}
                    value={props.globalMaxOutputValue}
                    onInput={(e) => {
                      const raw = e.currentTarget.value;
                      const parsed = parseOutputLimitInput(raw);
                      props.onGlobalMaxOutputInput(raw, parsed.ok ? "" : parsed.error);
                    }}
                  />
                  <Show when={props.globalMaxOutputError}>
                    <div class="inline-alert" role="alert">
                      {props.globalMaxOutputError}
                    </div>
                  </Show>
                </div>
              </div>
            </Show>

            <Show when={showHandoffThresholds()}>
              <div class="row">
                <div class="row-l">
                  <div>换窗软提醒阈值（%）</div>
                  <div class="row-d">
                    上下文用量达到该比例时在回合间隙提示准备换窗（10–95）。留空按通道自动：Claude 75%，其他通道 65%。
                  </div>
                </div>
                <div class="sv2-num-inline">
                  <input
                    class="num"
                    type="number"
                    min="10"
                    max="95"
                    step="1"
                    aria-label="换窗软提醒阈值（%）"
                    placeholder="自动"
                    disabled={props.featuresUnavailable}
                    value={props.features.handoff_soft_remind_percent ?? ""}
                    onInput={(e) =>
                      props.onPatchFeatures({
                        handoff_soft_remind_percent: parseOptionalPercent(e.currentTarget.value),
                      })
                    }
                  />
                  <Show when={props.features.handoff_soft_remind_percent !== null}>
                    <button
                      type="button"
                      class="btn-ghost btn-sm"
                      disabled={props.featuresUnavailable}
                      onClick={() => props.onPatchFeatures({ handoff_soft_remind_percent: null })}
                    >
                      自动
                    </button>
                  </Show>
                </div>
              </div>

              <div class="row">
                <div class="row-l">
                  <div>自动换窗阈值（%）</div>
                  <div class="row-d">
                    上下文用量达到该比例时要求补账并触发换窗（15–99，须高于软提醒阈值）。留空按通道自动：Claude
                    90%，其他通道 75%。
                  </div>
                  <Show when={handoffError()}>
                    {(err) => (
                      <div class="inline-alert" role="alert">
                        {err()}
                      </div>
                    )}
                  </Show>
                </div>
                <div class="sv2-num-inline">
                  <input
                    class="num"
                    type="number"
                    min="15"
                    max="99"
                    step="1"
                    aria-label="自动换窗阈值（%）"
                    placeholder="自动"
                    disabled={props.featuresUnavailable}
                    value={props.features.handoff_force_percent ?? ""}
                    onInput={(e) =>
                      props.onPatchFeatures({ handoff_force_percent: parseOptionalPercent(e.currentTarget.value) })
                    }
                  />
                  <Show when={props.features.handoff_force_percent !== null}>
                    <button
                      type="button"
                      class="btn-ghost btn-sm"
                      disabled={props.featuresUnavailable}
                      onClick={() => props.onPatchFeatures({ handoff_force_percent: null })}
                    >
                      自动
                    </button>
                  </Show>
                </div>
              </div>
            </Show>

            <Show when={showImageTtl()}>
              <div class="row">
                <div class="row-l">
                  <div>历史图片跨窗留存轮数</div>
                  <div class="row-d">
                    非钉住图片在换窗与历史压缩时最多保留的最近用户轮数（默认 3，0
                    表示换窗时全部折叠）；不会修改活跃窗口前缀以保护 KV-Cache。
                  </div>
                </div>
                <input
                  class="num"
                  type="number"
                  min="0"
                  max="50"
                  step="1"
                  aria-label="历史图片跨窗留存轮数"
                  disabled={props.featuresUnavailable}
                  value={props.features.image_ttl_turns}
                  onInput={(e) => {
                    const n = Number(e.currentTarget.value);
                    if (Number.isFinite(n) && n >= 0) {
                      props.onPatchFeatures({ image_ttl_turns: Math.min(50, Math.floor(n)) });
                    }
                  }}
                />
              </div>
            </Show>

            <For each={flagsByCategory("context")}>{renderFlagRow}</For>
          </div>
        </section>
      </Show>

      {/* ==================== 2. 工具面与安全预检 ==================== */}
      <Show when={flagsByCategory("tooling").length > 0 || showToolSurface()}>
        <section class="sv2-card">
          <div class="sv2-card-head">
            <div>
              <h3 class="sv2-card-title">工具面与安全预检</h3>
              <p class="sv2-card-sub">控制工具暴露形式、写后语法/编译预检、命令输出折叠与内置浏览器。</p>
            </div>
          </div>
          <div class="sv2-card-body">
            <Show when={showToolSurface()}>
              <div class="row">
                <div class="row-l">
                  <div>工具面模式</div>
                  <div class="row-d">
                    精简入口只暴露 run_code 与调档工具以大幅减少工具描述开销；传统工具集逐个展开读写与命令工具。
                  </div>
                </div>
                <div title={props.features.tool_surface_mode}>
                  <Select
                    ariaLabel="工具面模式"
                    placement="bottom-end"
                    disabled={props.featuresUnavailable}
                    value={props.features.tool_surface_mode}
                    onChange={(v) =>
                      props.onPatchFeatures({ tool_surface_mode: v as HarnessFeatures["tool_surface_mode"] })
                    }
                    options={[
                      { value: "compact_2", label: "精简工具入口 (run_code)" },
                      { value: "classic_tools", label: "传统独立工具集" },
                    ]}
                  />
                </div>
              </div>
            </Show>
            <For each={flagsByCategory("tooling")}>{renderFlagRow}</For>
          </div>
        </section>
      </Show>

      {/* ==================== 3. 路由与防滑坡 ==================== */}
      <Show when={flagsByCategory("routing").length > 0 || showAntiSlumpMode()}>
        <section class="sv2-card">
          <div class="sv2-card-head">
            <div>
              <h3 class="sv2-card-title">路由与防滑坡</h3>
              <p class="sv2-card-sub">在轻量档连续报错或停滞时提供自动支援与前置代码切片预取。</p>
            </div>
          </div>
          <div class="sv2-card-body">
            <For each={flagsByCategory("routing")}>{renderFlagRow}</For>
            <Show when={showAntiSlumpMode()}>
              <div class="row">
                <div class="row-l">
                  <div>防滑坡接手方式</div>
                  <div class="row-d">轻量档触发防滑坡保护后，选择派主力档子代理协助还是下一轮临时借用主力档。</div>
                </div>
                <Select
                  ariaLabel="防滑坡模式"
                  placement="bottom-end"
                  width={260}
                  disabled={props.featuresUnavailable || !props.features.enable_anti_slump}
                  value={props.features.anti_slump_mode ?? "subagent"}
                  onChange={(v) => props.onPatchFeatures({ anti_slump_mode: v as HarnessFeatures["anti_slump_mode"] })}
                  options={[
                    { value: "subagent", label: "派主力档子代理支援" },
                    { value: "borrow", label: "下一轮临时借用主力档" },
                  ]}
                />
              </div>
            </Show>
          </div>
        </section>
      </Show>

      {/* ==================== 4. 子代理与用量追踪 + 当前会话覆盖 ==================== */}
      <Show when={flagsByCategory("subagents").length > 0 || showSessionOverrides()}>
        <section class="sv2-card">
          <div class="sv2-card-head">
            <div>
              <h3 class="sv2-card-title">子代理与用量追踪</h3>
              <p class="sv2-card-sub">控制子代理协作权限、回合额度采样，以及当前选中会话的单独覆盖。</p>
            </div>
          </div>
          <div class="sv2-card-body">
            <For each={flagsByCategory("subagents")}>{renderFlagRow}</For>
            <Show when={showSessionOverrides()}>
              <div class="sv2-subblock">
                <div class="sv2-subblock-h">
                  当前会话单独覆盖
                  <Show when={props.sessionExperiment?.title}>{(t) => <span class="muted"> · {t()}</span>}</Show>
                </div>
                <Show
                  when={props.sessionExperiment}
                  fallback={<p class="row-d">打开或选中一个活跃会话后，可在此单独覆盖该会话的子代理开关。</p>}
                >
                  {(session) => (
                    <>
                      <div class="row">
                        <div class="row-l">
                          <div>当前会话允许子代理</div>
                          <div class="row-d">只影响这个会话，不影响全局设置。</div>
                        </div>
                        <Toggle
                          label="当前会话允许子代理"
                          checked={Boolean(
                            props.currentSessionFlags && props.currentSessionFlags.enable_subagents !== false,
                          )}
                          disabled={
                            props.featuresUnavailable ||
                            !session().editable ||
                            props.saving ||
                            !props.currentSessionFlags
                          }
                          onChange={(v) => props.onChangeSessionExperiment({ enable_subagents: v })}
                        />
                      </div>
                      <Show when={props.sessionFlagsLoading}>
                        <p class="row-d" role="status">
                          正在读取会话设置…
                        </p>
                      </Show>
                      <Show when={props.sessionFlagsError}>
                        <p class="inline-alert">
                          未能读取会话设置。
                          <button type="button" class="btn-link" onClick={props.onRetrySessionFlags}>
                            重试
                          </button>
                        </p>
                      </Show>
                    </>
                  )}
                </Show>
              </div>
            </Show>
          </div>
        </section>
      </Show>

      {/* ==================== 5. 提示缓存保活 ==================== */}
      <Show when={showKeepalive() && props.keepalive}>
        <section class="sv2-card sv2-card-embed">
          <CacheKeepaliveSettings onSave={props.onSave} state={props.keepalive!} saving={props.saving} />
        </section>
      </Show>

      {/* ==================== 6. 实验功能 ==================== */}
      <Show when={flagsByCategory("experimental").length > 0}>
        <section class="sv2-card">
          <div class="sv2-card-head">
            <div>
              <h3 class="sv2-card-title">实验功能</h3>
              <p class="sv2-card-sub">面向特定通道或实验性工作流的可选增强，默认保持精简稳定。</p>
            </div>
          </div>
          <div class="sv2-card-body">
            <For each={flagsByCategory("experimental")}>{renderFlagRow}</For>
          </div>
        </section>
      </Show>

      <details class="advanced">
        <summary>查看内部特性标志（只读）</summary>
        <dl class="facts mono">
          <For each={FEATURE_FLAGS_META}>
            {(flag) => (
              <>
                <dt>{flag.key}</dt>
                <dd>{String(Boolean(props.features[flag.key]))}</dd>
              </>
            )}
          </For>
          <dt>anti_slump_mode</dt>
          <dd>{props.features.anti_slump_mode ?? "subagent"}</dd>
          <dt>tool_surface_mode</dt>
          <dd>{props.features.tool_surface_mode}</dd>
          <dt>image_ttl_turns</dt>
          <dd>{String(props.features.image_ttl_turns)}</dd>
          <dt>handoff_soft_remind_percent</dt>
          <dd>{String(props.features.handoff_soft_remind_percent ?? "auto (Claude 75, others 65)")}</dd>
          <dt>handoff_force_percent</dt>
          <dd>{String(props.features.handoff_force_percent ?? "auto (Claude 90, others 75)")}</dd>
          <dt>active_preset</dt>
          <dd>{props.activePreset ?? detectPreset(props.savedFeatures) ?? "custom"}</dd>
        </dl>
      </details>
    </div>
  );
}
