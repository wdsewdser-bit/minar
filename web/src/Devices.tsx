import { For, Show, createEffect, createMemo, createSignal, onCleanup, onMount, untrack } from "solid-js";
import { qrSvg } from "./qr.ts";
import {
  PHONE_PAIR_SCOPES,
  ROOT_DEVICE_ID,
  absolutePairUrl,
  describeScopes,
  formatCountdown,
  formatPairCode,
  isRevoked,
  pairRemainingMs,
  type DeviceRow,
  type PairInfo,
} from "./pairingCore.ts";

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
        label: "手机配对二维码 / phone pairing QR",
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

  onMount(() => {
    const timer = setInterval(() => setNowMs(Date.now()), 1000);
    onCleanup(() => clearInterval(timer));
  });

  // 连接建立后自动拉一次设备列表 / Load the device list once the socket is up.
  createEffect(() => {
    if (props.connected) {
      void untrack(refresh);
      if (!untrack(pair)) void untrack(handleCreate);
    }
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
    setBusy(id);
    try {
      await props.revokeDevice(id);
      await refresh();
    } catch (err) {
      props.onNotice(errorText(err));
    } finally {
      setBusy(null);
    }
  }

  return (
    <main class="settings-panel device-panel">
      <div class="panel-header">
        <h2>📱 手机配对 / Phone pairing</h2>
        <span class="muted small">
          {props.connected ? "已连接 / Connected" : "未连接 / Offline"}
        </span>
      </div>

      <section class="card">
        <div class="card-header">
          <strong>一次性配对码 / One-shot code</strong>
          <button
            type="button"
            class="btn-primary btn-sm"
            disabled={!props.connected || busy() === "pair"}
            onClick={handleCreate}
          >
            {busy() === "pair" ? "生成中 / Generating..." : "生成配对码 / Create code"}
          </button>
        </div>
        <p class="muted small">
          手机能访问电脑入口即可（同一局域网或已有 VPN）；扫码自动配对，8 位码两分钟内有效且只能用一次。
          Use the same LAN or your existing VPN. Scanning pairs automatically; the 8-char code expires in two minutes and works once.
        </p>
        <Show
          when={pair()}
          fallback={<div class="muted small pad-sm">还没有生成配对码 / No pairing code yet</div>}
        >
          {(info) => (
            <div class="pair-grid">
              <Show
                when={qrMarkup()}
                fallback={
                  <div class="qr-box qr-fallback muted small">
                    {info().phone_entry_ready ? "二维码不可用，请手输短码 / QR unavailable, type the code" : "手机入口未就绪：未开启 LAN 或网卡尚未就绪。电脑可继续使用；下次启动加 --lan 或 --lan-address 私网IP --save-lan。仅限可信局域网/VPN，勿开放公网端口。/ LAN disabled or interface unavailable; desktop still works. Start with --lan or --lan-address private-IP --save-lan; trusted LAN/VPN only."}
                  </div>
                }
              >
                <div class="qr-box" innerHTML={qrMarkup()} />
              </Show>
              <div class="pair-details">
                <div class="pair-code" aria-label="pair code">
                  {formatPairCode(info().code)}
                </div>
                <div class="muted small">
                  权限 / Scopes: {describeScopes([...PHONE_PAIR_SCOPES])}
                </div>
                <Show
                  when={!expired()}
                  fallback={<div class="badge-warn">已过期，请重新生成 / Expired</div>}
                >
                  <div class="muted small">
                    剩余 / Remaining: {formatCountdown(remaining())}
                  </div>
                </Show>
                <div class="muted small pair-url">
                  {info().phone_entry_ready && info().pair_url ? absolutePairUrl(info().pair_url!, window.location.origin) : ""}
                </div>
                <Show
                  when={info().lan_url}
                  fallback={
                    <div class="badge-warn">
                      手机入口未就绪：未开启 LAN 或网卡尚未就绪。电脑可继续使用；下次启动加 --lan 或 --lan-address 私网IP --save-lan。仅限可信局域网/VPN，勿开放公网端口。/ LAN disabled or interface unavailable; desktop still works. Start with --lan or --lan-address private-IP --save-lan; trusted LAN/VPN only.
                    </div>
                  }
                >
                  <div class="muted small">局域网 / LAN: {info().lan_url}</div>
                </Show>
              </div>
            </div>
          )}
        </Show>
      </section>

      <section class="card">
        <div class="card-header">
          <strong>已配对设备 / Paired devices</strong>
          <button
            type="button"
            class="btn-secondary btn-sm"
            disabled={!props.connected}
            onClick={() => void refresh()}
          >
            刷新 / Refresh
          </button>
        </div>
        <div class="device-list">
          <For
            each={devices()}
            fallback={<div class="muted small pad-sm">暂无设备 / No devices</div>}
          >
            {(device) => (
              <div class={isRevoked(device) ? "device-row revoked" : "device-row"}>
                <div class="device-main">
                  <strong>{device.label}</strong>
                  <span class="muted small"> {device.id.slice(0, 8)}</span>
                  <div class="muted small">
                    权限 / Scopes: {describeScopes(device.scopes)} · 创建 / Created:{" "}
                    {formatTime(device.created_at_ms)}
                  </div>
                  <Show when={isRevoked(device)}>
                    <span class="badge-warn">已撤销 / Revoked</span>
                  </Show>
                </div>
                {/* auth.key 对应的根设备不能被撤销 / The root device bound to auth.key cannot be revoked. */}
                <Show
                  when={device.id !== ROOT_DEVICE_ID}
                  fallback={<span class="badge-warn">根设备 / Root</span>}
                >
                  <button
                    type="button"
                    class="btn-danger btn-sm"
                    disabled={!props.connected || isRevoked(device) || busy() === device.id}
                    onClick={() => void handleRevoke(device.id)}
                  >
                    撤销 / Revoke
                  </button>
                </Show>
              </div>
            )}
          </For>
        </div>
      </section>
    </main>
  );
}
