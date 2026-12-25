import { createEffect, createMemo, createSignal, For, onCleanup, Show, untrack } from "solid-js";
import { confirmDialog } from "../../components/ConfirmDialog.tsx";
import { rich, t } from "../../i18n/translate.ts";
import { errorText } from "../../lib/errors.ts";
import { formatCountdown, formatTime } from "../../lib/format/time.ts";
import { qrSvg } from "../../lib/qr.ts";
import { visibleClock } from "../../lib/visibility.ts";
import type { DeviceRow, PairInfo } from "../../rpc/wire.ts";
import {
  absolutePairUrl,
  describeScopes,
  formatPairCode,
  groupLocalBrowsers,
  isRevoked,
  PHONE_PAIR_SCOPES,
  pairRemainingMs,
  ROOT_DEVICE_ID,
} from "./pairing.ts";

export interface DevicesProps {
  connected: boolean;
  createPair: () => Promise<PairInfo>;
  listDevices: () => Promise<DeviceRow[]>;
  revokeDevice: (deviceId: string) => Promise<void>;
  onNotice: (message: string) => void;
}

/** Pairing and managing devices on the desktop: one-time code, QR code, revoking. */
export function Devices(props: DevicesProps) {
  const [pair, setPair] = createSignal<PairInfo | null>(null);
  const [devices, setDevices] = createSignal<DeviceRow[]>([]);
  const [busy, setBusy] = createSignal<string | null>(null);
  const [nowMs, setNowMs] = createSignal(Date.now());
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
        label: t("QR code for pairing a phone"),
      });
    } catch {
      // Fall back to the typed code when the payload cannot be encoded.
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

  async function handleRevoke({ id, label }: DeviceRow) {
    const yes = await confirmDialog({
      title: t("Revoke the access of “{label}”?", { label }),
      text: t("It has to be paired again before it can be used."),
      confirm: t("Revoke"),
    });
    if (!yes) return;
    setBusy(id);
    setResult("");
    try {
      await props.revokeDevice(id);
      await refresh();
      setResult(t("Access revoked: {id}", { id: id.slice(0, 8) }));
    } catch (err) {
      setResult(t("The access could not be revoked: {error}", { error: errorText(err) }));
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
          {t("Rights: {scopes} · paired: {created} · last used: ", {
            scopes: describeScopes(device.scopes),
            created: formatTime(device.created_at_ms),
          })}
          {formatTime(device.last_seen_ms)}
        </div>
        <Show when={isRevoked(device)}>
          <span class="tag warn">{t("Revoked")}</span>
        </Show>
      </div>
      {/* The root device bound to auth.key cannot be revoked. */}
      <Show
        when={device.id !== ROOT_DEVICE_ID}
        fallback={<span class="tag">{t("Root device, cannot be revoked")}</span>}
      >
        <button
          type="button"
          class="btn-danger-ghost btn-sm"
          disabled={!props.connected || isRevoked(device) || busy() === device.id}
          onClick={() => void handleRevoke(device)}
        >
          {busy() === device.id ? t("Revoking…") : t("Revoke")}
        </button>
      </Show>
    </div>
  );

  const lanHint = t(
    "Phones cannot connect yet: access from the local network is off, or the network adapter is not ready. This computer works as usual. Start with --lan the next time, or with --lan-address PRIVATE-IP --save-lan. Use it only in a network or VPN you trust, and never open the port to the internet.",
  );

  return (
    <div class="device-panel">
      <h3 class="group-h">{t("Pair a phone")}</h3>
      <section class="card pad">
        <div class="sec-head">
          <div>
            <strong>{t("One-time pairing code")}</strong>
            <p class="row-d">
              {t(
                "The phone must reach this computer, in the same local network or over a VPN. Scanning the code pairs it. The code of 8 characters works once, within two minutes.",
              )}
            </p>
          </div>
          <button
            type="button"
            class="btn-primary btn-sm"
            disabled={!props.connected || busy() === "pair"}
            onClick={handleCreate}
          >
            {busy() === "pair" ? t("Creating a code…") : pair() ? t("New code") : t("Create a pairing code")}
          </button>
        </div>
        <Show
          when={pair()}
          fallback={
            <p class="empty-hint">
              {props.connected ? t("No pairing code yet") : t("Not connected: a pairing code cannot be created now")}
            </p>
          }
        >
          {(info) => (
            <div class="pair-grid">
              <Show
                when={qrMarkup()}
                fallback={
                  <div class="qr-box qr-fallback">
                    {info().phone_entry_ready ? t("No QR code here: type the short code on the phone") : lanHint}
                  </div>
                }
              >
                <div class="qr-box" innerHTML={qrMarkup()} />
              </Show>
              <div class="pair-details">
                <output class="pair-code" aria-label={t("Pairing code")}>
                  {formatPairCode(info().code)}
                </output>
                <div class="muted">{t("Rights: {scopes}", { scopes: describeScopes([...PHONE_PAIR_SCOPES]) })}</div>
                <Show when={!expired()} fallback={<div class="warn-text">{t("Expired, create a new one")}</div>}>
                  <div class="muted">
                    {rich("{time} left", { time: <span class="mono">{formatCountdown(remaining())}</span> })}
                  </div>
                </Show>
                <div class="muted mono pair-url">
                  {info().phone_entry_ready && info().pair_url
                    ? absolutePairUrl(info().pair_url!, window.location.origin)
                    : ""}
                </div>
                <Show when={info().lan_url}>
                  <div class="muted">
                    {rich("Local network: {url}", { url: <span class="mono">{info().lan_url}</span> })}
                  </div>
                </Show>
              </div>
            </div>
          )}
        </Show>
      </section>

      <div class="sec-head">
        <h3 class="group-h">{t("Paired devices")}</h3>
        <button type="button" class="btn-ghost btn-sm" disabled={!props.connected} onClick={() => void refresh()}>
          {t("Refresh")}
        </button>
      </div>
      <Show when={result()}>
        <p class="muted" role="status">
          {result()}
        </p>
      </Show>
      <div class="card">
        <For each={groupedDevices().visible} fallback={<p class="empty-hint pad">{t("No devices yet")}</p>}>
          {renderDevice}
        </For>
        <Show when={groupedDevices().older.length > 0}>
          <details>
            <summary class="pad">
              {t("Older entries of this computer with the same name ({n})", { n: groupedDevices().older.length })}
            </summary>
            <For each={groupedDevices().older}>{renderDevice}</For>
          </details>
        </Show>
      </div>
    </div>
  );
}
