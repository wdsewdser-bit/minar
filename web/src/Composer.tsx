import { For, Show, createEffect, type JSX } from "solid-js";
import { pasteHandling } from "./attachmentsCore.ts";
import { formatQuotaResetClock, type ExpiringQuotaWindow } from "./usageCore.ts";
import { ModelChoice, thinkingLabel } from "./ModelChoice.tsx";
import { contextRingInfo } from "./turnCore.ts";
import type { DecisionSettings } from "./decisionCore.ts";
import type { ProviderStatus } from "./providerCore.ts";
import type { AutoTierSelection, ContextUsage, ModelPoolItem, PendingPermission, PermissionDecision, TierBindingInfo, TierBindingTarget } from "./types.ts";
import { Icon, Popover, Select } from "./ui.tsx";

export const POLICY_OPTIONS: Array<[string, string, string]> = [
  ["default", "每次询问", "每个需要权限的操作都弹出审批"],
  ["auto_edits", "自动允许编辑", "文件编辑自动通过，其他操作仍需审批"],
  ["auto_approve", "全部允许", "高风险：所有操作自动通过，不再审批"],
];
export const policyLabel = (id: string | undefined) => POLICY_OPTIONS.find((p) => p[0] === (id ?? "default"))?.[1] ?? id ?? "每次询问";
export const DELIVERY_LABELS = { queue: "排队", steer: "插话" } as const;

/** 待审批卡片：出现即显眼，三种答复都在卡片上 / Approval cards; prominent with all three replies. */
export function ApprovalCards(props: {
  items: PendingPermission[];
  submitting: Record<string, boolean>;
  unsupported: boolean;
  onReply: (id: string, decision: PermissionDecision) => void;
}) {
  return (
    <Show when={props.items.length > 0}>
      <div class="approvals" role="alert" aria-label={`${props.items.length} 个待审批权限`}>
        <For each={props.items}>
          {(perm) => (
            <div class="approval">
              <div class="approval-head">
                <Icon name="shield" size={16} />
                <strong>需要你的批准</strong>
                <span class="mono muted" title={perm.permission_id}>请求 {perm.permission_id.slice(-8)}</span>
              </div>
              <div class="approval-what">
                <span class="tag ac">{perm.action}</span>
                <span class="mono wrap">{perm.resources.join(", ")}</span>
              </div>
              <Show when={perm.preview}><pre class="approval-preview">{perm.preview}</pre></Show>
              <div class="approval-actions">
                <button type="button" class="btn-primary btn-sm" disabled={props.unsupported || !!props.submitting[perm.permission_id]} onClick={() => props.onReply(perm.permission_id, "once")}>允许一次</button>
                <button type="button" class="btn-secondary btn-sm" disabled={props.unsupported || !!props.submitting[perm.permission_id]} onClick={() => props.onReply(perm.permission_id, "always")}>总是允许</button>
                <button type="button" class="btn-danger-ghost btn-sm" disabled={props.unsupported || !!props.submitting[perm.permission_id]} onClick={() => props.onReply(perm.permission_id, "reject")}>拒绝</button>
              </div>
            </div>
          )}
        </For>
      </div>
    </Show>
  );
}

export interface SessionControlsProps {
  layout: "bar" | "sheet";
  hasSession: boolean;
  tiers: TierBindingInfo[];
  tierReady: (tier: string) => boolean;
  baselineTier?: string;
  autoConfig?: DecisionSettings;
  selection: AutoTierSelection;
  target: TierBindingTarget;
  providers: ProviderStatus[];
  pool?: ModelPoolItem[];
  updating: boolean;
  running: boolean;
  policyId?: string;
  delivery: "queue" | "steer";
  onTier: (value: string) => void;
  onModel: (t: TierBindingTarget) => void;
  onAutoThinking: () => void;
  onBaseline: (value: string) => void;
  onPolicy: (value: string) => void;
  onDelivery: (value: "queue" | "steer") => void;
  onRecheck: (id: string) => Promise<void>;
  onConfigure: () => void;
}

