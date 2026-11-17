import { For, Show, createEffect, type JSX } from "solid-js";
import { ModelChoice, thinkingLabel } from "./ModelChoice.tsx";
import type { DecisionSettings } from "./decisionCore.ts";
import type { ProviderStatus } from "./providerCore.ts";
import type { AutoTierSelection, PendingPermission, PermissionDecision, TierBindingInfo, TierBindingTarget } from "./types.ts";
import { Icon } from "./ui.tsx";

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

/** 输入框下的会话控件：档位·模型、思考、权限、排队／插话 / Session controls under the composer. */
export function SessionControls(props: SessionControlsProps) {
  const tierMode = () => !!props.autoConfig?.auto_tier && props.autoConfig?.auto_tier_mode === "tier";
  const effortMode = () => !!props.autoConfig?.auto_tier && (props.autoConfig?.auto_tier_mode ?? "effort") === "effort";
  const tierValue = () => (tierMode() && props.selection.tier_auto ? "auto" : props.baselineTier);
  const row = (label: string, control: JSX.Element) =>
    props.layout === "sheet" ? <div class="sheet-row"><span class="sheet-k">{label}</span><div class="sheet-v">{control}</div></div> : control;
  return (
    <>
      <Show when={props.hasSession}>
        {row("档位",
          <label class="pill-select" title="会话档位">
            <span class="pill-k">档位</span>
            <select aria-label="会话档位" disabled={props.updating || props.running} value={tierValue()} onChange={(e) => props.onTier(e.currentTarget.value)}>
              <Show when={tierMode()}><option value="auto">自动（基准 {props.selection.baseline_tier}）</option></Show>
              <For each={props.tiers}>{(t) => <option value={t.tier} disabled={!props.tierReady(t.tier)}>{t.tier}{props.tierReady(t.tier) ? "" : " · 未配置"}</option>}</For>
            </select>
            <Icon name="down" size={13} class="pill-caret" />
          </label>,
        )}
        {props.layout === "sheet" ? (
          <div class="sheet-row stack">
            <span class="sheet-k">模型与思考</span>
            <div class="sheet-v wrap-v">
              <ModelChoice target={props.target} providers={props.providers} disabled={props.updating || props.running} autoThinkingEnabled={effortMode()} autoThinking={props.selection.effort_auto} thinkingBaseline={props.selection.baseline_effort} onAutoThinking={props.onAutoThinking} onRecheck={props.onRecheck} onConfigure={props.onConfigure} onChange={props.onModel} />
            </div>
          </div>
        ) : (
          <ModelChoice compact target={props.target} providers={props.providers} disabled={props.updating || props.running} autoThinkingEnabled={effortMode()} autoThinking={props.selection.effort_auto} thinkingBaseline={props.selection.baseline_effort} onAutoThinking={props.onAutoThinking} onRecheck={props.onRecheck} onConfigure={props.onConfigure} onChange={props.onModel} />
        )}
        <Show when={props.autoConfig?.auto_tier && (props.selection.effort_auto || props.selection.tier_auto)}>
          {row("自动回退基准",
            <label class="pill-select" title="自动不可用时回退到的基准">
              <span class="pill-k">基准</span>
              <select aria-label="自动回退基准" value={tierMode() ? props.selection.baseline_tier : props.selection.baseline_effort} onChange={(e) => props.onBaseline(e.currentTarget.value)}>
                <For each={tierMode() ? ["low", "med", "high"] : ["off", "low", "medium", "high", "xhigh"]}>{(v) => <option value={v}>{tierMode() ? v : thinkingLabel(v)}</option>}</For>
              </select>
              <Icon name="down" size={13} class="pill-caret" />
            </label>,
          )}
        </Show>
        {row("权限",
          <label class="pill-select" title={POLICY_OPTIONS.find((p) => p[0] === (props.policyId ?? "default"))?.[2]}>
            <span class="pill-k">权限</span>
            <select aria-label="权限模式" disabled={props.updating} value={props.policyId ?? "default"} onChange={(e) => props.onPolicy(e.currentTarget.value)}>
              <For each={POLICY_OPTIONS}>{([id, label, desc]) => <option value={id} title={desc}>{label}</option>}</For>
            </select>
            <Icon name="down" size={13} class="pill-caret" />
          </label>,
        )}
      </Show>
      {row("运行中发送",
        <label class="pill-select" title="排队：等当前回合结束再处理；插话：立即插入并影响当前回合">
          <span class="pill-k">运行中</span>
          <select aria-label="运行中发送方式" value={props.delivery} onChange={(e) => props.onDelivery(e.currentTarget.value as "queue" | "steer")}>
            <option value="queue" title="等当前回合结束再处理">排队</option>
            <option value="steer" title="立即插入并影响当前回合">插话</option>
          </select>
          <Icon name="down" size={13} class="pill-caret" />
        </label>,
      )}
    </>
  );
}

