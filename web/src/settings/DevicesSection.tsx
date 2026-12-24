import { type JSX, Show } from "solid-js";
import { Devices, type DevicesProps } from "../Devices.tsx";
import { describeScopes } from "../pairingCore.ts";

export function DevicesSection(props: {
  devices: DevicesProps & { canManage: boolean; deviceId?: string; scopes: string[] };
  logoutSlot?: JSX.Element;
}) {
  return (
    <div class="settings-v2-stack">
      <section class="sv2-card">
        <div class="sv2-card-head">
          <div>
            <h3 class="sv2-card-title">当前设备</h3>
            <p class="sv2-card-sub">本浏览器的设备凭据、授权范围与实时连接状态。</p>
          </div>
          <span class={`micro-badge${props.devices.connected ? " ok" : " warn"}`}>
            {props.devices.connected ? "已连接" : "未连接"}
          </span>
        </div>
        <div class="sv2-card-body">
          <div class="row">
            <div class="row-l">
              <div>设备 ID</div>
            </div>
            <span class="mono">{props.devices.deviceId ? props.devices.deviceId.slice(0, 8) : "—"}</span>
          </div>
          <div class="row">
            <div class="row-l">
              <div>授权范围</div>
            </div>
            <span>{describeScopes(props.devices.scopes)}</span>
          </div>
          {props.logoutSlot}
        </div>
      </section>

      <Show
        when={props.devices.canManage}
        fallback={<p class="muted">当前设备没有管理（manage）权限，不能生成配对码或撤销设备。</p>}
      >
        <section class="sv2-card sv2-card-embed">
          <Devices {...props.devices} />
        </section>
      </Show>
    </div>
  );
}