/** 手机“会话设置”弹层里的完整控件：档位、模型与思考、自动基准、权限、运行中发送 / Full session controls for the mobile sheet. */
export function SessionControls(props: SessionControlsProps) {
  const tierMode = () => !!props.autoConfig?.auto_tier && props.autoConfig?.auto_tier_mode === "tier";
  const effortMode = () => !!props.autoConfig?.auto_tier && (props.autoConfig?.auto_tier_mode ?? "effort") === "effort";
  const tierValue = () => (tierMode() && props.selection.tier_auto ? "auto" : props.baselineTier ?? "");
  const row = (label: string, control: JSX.Element) =>
    props.layout === "sheet" ? <div class="sheet-row"><span class="sheet-k">{label}</span><div class="sheet-v">{control}</div></div> : control;
  return (
    <>
      <Show when={props.hasSession}>
        {row("档位",
          <Select ariaLabel="会话档位" placement="bottom-end" width={220} disabled={props.updating || props.running} value={tierValue()} onChange={props.onTier}
            options={[...(tierMode() ? [{ value: "auto", label: `自动（基准 ${props.selection.baseline_tier}）` }] : []), ...props.tiers.map((t) => ({ value: t.tier, label: t.tier, hint: props.tierReady(t.tier) ? t.primary.model_id : "未配置", disabled: !props.tierReady(t.tier) }))]} />,
        )}
        <div class="sheet-row stack">
          <span class="sheet-k">模型与思考</span>
          <div class="sheet-v wrap-v">
            <ModelChoice target={props.target} providers={props.providers} pool={props.pool} disabled={props.updating || props.running} autoThinkingEnabled={effortMode()} autoThinking={props.selection.effort_auto} thinkingBaseline={props.selection.baseline_effort} onAutoThinking={props.onAutoThinking} onRecheck={props.onRecheck} onConfigure={props.onConfigure} onChange={props.onModel} />
          </div>
        </div>
        <Show when={props.autoConfig?.auto_tier && (props.selection.effort_auto || props.selection.tier_auto)}>
          {row("自动回退基准",
            <Select ariaLabel="自动回退基准" placement="bottom-end" width={200} value={tierMode() ? props.selection.baseline_tier : props.selection.baseline_effort} onChange={props.onBaseline}
              options={(tierMode() ? ["low", "med", "high"] : ["off", "low", "medium", "high", "xhigh", "max"]).map((v) => ({ value: v, label: tierMode() ? v : thinkingLabel(v) }))} />,
          )}
        </Show>
        {row("权限",
          <Select ariaLabel="权限模式" placement="bottom-end" width={260} disabled={props.updating} value={props.policyId ?? "default"} onChange={props.onPolicy}
            options={POLICY_OPTIONS.map(([id, label, desc]) => ({ value: id, label, hint: desc }))} />,
        )}
      </Show>
      {row("运行中发送",
        <Select ariaLabel="运行中发送方式" placement="bottom-end" width={240} value={props.delivery} onChange={(v) => props.onDelivery(v as "queue" | "steer")}
          options={[{ value: "queue", label: "排队", hint: "等当前工具结束后送达" }, { value: "steer", label: "插话", hint: "打断当前输出立即送达，运行中的工具转入后台" }]} />,
      )}
    </>
  );
}

/** 输入框左下的权限小标签（类似 Codex“完全访问”）/ Permission tag at the composer's bottom-left. */
export function PermissionTag(props: { policyId?: string; disabled?: boolean; onPolicy: (id: string) => void }) {
  const id = () => props.policyId ?? "default";
  return (
    <Popover
      role="menu"
      ariaLabel="权限模式"
      title={POLICY_OPTIONS.find((p) => p[0] === id())?.[2]}
      triggerClass={`perm-tag${id() === "auto_approve" ? " danger" : ""}`}
      placement="top-start"
      width={260}
      disabled={props.disabled}
      label={<><Icon name={id() === "default" ? "shield" : "lock"} size={13} /><span>{policyLabel(id())}</span><Icon name="down" size={11} class="select-caret" /></>}
    >
      {(close) => (
        <div class="menu">
          <For each={POLICY_OPTIONS}>
            {([pid, label, desc]) => (
              <button type="button" role="menuitemradio" aria-checked={pid === id()} class={`menu-item perm-item${pid === id() ? " on" : ""}${pid === "auto_approve" ? " danger" : ""}`} onClick={() => { close(); if (pid !== id()) props.onPolicy(pid); }}>
                <span class="perm-text"><b>{label}</b><small>{desc}</small></span>
                <Show when={pid === id()}><Icon name="check" size={14} class="select-check" /></Show>
              </button>
            )}
          </For>
        </div>
      )}
    </Popover>
  );
}

