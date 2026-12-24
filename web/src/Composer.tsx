import { createEffect, For, type JSX, onCleanup, Show } from "solid-js";
import { pasteHandling } from "./attachmentsCore.ts";
import type { DecisionSettings } from "./decisionCore.ts";
import { ModelChoice, thinkingLabel } from "./ModelChoice.tsx";
import type { ProviderStatus } from "./providerCore.ts";
import { contextRingInfo, formatTurnUsage, type SessionWindow, windowLabel } from "./turnCore.ts";
import type {
  AutoTierSelection,
  ContextUsage,
  ModelPoolItem,
  PendingPermission,
  PermissionDecision,
  PermissionRule,
  TierBindingInfo,
  TierBindingTarget,
  TurnUsageSummary,
} from "./types.ts";
import { Icon, Popover, Select } from "./ui.tsx";
import { type ExpiringQuotaWindow, formatQuotaResetClock } from "./usageCore.ts";

export const POLICY_OPTIONS: Array<[string, string, string]> = [
  ["default", "每次询问", "每个需要权限的操作都弹出审批"],
  ["auto_edits", "自动允许编辑", "文件编辑自动通过，其他操作仍需审批"],
  ["auto_approve", "全部允许", "高风险：所有操作自动通过，不再审批"],
];
export const policyLabel = (id: string | undefined) =>
  POLICY_OPTIONS.find((p) => p[0] === (id ?? "default"))?.[1] ?? id ?? "每次询问";

/** 权限动作的人话名称；没收录的按原名显示 / Plain-language names for permission actions. */
const ACTION_LABELS: Record<string, string> = {
  "shell.exec": "运行命令",
  shell: "运行命令",
  bash: "运行命令",
  "fs.write": "写文件",
  write: "写文件",
  "fs.edit": "修改文件",
  edit: "修改文件",
  apply_patch: "修改文件",
  "fs.read": "读取文件",
  read: "读取文件",
  "net.fetch": "访问网络",
  fetch: "访问网络",
  browser: "使用浏览器",
  run_code: "运行代码",
  subagent: "派发子代理",
};
export const permissionActionLabel = (action: string) => {
  const name = action.replace(/^h\./, ""); // 脚本里的 h.bash 就是 bash / A script's h.bash is the same tool.
  return (
    ACTION_LABELS[name] ?? (name.startsWith("mcp__") ? `调用 MCP 工具 ${name.split("__").slice(1).join(" · ")}` : name)
  );
};

/** 建议规则的按钮文字和说明；文件夹只写最后一级，全路径在说明里 / Button text and tooltip of a suggested rule. */
const ruleLabel = (rule: PermissionRule, action: string) => {
  if (rule.command_prefix)
    return {
      text: `总是允许 ${rule.command_prefix}`,
      title: `本会话里，以“${rule.command_prefix}”开头的命令不再询问；和别的命令连写时仍会询问`,
    };
  const folder = rule.directory ?? "";
  return {
    text: `总是允许改 …${folder.match(/[\\/][^\\/]+(?=[\\/]*$)/)?.[0] ?? folder}`,
    title: `本会话里，在 ${folder} 里“${permissionActionLabel(action)}”不再询问`,
  };
};

/**
 * 审批卡：贴在输入框上沿，和输入框是同一张卡片；一次只显示一张，处理完自动换下一张。
 * 出现时不抢焦点：正在打字的人按 Enter 不会批准。焦点在卡片本身时 Enter = 允许一次，Esc = 拒绝。/
 * Approval card docked on the composer; one at a time; never steals focus.
 */