/** 输入框：Enter 发送（输入法组字中不发送），停止按钮常驻 / Composer with IME-safe Enter and a resident stop button. */
export function Composer(props: {
  attachments?: JSX.Element;
  hasAttachments?: boolean;
  attachmentsReady?: boolean;
  onFiles?: (files: File[]) => void;
  text: string;
  onText: (v: string) => void;
  onSubmit: (e: Event) => void;
  onFocus: () => void;
  sendUnsupported: boolean;
  running: boolean;
  delivery: "queue" | "steer";
  stopping: boolean;
  stopUnsupported: boolean;
  onStop: () => void;
  controls: JSX.Element;
  mobileSummary: string;
  onOpenControls: () => void;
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
    form?.requestSubmit();
  };
  const coarse = typeof matchMedia === "function" && matchMedia("(pointer: coarse)").matches;
  const stopTitle = () => (props.stopUnsupported ? "当前服务不支持停止" : props.running ? "停止当前回合" : "当前没有运行中的回合");
  return (
    <form ref={form} class="composer" onSubmit={props.onSubmit} onDragOver={e=>{if(e.dataTransfer?.types.includes("Files"))e.preventDefault();}} onDrop={e=>{if(e.dataTransfer?.files.length){e.preventDefault();props.onFiles?.(Array.from(e.dataTransfer.files));}}}>
      {props.attachments}
      <textarea
        ref={area}
        rows={1}
        aria-label="消息输入框"
        placeholder={props.running ? props.delivery === "steer" ? "回合运行中，发送的消息会插话到当前回合" : "回合运行中，发送的消息会排队到下一回合" : coarse ? "输入消息" : "输入消息，Enter 发送，Shift+Enter 换行"}
        value={props.text}
        onInput={(e) => { props.onText(e.currentTarget.value); grow(); }}
        onFocus={props.onFocus}
        onKeyDown={onKey}
        onPaste={e=>{const files=Array.from(e.clipboardData?.files??[]);if(files.length){e.preventDefault();props.onFiles?.(files);}}}
      />
      <div class="composer-bar">
        <div class="controls">{props.controls}</div>
        <button type="button" class="pill-select mobile-summary" aria-label="会话设置" onClick={props.onOpenControls}>
          <span class="truncate">{props.mobileSummary}</span>
          <Icon name="down" size={13} />
        </button>
        <div class="composer-actions">
          <button
            type="button"
            class={props.running ? "stop-btn active" : "stop-btn"}
            disabled={props.stopping || !props.running || props.stopUnsupported}
            aria-label={props.stopping ? "正在停止" : "停止"}
            title={stopTitle()}
            onClick={props.onStop}
          >
            <Icon name="stop" size={14} />
            <span class="stop-text">{props.stopping ? "正在停止…" : props.stopUnsupported ? "停止不可用" : "停止"}</span>
          </button>
          <button type="submit" class="send-btn" aria-label="发送" title={props.sendUnsupported ? "当前服务不支持发送" : "发送"} disabled={props.sendUnsupported || (!props.text.trim() && !props.hasAttachments) || props.attachmentsReady===false}>
            <Icon name="send" size={16} />
          </button>
        </div>
      </div>
    </form>
  );
}