/** 回合运行中才出现：排队 / 插话 / Queue-or-steer switch, only while a run is active. */
export function DeliveryToggle(props: { value: "queue" | "steer"; onChange: (v: "queue" | "steer") => void }) {
  return (
    <div class="segmented mini" role="radiogroup" aria-label="运行中发送方式">
      <button type="button" role="radio" aria-checked={props.value === "queue"} class={props.value === "queue" ? "on" : ""} title="等当前工具结束后送达" onClick={() => props.onChange("queue")}>排队</button>
      <button type="button" role="radio" aria-checked={props.value === "steer"} class={props.value === "steer" ? "on" : ""} title="打断当前输出立即送达，运行中的工具转入后台" onClick={() => props.onChange("steer")}>插话</button>
    </div>
  );
}

/** 输入框右下的上下文用量圆环，悬停/点按显示具体用量 / Context usage ring with an on-hover detail. */
export function ContextRing(props: { usage?: ContextUsage | null }) {
  const info = () => contextRingInfo(props.usage);
  const R = 7;
  const C = 2 * Math.PI * R;
  return (
    <Show when={info()}>
      {(i) => (
        <span class={`ctx-ring tone-${i().tone}`} tabindex="0" role="img" aria-label={i().label} data-tip={i().label}>
          <svg width="18" height="18" viewBox="0 0 18 18" aria-hidden="true">
            <circle cx="9" cy="9" r={R} class="ctx-track" />
            <Show when={i().percent !== null} fallback={<circle cx="9" cy="9" r={R} class="ctx-unknown" stroke-dasharray="2 3" />}>
              <circle cx="9" cy="9" r={R} class="ctx-fill" stroke-dasharray={`${(C * i().percent!) / 100} ${C}`} transform="rotate(-90 9 9)" />
            </Show>
          </svg>
        </span>
      )}
    </Show>
  );
}

/**
 * 输入框：Enter 发送（输入法组字中不发送）；上沿窄条放运行中发送方式和到期额度，左下附件与权限，右下 Ultra、模型·思考、上下文、停止与发送 /
 * Composer: a slim top strip for run delivery and expiring quota; the bar keeps attachments, policy, Ultra, model, context, stop and send.
 */
