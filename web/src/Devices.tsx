import { createEffect, createMemo, createSignal, For, onCleanup, Show, untrack } from "solid-js";
import {
  absolutePairUrl,
  type DeviceRow,
  describeScopes,
  formatCountdown,
  formatPairCode,
  groupLocalBrowsers,
  isRevoked,
  type PairInfo,
  PHONE_PAIR_SCOPES,
  pairRemainingMs,
  ROOT_DEVICE_ID,
} from "./pairingCore.ts";
import { qrSvg } from "./qr.ts";
import { visibleClock } from "./visibility.ts";

export interface DevicesProps {
  connected: boolean;
  createPair: () => Promise<PairInfo>;
  listDevices: () => Promise<DeviceRow[]>;
  revokeDevice: (deviceId: string) => Promise<void>;
  onNotice: (message: string) => void;
}

function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function formatTime(ms: number | null | undefined): string {
  if (!ms) return "—";
  return new Date(ms).toLocaleString();
}

/** 电脑端配对与设备管理页：一次性短码 + 二维码 + 撤销 / Desktop pairing and device management. */
export function Devices(props: DevicesProps) {
  const [pair, setPair] = createSignal<PairInfo | null>(null);
  const [devices, setDevices] = createSignal<DeviceRow[]>([]);
  const [busy, setBusy] = createSignal<string | null>(null);
  const [nowMs, setNowMs] = createSignal(Date.now());
  const [confirmId, setConfirmId] = createSignal<string | null>(null);
  const [result, setResult] = createSignal("");

  const groupedDevices = createMemo(() => groupLocalBrowsers(devices()));

  const remaining = createMemo(() => pairRemainingMs(pair()?.expires_at_ms ?? null, nowMs()));
  const expired = createMemo(() => pair() !== null && remaining() <= 0);
  const qrMarkup = createMemo(() => {
    const info = pair();
    if (!info?.phone_entry_ready || !info.pair_url) return "";
    const url = absolutePairUrl(info.pair_url, window.location.origin);
    try {
      return qrSvg(url, {
        scale: 5,
        margin: 4,
        label: "手机配对二维码",
      });
    } catch {
      // 载荷过长等情况下退回手输短码 / Fall back to the typed code when the payload cannot be encoded.
      return "";
    }
  });

  async function refresh() {
    if (!props.connected) return;
    try {
      setDevices(await props.listDevices());
    } catch (err) {
      props.onNotice(errorText(err));
    }
  }

  createEffect(() => {
    if (!pair() || expired()) return;
    onCleanup(visibleClock(() => setNowMs(Date.now()), 1000));
  });

  // Connecting only refreshes the list; the button owns pair creation.
  createEffect(() => {
    if (props.connected) void untrack(refresh);
  });

  async function handleCreate() {
    if (!props.connected || busy()) return;
    setBusy("pair");
    try {
      const info = await props.createPair();
      setPair(info);
      setNowMs(Date.now());
    } catch (err) {
      props.onNotice(errorText(err));
    } finally {
      setBusy(null);
    }
  }

  async function handleRevoke(id: string) {
    // 撤销不可恢复，先点一次进入确认态 / Revoking is irreversible: first click arms a confirmation.
    if (confirmId() !== id) {
      setConfirmId(id);
      setTimeout(() => setConfirmId((v) => (v === id ? null : v)), 5000);
      return;
    }
    setConfirmId(null);
    setBusy(id);
    setResult("");
    try {
      await props.revokeDevice(id);
      await refresh();
      setResult(`已撤销设备 ${id.slice(0, 8)}`);
    } catch (err) {
      setResult(`撤销失败：${errorText(err)}`);
      props.onNotice(errorText(err));
    } finally {
      setBusy(null);
    }
  }

  const renderDevice = (device: DeviceRow) => (
    <div class={isRevoked(device) ? "row device-row revoked" : "row device-row"}>
      <div class="row-l">
        <div>
          <strong>{device.label}</strong> <span class="mono muted">{device.id.slice(0, 8)}</span>
        </div>
        <div class="row-d">
          权限：{describeScopes(device.scopes)} · 创建：{formatTime(device.created_at_ms)} · 最近使用：
          {formatTime(device.last_seen_ms)}
        </div>
        <Show when={isRevoked(device)}>
          <span class="tag warn">已撤销</span>
        </Show>
      </div>
      {/* auth.key 对应的根设备不能被撤销 / The root device bound to auth.key cannot be revoked. */}
      <Show when={device.id !== ROOT_DEVICE_ID} fallback={<span class="tag">根设备，不可撤销</span>}>
        <button
          type="button"
          class={confirmId() === device.id ? "btn-danger btn-sm" : "btn-danger-ghost btn-sm"}
          disabled={!props.connected || isRevoked(device) || busy() === device.id}
          onClick={() => void handleRevoke(device.id)}
        >
          {busy() === device.id ? "撤销中…" : confirmId() === device.id ? "确认撤销" : "撤销"}
        </button>
      </Show>
    </div>
  );

  const lanHint =
    "手机入口未就绪：未开启 LAN 或网卡尚未就绪。电脑可继续使用；下次启动加 --lan 或 --lan-address 私网IP --save-lan。仅限可信局域网/VPN，勿开放公网端口。";

  return (
    <div class="device-panel">
      <h3 class="group-h">手机配对</h3>
      <section class="card pad">
        <div class="sec-head">
          <div>
            <strong>一次性配对码</strong>
            <p class="row-d">
              手机能访问电脑入口即可（同一局域网或已有 VPN）；扫码自动配对，8 位码两分钟内有效且只能用一次。
            </p>
          </div>
          <button
            type="button"
            class="btn-primary btn-sm"
            disabled={!props.connected || busy() === "pair"}
            onClick={handleCreate}
          >
            {busy() === "pair" ? "生成中…" : pair() ? "重新生成" : "生成配对码"}
          </button>
        </div>
        <Show
          when={pair()}
          fallback={<p class="empty-hint">{props.connected ? "还没有生成配对码" : "未连接，暂时无法生成配对码"}</p>}
        >
          {(info) => (
            <div class="pair-grid">
              <Show
                when={qrMarkup()}
                fallback={
                  <div class="qr-box qr-fallback">
                    {info().phone_entry_ready ? "二维码不可用，请手输短码" : lanHint}
                  </div>
                }
              >
                <div class="qr-box" innerHTML={qrMarkup()} />
              </Show>
              <div class="pair-details">
                <div class="pair-code" aria-label="配对码">
                  {formatPairCode(info().code)}
                </div>
                <div class="muted">权限：{describeScopes([...PHONE_PAIR_SCOPES])}</div>
                <Show when={!expired()} fallback={<div class="warn-text">已过期，请重新生成</div>}>
                  <div class="muted">
                    剩余 <span class="mono">{formatCountdown(remaining())}</span>
                  </div>
                </Show>
                <div class="muted mono pair-url">
                  {info().phone_entry_ready && info().pair_url
                    ? absolutePairUrl(info().pair_url!, window.location.origin)
                    : ""}
                </div>
                <Show when={info().lan_url} fallback={<div class="inline-alert">{lanHint}</div>}>
                  <div class="muted">
                    局域网：<span class="mono">{info().lan_url}</span>
                  </div>
                </Show>
              </div>
            </div>
          )}
        </Show>
      </section>

      <div class="sec-head">
        <h3 class="group-h">已配对设备</h3>
        <button type="button" class="btn-ghost btn-sm" disabled={!props.connected} onClick={() => void refresh()}>
          刷新
        </button>
      </div>
      <Show when={result()}>
        <p class="muted" role="status">
          {result()}
        </p>
      </Show>
      <div class="card">
        <For each={groupedDevices().visible} fallback={<p class="empty-hint pad">暂无设备</p>}>
          {renderDevice}
        </For>
        <Show when={groupedDevices().older.length > 0}>
          <details>
            <summary class="pad">同名旧本机记录（{groupedDevices().older.length}）</summary>
            <For each={groupedDevices().older}>{renderDevice}</For>
          </details>
        </Show>
      </div>
    </div>
  );
}
