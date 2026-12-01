import { createSignal, onMount, Show } from "solid-js";
import { Toggle } from "./ui.tsx";

export interface QuotaAutomationConfig {
  enabled: boolean;
  threshold_percent: number;
}

export function QuotaAutomationSettings(props: {
  load: () => Promise<QuotaAutomationConfig>;
  save?: (config: QuotaAutomationConfig) => Promise<QuotaAutomationConfig>;
}) {
  const [config, setConfig] = createSignal<QuotaAutomationConfig>();
  const [threshold, setThreshold] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  const [saved, setSaved] = createSignal(false);
  const sync = (value: QuotaAutomationConfig) => {
    setConfig(value);
    setThreshold(String(value.threshold_percent));
  };
  onMount(() => { void props.load().then(sync, e => setError(String(e))); });

  async function save() {
    const draft = config();
    if (!draft || !props.save || busy()) return;
    const percent = Number(threshold());
    if (!Number.isInteger(percent) || percent < 1 || percent > 100) {
      setError("请输入 1–100 的整数百分比。");
      return;
    }
    setBusy(true);
    setSaved(false);
    setError("");
    try {
      sync(await props.save({ ...draft, threshold_percent: percent }));
      setSaved(true);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }

  return <section>
    <h3 class="group-h">额度收尾与自动唤醒</h3>
    <Show when={config()} fallback={<Show when={!error()}><p class="muted">正在读取服务端设置…</p></Show>}>
      {draft => <div class="card">
        <div class="row">
          <div class="row-l"><div>开启额度自动化</div><div class="row-d">5 小时额度达到阈值时安排收尾，周额度达到阈值时请求交接；收尾或额度被拒后，在重置 90 秒后恢复。供应商故障暂停时不唤醒。</div></div>
          <Toggle label="开启额度自动化" checked={draft().enabled} disabled={busy() || !props.save} onChange={enabled => { setConfig({ ...draft(), enabled }); setSaved(false); }} />
        </div>
        <div class="row">
          <div class="row-l"><div>额度使用阈值（%）</div><div class="row-d">默认 90%，同时适用于 5 小时和周额度。</div></div>
          <input type="number" min="1" max="100" step="1" class="num" aria-label="额度使用阈值（%）" value={threshold()} disabled={busy() || !props.save} onInput={e => { setThreshold(e.currentTarget.value); setSaved(false); }} />
        </div>
        <div class="row"><span class="muted">{saved() ? "已保存" : "保存后生效"}</span><span class="spacer" /><button type="button" class="btn-primary btn-sm" disabled={busy() || !props.save} onClick={() => void save()}>{busy() ? "保存中…" : "保存额度设置"}</button></div>
      </div>}
    </Show>
    <Show when={error()}><p class="inline-alert" role="alert">{error()}</p></Show>
  </section>;
}