export function Composer(props: {
  attachments?: JSX.Element;
  attachButton?: JSX.Element;
  hasAttachments?: boolean;
  attachmentsReady?: boolean;
  onFiles?: (files: File[]) => void;
  text: string;
  onText: (v: string) => void;
  onSubmit: (e: Event) => void;
  onFocus: () => void;
  sending?: boolean;
  retrySend?: boolean;
  disconnected?: boolean;
  onBlockedSend?: (reason: "sending" | "disconnected" | "unsupported") => void;
  sendUnsupported: boolean;
  running: boolean;
  delivery: "queue" | "steer";
  onDelivery: (v: "queue" | "steer") => void;
  stopping: boolean;
  stopUnsupported: boolean;
  onStop: () => void;
  ultra?: {
    enabled: boolean;
    untilMs?: number | null;
    nowMs?: number;
    disabled: boolean;
    onToggle: () => void;
    expiring?: (ExpiringQuotaWindow & { onUseUntilReset: () => void }) | null;
  };
  left?: JSX.Element;
  right?: JSX.Element;
}) {
  let area: HTMLTextAreaElement | undefined;
  let form: HTMLFormElement | undefined;
  const grow = () => {
    if (!area) return;
    area.style.height = "auto";
    area.style.height = `${Math.min(area.scrollHeight, 240)}px`;
  };
  createEffect(() => {
    props.text;
    queueMicrotask(grow);
  });
  const onKey = (e: KeyboardEvent) => {
    if (e.key !== "Enter" || e.shiftKey || e.isComposing || (e as KeyboardEvent & { keyCode?: number }).keyCode === 229) return;
    if (typeof matchMedia === "function" && matchMedia("(pointer: coarse)").matches) return;
    e.preventDefault();
    if (props.sending) {
      props.onBlockedSend?.("sending");
      return;
    }
    if (props.sendUnsupported) {
      props.onBlockedSend?.(props.disconnected ? "disconnected" : "unsupported");
      return;
    }
    form?.requestSubmit();
  };
  const coarse = typeof matchMedia === "function" && matchMedia("(pointer: coarse)").matches;
  const sendLabel = () => props.sending ? "发送中" : props.retrySend ? "重试确认上一条" : "发送";
  const stopTitle = () => (props.stopUnsupported ? "当前服务不支持停止" : props.running ? "停止当前回合" : "当前没有运行中的回合");
  const expiring = () => props.ultra?.expiring;
  return (
    <form ref={form} class="composer" onSubmit={props.onSubmit} onDragOver={e=>{if(e.dataTransfer?.types.includes("Files"))e.preventDefault();}} onDrop={e=>{if(e.dataTransfer?.files.length){e.preventDefault();props.onFiles?.(Array.from(e.dataTransfer.files));}}}>
      <Show when={props.running || expiring()}>
        <div class="composer-strip">
          <Show when={props.running}>
            <div class="strip-delivery"><span class="strip-label" aria-hidden="true">运行中发送</span><DeliveryToggle value={props.delivery} onChange={props.onDelivery} /></div>
          </Show>
          <Show when={expiring()}>{(ex) => (
            <div class="ultra-quota-shortcut">
              <span class="ultra-quota-info" title={`${ex().bucketLabel} · ${ex().windowLabel} 剩余 ${ex().remainingPercent}%，将于 ${formatQuotaResetClock(ex().resetAtMs, props.ultra?.nowMs)} 重置`}>
                {ex().bucketLabel} · {ex().windowLabel}余 {ex().remainingPercent}% · {formatQuotaResetClock(ex().resetAtMs, props.ultra?.nowMs)} 重置
              </span>
              <button
                type="button"
                class="ultra-until-btn"
                aria-pressed={props.ultra?.enabled === true && props.ultra.untilMs === ex().resetAtMs}
                disabled={props.ultra?.disabled}
                title={`开启 Ultra 并将预算设至 ${ex().bucketLabel}（${ex().windowLabel}）重置前`}
                onClick={() => ex().onUseUntilReset()}
              >
                用到重置前
              </button>
            </div>
          )}</Show>
        </div>
      </Show>
      {props.attachments}
      <textarea
        ref={area}
        rows={1}
        aria-label="消息输入框"
        placeholder={props.running ? props.delivery === "steer" ? coarse ? "插话：打断当前输出立即送达" : "回合运行中，发送的消息会打断当前输出并立即送达" : coarse ? "排队：当前工具结束后送达" : "回合运行中，发送的消息会在当前工具结束后送达" : coarse ? "输入消息" : "输入消息，Enter 发送，Shift+Enter 换行"}
        value={props.text}
        onInput={(e) => { props.onText(e.currentTarget.value); grow(); }}
        onFocus={props.onFocus}
        onKeyDown={onKey}
        onPaste={e=>{const files=Array.from(e.clipboardData?.files??[]);const plan=pasteHandling(files.length,e.clipboardData?.getData("text/plain")??"");if(plan.attach){if(!plan.keepDefault)e.preventDefault();props.onFiles?.(files);}}}
      />
      <div class="composer-bar">
        <div class="bar-left">{props.attachButton}{props.left}</div>
        <div class="composer-actions">
          <Show when={props.ultra}>{(ultra) => (
            <div class="ultra-controls">
              <button type="button" class="ultra-toggle" aria-pressed={ultra().enabled}
                title="不计成本打磨：并发子代理审查，直到收敛"
                disabled={ultra().disabled} onClick={() => ultra().onToggle()}>
                <Show when={ultra().enabled}><span class="ultra-mark" aria-hidden="true" /></Show>
                Ultra
                <Show when={ultra().enabled && typeof ultra().untilMs === "number"}>
                  <span class="ultra-until-tag">至 {formatQuotaResetClock(ultra().untilMs!, ultra().nowMs)}</span>
                </Show>
              </button>
            </div>
          )}</Show>
          {props.right}
          <div class="composer-go">
            <Show when={props.running || props.stopping}>
              <button
                type="button"
                class="stop-btn active"
                disabled={props.disconnected || props.stopping || !props.running || props.stopUnsupported}
                aria-label={props.stopping ? "正在停止" : "停止"}
                title={props.disconnected ? "连接已断开，等待重新连接" : stopTitle()}
                onClick={props.onStop}
              >
                <Icon name="stop" size={14} />
                <span class="stop-text">{props.stopping ? "正在停止…" : props.stopUnsupported ? "停止不可用" : "停止"}</span>
              </button>
            </Show>
            <button
              type="submit"
              class={`send-btn${props.sending ? " is-sending" : ""}`}
              aria-label={sendLabel()}
              title={props.disconnected ? "连接已断开，等待重新连接" : props.sendUnsupported ? "当前服务不支持发送" : sendLabel()}
              disabled={props.sending || props.sendUnsupported || (!props.retrySend && ((!props.text.trim() && !props.hasAttachments) || props.attachmentsReady === false))}
            >
              <Show when={props.sending} fallback={props.retrySend ? <span class="send-text">重试确认</span> : <Icon name="send" size={16} />}>
                <span class="spinner sm" aria-hidden="true" />
                <span class="send-text">发送中</span>
              </Show>
            </button>
          </div>
        </div>
      </div>
    </form>
  );
}