export function ApprovalCards(props: {
  items: PendingPermission[];
  submitting: Record<string, boolean>;
  unsupported: boolean;
  nowMs?: number;
  /** 长期规则只有管理设备能设，其它设备不显示 / Only a managing device may set lasting rules. */
  canManage: boolean;
  onReply: (id: string, decision: PermissionDecision, rule?: PermissionRule) => void;
}) {
  const busy = (perm: PendingPermission) => props.unsupported || !!props.submitting[perm.permission_id];
  const expiresIn = (perm: PendingPermission) => {
    if (!props.nowMs || !perm.expires_at_ms) return "";
    const sec = Math.max(0, Math.round((perm.expires_at_ms - props.nowMs) / 1000));
    return `${Math.floor(sec / 60)}:${String(sec % 60).padStart(2, "0")} 后过期`;
  };
  return (
    <Show when={props.items[0]}>
      {(perm) => (
        <div
          class="approvals"
          role="alert"
          tabindex="0"
          aria-label={`${props.items.length} 项等你批准`}
          onKeyDown={(e) => {
            // 按住不放只算一次，否则会接着处理排在后面的几项 / A held key counts once, or it would answer the queued cards too.
            if (e.repeat && (e.key === "Enter" || e.key === "Escape")) {
              e.preventDefault();
              e.stopPropagation();
              return;
            }
            if (e.target !== e.currentTarget || busy(perm()) || e.isComposing) return;
            if (e.key === "Enter") {
              e.preventDefault();
              props.onReply(perm().permission_id, "once");
            }
            if (e.key === "Escape") {
              e.preventDefault();
              e.stopPropagation();
              props.onReply(perm().permission_id, "reject");
            }
          }}
        >
          <div class="approval">
            <div class="approval-head">
              <Icon name="shield" size={15} />
              <strong>需要你批准</strong>
              <span class="approval-kind" title={`${perm().action} · 请求 ${perm().permission_id}`}>
                {permissionActionLabel(perm().action)}
              </span>
              <span class="spacer" />
              <Show when={expiresIn(perm())}>
                <span class="approval-timer">{expiresIn(perm())}</span>
              </Show>
              <Show when={props.items.length > 1}>
                <span class="approval-count" title={`还有 ${props.items.length - 1} 项排在后面`}>
                  1 / {props.items.length}
                </span>
              </Show>
            </div>
            <Show
              when={perm().resources.length > 0 && perm().resources.join(", ").trim() !== (perm().preview ?? "").trim()}
            >
              <div class="approval-what mono wrap">{perm().resources.join(", ")}</div>
            </Show>
            <Show when={perm().preview}>
              <pre class="approval-preview">{perm().preview}</pre>
            </Show>
            <div class="approval-actions">
              <button
                type="button"
                class="btn-primary btn-sm"
                disabled={busy(perm())}
                onClick={() => props.onReply(perm().permission_id, "once")}
              >
                允许一次
              </button>
              <Show when={props.canManage}>
                <Show when={perm().suggested_rule}>
                  {(rule) => (
                    <button
                      type="button"
                      class="btn-secondary btn-sm approval-rule"
                      disabled={busy(perm())}
                      title={ruleLabel(rule(), perm().action).title}
                      onClick={() => props.onReply(perm().permission_id, "always", rule())}
                    >
                      <span>{ruleLabel(rule(), perm().action).text}</span>
                    </button>
                  )}
                </Show>
                <button
                  type="button"
                  class="btn-secondary btn-sm"
                  disabled={busy(perm())}
                  title="本会话里同类操作不再询问"
                  onClick={() => props.onReply(perm().permission_id, "always")}
                >
                  {perm().suggested_rule ? `总是允许${permissionActionLabel(perm().action)}` : "本会话总是允许"}
                </button>
              </Show>
              <button
                type="button"
                class="btn-danger-ghost btn-sm"
                disabled={busy(perm())}
                onClick={() => props.onReply(perm().permission_id, "reject")}
              >
                拒绝
              </button>
            </div>
          </div>
        </div>
      )}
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
  const tierValue = () => (tierMode() && props.selection.tier_auto ? "auto" : (props.baselineTier ?? ""));
  const row = (label: string, control: JSX.Element) =>
    props.layout === "sheet" ? (
      <div class="sheet-row">
        <span class="sheet-k">{label}</span>
        <div class="sheet-v">{control}</div>
      </div>
    ) : (
      control
    );
  return (
    <>
      <Show when={props.hasSession}>
        {row(
          "档位",
          <Select
            ariaLabel="会话档位"
            placement="bottom-end"
            width={220}
            disabled={props.updating || props.running}
            value={tierValue()}
            onChange={props.onTier}
            options={[
              ...(tierMode() ? [{ value: "auto", label: `自动（基准 ${props.selection.baseline_tier}）` }] : []),
              ...props.tiers.map((t) => ({
                value: t.tier,
                label: t.tier,
                hint: props.tierReady(t.tier) ? t.primary.model_id : "未配置",
                disabled: !props.tierReady(t.tier),
              })),
            ]}
          />,
        )}
        <div class="sheet-row stack">
          <span class="sheet-k">模型与思考</span>
          <div class="sheet-v wrap-v">
            <ModelChoice
              target={props.target}
              providers={props.providers}
              pool={props.pool}
              disabled={props.updating || props.running}
              autoThinkingEnabled={effortMode()}
              autoThinking={props.selection.effort_auto}
              thinkingBaseline={props.selection.baseline_effort}
              onAutoThinking={props.onAutoThinking}
              onRecheck={props.onRecheck}
              onConfigure={props.onConfigure}
              onChange={props.onModel}
            />
          </div>
        </div>
        <Show when={props.autoConfig?.auto_tier && (props.selection.effort_auto || props.selection.tier_auto)}>
          {row(
            "自动回退基准",
            <Select
              ariaLabel="自动回退基准"
              placement="bottom-end"
              width={200}
              value={tierMode() ? props.selection.baseline_tier : props.selection.baseline_effort}
              onChange={props.onBaseline}
              options={(tierMode() ? ["low", "med", "high"] : ["off", "low", "medium", "high", "xhigh", "max"]).map(
                (v) => ({ value: v, label: tierMode() ? v : thinkingLabel(v) }),
              )}
            />,
          )}
        </Show>
        {row(
          "权限",
          <Select
            ariaLabel="权限模式"
            placement="bottom-end"
            width={260}
            disabled={props.updating}
            value={props.policyId ?? "default"}
            onChange={props.onPolicy}
            options={POLICY_OPTIONS.map(([id, label, desc]) => ({ value: id, label, hint: desc }))}
          />,
        )}
      </Show>
      {row(
        "运行中发送",
        <Select
          ariaLabel="运行中发送方式"
          placement="bottom-end"
          width={240}
          value={props.delivery}
          onChange={(v) => props.onDelivery(v as "queue" | "steer")}
          options={[
            { value: "queue", label: "排队", hint: "等当前工具结束后送达" },
            { value: "steer", label: "插话", hint: "打断当前输出立即送达，运行中的工具转入后台" },
          ]}
        />,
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
      label={
        <>
          <Icon name={id() === "default" ? "shield" : "lock"} size={13} />
          <span>{policyLabel(id())}</span>
          <Icon name="down" size={11} class="select-caret" />
        </>
      }
    >
      {(close) => (
        <div class="menu">
          <For each={POLICY_OPTIONS}>
            {([pid, label, desc]) => (
              <button
                type="button"
                role="menuitemradio"
                aria-checked={pid === id()}
                class={`menu-item perm-item${pid === id() ? " on" : ""}${pid === "auto_approve" ? " danger" : ""}`}
                onClick={() => {
                  close();
                  if (pid !== id()) props.onPolicy(pid);
                }}
              >
                <span class="perm-text">
                  <b>{label}</b>
                  <small>{desc}</small>
                </span>
                <Show when={pid === id()}>
                  <Icon name="check" size={14} class="select-check" />
                </Show>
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
      <button
        type="button"
        role="radio"
        aria-checked={props.value === "queue"}
        class={props.value === "queue" ? "on" : ""}
        title="等当前工具结束后送达"
        onClick={() => props.onChange("queue")}
      >
        排队
      </button>
      <button
        type="button"
        role="radio"
        aria-checked={props.value === "steer"}
        class={props.value === "steer" ? "on" : ""}
        title="打断当前输出立即送达，运行中的工具转入后台"
        onClick={() => props.onChange("steer")}
      >
        插话
      </button>
    </div>
  );
}

/** 额度快到期时状态行里的提示 / Status-line note shown when a quota window is about to reset. */
export function QuotaExpiry(props: { expiring: ExpiringQuotaWindow; nowMs?: number }) {
  const clock = () => formatQuotaResetClock(props.expiring.resetAtMs, props.nowMs);
  return (
    <span
      class="quota-expiry"
      title={`${props.expiring.bucketLabel} · ${props.expiring.windowLabel} 剩余 ${props.expiring.remainingPercent}%，将于 ${clock()} 重置`}
    >
      {props.expiring.bucketLabel} · {props.expiring.windowLabel}余 {props.expiring.remainingPercent}% · {clock()} 重置
    </span>
  );
}

const kTokens = (n: number) =>
  n >= 1_000_000
    ? (n / 1_000_000).toFixed(1) + "M"
    : n >= 1000
      ? (n / 1000).toFixed(n >= 100_000 ? 0 : 1) + "k"
      : String(n);

/**
 * 上下文用量条：当前窗口用量、第几窗（换窗标记）和本次运行的用量。handoffPercent 是换窗触发点在条上的位置，
 * 后端还没给这个字段时不画；费用同理 / Context meter: usage of the current window, the window number,
 * the switch point (when the server reports it) and this run's usage. Cost is shown once the server reports it.
 */
export function ContextMeter(props: {
  usage?: ContextUsage | null;
  window?: SessionWindow;
  run?: TurnUsageSummary;
  handoffPercent?: number | null;
  costUsd?: number | null;
  onClick?: () => void;
}) {
  const info = () => contextRingInfo(props.usage);
  const runText = () => {
    const r = props.run;
    if (!r) return "";
    return (
      `本次 ↑${kTokens(r.input_tokens)} ↓${kTokens(r.output_tokens)}` +
      (typeof props.costUsd === "number" ? ` · $${props.costUsd.toFixed(props.costUsd < 1 ? 3 : 2)}` : "")
    );
  };
  const label = () =>
    [
      props.window ? windowLabel(props.window) + "。" : "",
      info()?.label ?? "",
      typeof props.handoffPercent === "number" ? `；用到约 ${Math.round(props.handoffPercent)}% 时换窗` : "",
      props.run ? "。本次运行：" + formatTurnUsage(props.run).text : "",
      typeof props.costUsd === "number" ? `，费用约 $${props.costUsd.toFixed(3)}` : "",
    ].join("");
  return (
    <Show when={info()}>
      {(i) => (
        <span
          class={`ctx-ring ctx-meter tone-${i().tone}${props.onClick ? " clickable" : ""}`}
          tabindex="0"
          role={props.onClick ? "button" : "img"}
          aria-label={label()}
          data-tip={label()}
          onClick={(e) => {
            if (props.onClick) props.onClick();
            else e.currentTarget.focus();
          }}
          onKeyDown={(e) => {
            if (e.key === "Escape") e.currentTarget.blur();
            if (props.onClick && (e.key === "Enter" || e.key === " ")) {
              e.preventDefault();
              props.onClick();
            }
          }}
        >
          <Show when={props.window}>
            {(win) => (
              <span class="ctx-win" classList={{ "is-later": win().number > 1 }}>
                窗 {win().number}
                {win().fromStart ? "" : "+"}
              </span>
            )}
          </Show>
          <span class="ctx-bar" aria-hidden="true" classList={{ unknown: i().percent === null }}>
            <span class="ctx-bar-fill" style={{ width: `${i().percent ?? 0}%` }} />
            <Show when={typeof props.handoffPercent === "number"}>
              <span class="ctx-bar-mark" style={{ left: `${Math.min(100, Math.max(0, props.handoffPercent!))}%` }} />
            </Show>
          </span>
          <span class="ctx-pct">{i().percent !== null ? Math.round(i().percent!) + "%" : "—"}</span>
          <Show when={runText()}>
            <span class="ctx-run">{runText()}</span>
          </Show>
        </span>
      )}
    </Show>
  );
}

/**
 * 输入框：Enter 发送（输入法组字中不发送）；上沿只可能有审批卡；底栏左侧附件、权限、运行中的排队 | 插话，
 * 右侧 Ultra、模型·思考、停止与发送。上下文用量、额度和运行状态在输入框下面的状态行。/
 * Composer: only an approval card may sit on top; the bar holds attachments, policy, queue|steer, Ultra, model, stop and send.
 */
export function Composer(props: {
  /** 贴在输入框上沿的审批卡 / Approval card docked on top. */
  approval?: JSX.Element;
  attachments?: JSX.Element;
  attachButton?: JSX.Element;
  hasAttachments?: boolean;
  attachmentsReady?: boolean;
  onFiles?: (files: File[]) => void;
  text: string;
  onText: (v: string) => void;
  onCompositionChange?: (composing: boolean) => void;
  onSubmit: (e: Event) => void;
  onFocus: () => void;
  onBlur?: () => void;
  sending?: boolean;
  retrySend?: boolean;
  disconnected?: boolean;
  onBlockedSend?: (reason: "sending" | "disconnected" | "unsupported" | "route") => void;
  routeChecking?: boolean;
  sendUnsupported: boolean;
  running: boolean;
  delivery: "queue" | "steer";
  onDelivery: (v: "queue" | "steer") => void;
  stopping: boolean;
  stopUnsupported: boolean;
  onStop: () => void;
  ultra?: {
    enabled: boolean;
    disabled: boolean;
    onToggle: () => void;
  };
  left?: JSX.Element;
  right?: JSX.Element;
}) {
  // 拖放由整个窗口接收（App 里的整窗拖放），表单不再单独处理，免得加两次 / Drops are handled window-wide in App.
  let area: HTMLTextAreaElement | undefined;
  let form: HTMLFormElement | undefined;
  onCleanup(() => props.onCompositionChange?.(false));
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
    if (e.key !== "Enter" || e.shiftKey || e.isComposing || (e as KeyboardEvent & { keyCode?: number }).keyCode === 229)
      return;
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
    if (props.routeChecking) {
      props.onBlockedSend?.("route");
      return;
    }
    form?.requestSubmit();
  };
  const coarse = typeof matchMedia === "function" && matchMedia("(pointer: coarse)").matches;
  const sendLabel = () => (props.sending ? "发送中" : props.retrySend ? "重试确认上一条" : "发送");
  const stopTitle = () =>
    props.stopUnsupported ? "当前服务不支持停止" : props.running ? "停止当前回合" : "当前没有运行中的回合";
  return (
    <form ref={form} class="composer" onSubmit={props.onSubmit}>
      {props.approval}
      {props.attachments}
      <textarea
        ref={area}
        rows={1}
        aria-label="消息输入框"
        placeholder={
          props.running
            ? props.delivery === "steer"
              ? coarse
                ? "插话：打断当前输出立即送达"
                : "回合运行中，发送的消息会打断当前输出并立即送达"
              : coarse
                ? "排队：当前工具结束后送达"
                : "回合运行中，发送的消息会在当前工具结束后送达"
            : coarse
              ? "输入消息"
              : "输入消息，Enter 发送，Shift+Enter 换行"
        }
        value={props.text}
        onInput={(e) => {
          props.onText(e.currentTarget.value);
          grow();
        }}
        onCompositionStart={() => props.onCompositionChange?.(true)}
        onCompositionEnd={() => props.onCompositionChange?.(false)}
        onFocus={props.onFocus}
        onBlur={props.onBlur}
        onKeyDown={onKey}
        onPaste={(e) => {
          const files = Array.from(e.clipboardData?.files ?? []);
          const plan = pasteHandling(files.length, e.clipboardData?.getData("text/plain") ?? "");
          if (plan.attach) {
            if (!plan.keepDefault) e.preventDefault();
            props.onFiles?.(files);
          }
        }}
      />
      <div class={`composer-bar${props.running || props.stopping ? " has-stop" : ""}`}>
        <div class="bar-left">
          {props.attachButton}
          {props.left}
          <Show when={props.running}>
            <DeliveryToggle value={props.delivery} onChange={props.onDelivery} />
          </Show>
        </div>
        <div class="composer-actions">
          <Show when={props.ultra}>
            {(ultra) => (
              <div class="ultra-controls">
                <button
                  type="button"
                  class="ultra-toggle"
                  aria-pressed={ultra().enabled}
                  title="不计成本打磨：并发子代理审查，直到收敛"
                  disabled={ultra().disabled}
                  onClick={() => ultra().onToggle()}
                >
                  <Show when={ultra().enabled}>
                    <span class="ultra-mark" aria-hidden="true" />
                  </Show>
                  Ultra
                </button>
              </div>
            )}
          </Show>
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
                <span class="stop-text">
                  {props.stopping ? "正在停止…" : props.stopUnsupported ? "停止不可用" : "停止"}
                </span>
              </button>
            </Show>
            <button
              type="submit"
              class={`send-btn${props.sending ? " is-sending" : ""}`}
              aria-label={sendLabel()}
              title={
                props.disconnected
                  ? "连接已断开，等待重新连接"
                  : props.sendUnsupported
                    ? "当前服务不支持发送"
                    : props.routeChecking
                      ? "正在检查当前模型"
                      : sendLabel()
              }
              disabled={
                props.sending ||
                props.sendUnsupported ||
                props.routeChecking ||
                (!props.retrySend &&
                  ((!props.text.trim() && !props.hasAttachments) || props.attachmentsReady === false))
              }
            >
              <Show
                when={props.sending}
                fallback={props.retrySend ? <span class="send-text">重试确认</span> : <Icon name="send" size={16} />}
              >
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
