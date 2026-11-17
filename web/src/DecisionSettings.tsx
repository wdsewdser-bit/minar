import { For, Show, createSignal, onMount } from "solid-js";
import { decisionNotice, decisionPatch, type DecisionSettings as Settings } from "./decisionCore.ts";
export function DecisionSettings(props: { load: () => Promise<Settings>; save: (config: ReturnType<typeof decisionPatch>, key?: string) => Promise<Settings> }) {
  const [settings, setSettings] = createSignal<Settings>();
  const [key, setKey] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [feedback, setFeedback] = createSignal("");
  onMount(() => { void props.load().then(setSettings).catch(() => setFeedback("当前后端不支持决策设置")); });
  const patch = (value: Partial<Settings>) => setSettings(s => s ? { ...s, ...value } : s);
  const save = async () => {
    const s = settings(); if (!s) return;
    setBusy(true); setFeedback("");
    const secret = key(); setKey("");
    try { setSettings(await props.save(decisionPatch(s), secret || undefined)); setFeedback("已保存 / Saved"); }
    catch { setFeedback("保存失败，请检查连接或改用环境变量引用"); }
    finally { setBusy(false); }
  };
  return <section class="card" aria-label="决策 API">
    <h3>决策 API / Shared decision backend</h3>
    <p class="muted">可选共享后端，默认不使用。启用自动选档、Gemini 预取或提前停止续跑后，会把相关用户消息、回合末回答（预取还含账本与代码片段）发送给 Google Gemini；请确认允许这些数据外发。</p>
    <Show when={settings()}>{s => <>
      <label>预取分流后端<select aria-label="预取分流后端" value={s().prefetch_backend} onChange={e => patch({ prefetch_backend: e.currentTarget.value as Settings["prefetch_backend"] })}>
        <option value="low">low 档模型（默认）</option><option value="gemini">Gemini 决策 API</option>
      </select></label>
      <label><input type="checkbox" aria-label="自动选档" checked={s().auto_tier ?? false} onChange={e=>patch({auto_tier:e.currentTarget.checked})}/>自动决策（默认关闭；仅选择器设为“自动”时生效）</label>
      <Show when={s().auto_tier}><label>自动模式<select aria-label="自动模式" value={s().auto_tier_mode??"effort"} onChange={e=>patch({auto_tier_mode:e.currentTarget.value as Settings["auto_tier_mode"]})}><option value="effort">仅调整当前模型思考强度（默认）</option><option value="tier">切换 low / med / high 档位</option></select></label><label>降档保守策略<select aria-label="降档保守策略" value={s().tier_downgrade_confirmations ?? 2} onChange={e=>patch({tier_downgrade_confirmations:Number(e.currentTarget.value)})}><option value="0">只升不降</option><For each={[2,3,4,5,6,7,8,9,10]}>{n=><option value={n}>连续 {n} 次相同建议才降档</option>}</For></select></label><p class="muted">同一模型仅调思考：Claude / GPT 订阅自由升降。换模型、第三方或 AGY 改思考会重建缓存，默认连续两轮同一降档建议才采用；0 表示只升不降。未知模型或不支持独立 effort 的后端保留现状。仅回合开始调整。</p></Show>
      <label><input type="checkbox" aria-label="影子模式" checked={s().auto_tier_shadow??false} onChange={e=>patch({auto_tier_shadow:e.currentTarget.checked})}/>影子模式（只记录建议，不改变手选；同一次回合前请求）</label>
      <label>升档置信门槛<input aria-label="升档置信门槛" type="number" min="0" max="1" step="0.01" value={s().tier_upgrade_threshold??0.6} onInput={e=>patch({tier_upgrade_threshold:Number(e.currentTarget.value)})}/></label>
      <label>降档置信门槛<input aria-label="降档置信门槛" type="number" min="0" max="1" step="0.01" value={s().tier_downgrade_threshold??0.85} onInput={e=>patch({tier_downgrade_threshold:Number(e.currentTarget.value)})}/></label>
      <label>防滑坡保护轮数<input aria-label="防滑坡保护轮数" type="number" min="0" max="20" value={s().tier_slump_protection_turns??3} onInput={e=>patch({tier_slump_protection_turns:Number(e.currentTarget.value)})}/></label>
      <label><input type="checkbox" aria-label="提前停止自动续跑" checked={s().early_stop ?? false} onChange={e => patch({early_stop:e.currentTarget.checked})}/>提前停止时自动续跑一次（默认关闭；需要用户信息时不续跑）</label>
      <Show when={s().early_stop}><label>续跑阈值（至少 0.85）<input aria-label="自动续跑概率阈值" type="number" min="0.85" max="1" step="0.01" value={s().early_stop_threshold ?? 0.9} onInput={e => patch({early_stop_threshold:Number(e.currentTarget.value)})}/></label><label>回合末决策超时（毫秒）<input aria-label="回合末决策超时" type="number" min="100" max="8000" step="100" value={s().early_stop_timeout_ms ?? 6000} onInput={e => patch({early_stop_timeout_ms:Number(e.currentTarget.value)})}/></label></Show>
      <Show when={s().prefetch_backend === "gemini" || s().early_stop || s().auto_tier}>
        <p>密钥：{s().configured ? "已配置" : "未配置"}（不回显明文）</p>
        <label>环境变量名<input aria-label="决策密钥环境变量" value={s().api_key_env} placeholder="GEMINI_API_KEY" onInput={e => patch({ api_key_env: e.currentTarget.value })} /></label>
        <label>或设置多个新 key（每行一个，仅加密保存；保存后不回显）<textarea aria-label="决策 API 新密钥" style="-webkit-text-security: disc" autocomplete="off" value={key()} onInput={e => setKey(e.currentTarget.value)} /></label>
        <For each={s().keys ?? []}>{k => <p>Key {k.index} · …{k.suffix} · {k.status}<Show when={k.cooldown_until_ms > Date.now()}> · 至 {new Date(k.cooldown_until_ms).toLocaleString()}</Show></p>}</For>
        <p class="muted">按顺序读取 User 环境变量 GEMINI_API_KEY、GEMINI_API_KEY_2、GEMINI_API_KEY_3…，遇到第一个缺失序号停止。每日限额在太平洋时间零点恢复。</p>
        <label><input type="checkbox" aria-label="省钱预取第二阶段" checked={s().prefetch_next ?? false} onChange={e => patch({prefetch_next:e.currentTarget.checked})}/>省钱预取第二阶段（本地优先、进度与跳过；默认关闭）</label>
        <Show when={s().prefetch_next}><label><input type="checkbox" aria-label="预取净成本门槛" checked={s().prefetch_cost_gate ?? true} onChange={e => patch({prefetch_cost_gate:e.currentTarget.checked})}/>净成本门槛（同价不派子代理；仅故障验收时关闭）</label></Show>
        <label>预取阈值<input aria-label="预取阈值" type="number" min="0" max="1" step="0.05" value={s().prefetch_threshold} onInput={e => patch({ prefetch_threshold: Number(e.currentTarget.value) })} /></label>
        <Show when={s().prefetch_next}><details><summary>净收益估算单价（USD / 百万 token）</summary><p>这些是可覆盖的费用假设，不是账单。配置键 prefetch_prices 使用精确 provider/model；未知价格不派子代理。调查预算：6500 缓存写入 + 1000 输出；另扣 1000 token 注入费用。可在 config.json 或 decision.set 中覆盖单价。</p><pre>{JSON.stringify(s().prefetch_prices ?? {}, null, 2)}</pre></details></Show>
        <label>文件相关性阈值<input aria-label="文件相关性阈值" type="number" min="0" max="1" step="0.05" value={s().relevance_threshold} onInput={e => patch({ relevance_threshold: Number(e.currentTarget.value) })} /></label>
        <label>预取模式<select aria-label="预取模式" value={s().prefetch_mode ?? "agent"} onChange={e => {
          const mode = e.currentTarget.value as Settings["prefetch_mode"];
          patch({ prefetch_mode: mode, ...(mode !== "agent" ? { prefetch_locate: mode } : {}) });
        }}>
          <option value="agent">agent 只读调查子代理（默认）</option><option value="local">local 本地 grep 定位</option><option value="low">low 档模型定位</option>
        </select></label>
        <Show when={(s().prefetch_mode ?? "agent") === "agent"}>
          <label>子代理超时（毫秒）<input aria-label="子代理超时" type="number" min="100" max="120000" step="1000" value={s().prefetch_subagent_timeout_ms ?? 30000} onInput={e => patch({ prefetch_subagent_timeout_ms: Number(e.currentTarget.value) })} /></label>
        </Show>
        <Show when={decisionNotice(s())}><p role="status">{decisionNotice(s())}；自动选择回退到保存的基准值；预取按原规则回退，发送不受影响。</p></Show>
      </Show>
      <button type="button" aria-label="保存决策设置" disabled={busy()} onClick={() => void save()}>保存决策设置 / Save</button>
      <button type="button" disabled={busy()} onClick={() => void props.load().then(setSettings)}>刷新配置状态</button>
    </>}</Show>
    <p role="status">{feedback()}</p>
  </section>;
}
