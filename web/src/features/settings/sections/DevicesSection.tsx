import { type JSX, Show } from "solid-js";
import { SettingsCard, SettingsRow } from "../../../components/SettingsCard.tsx";
import { Devices, type DevicesProps } from "../../auth/Devices.tsx";
import { describeScopes } from "../../auth/pairing.ts";

export function DevicesSection(props: {
  devices: DevicesProps & { canManage: boolean; deviceId?: string; scopes: string[] };
  logoutSlot?: JSX.Element;
}) {
  return (
    <div class="settings-stack">
      <SettingsCard
        title="当前设备"
        sub="本浏览器的设备凭据、授权范围与实时连接状态。"
        aside={
          <span class={`micro-badge${props.devices.connected ? " ok" : " warn"}`}>
            {props.devices.connected ? "已连接" : "未连接"}
          </span>
        }
      >
        <div class="settings-card-body">
          <SettingsRow title="设备 ID">
            <span class="mono">{props.devices.deviceId ? props.devices.deviceId.slice(0, 8) : "—"}</span>
          </SettingsRow>
          <SettingsRow title="授权范围">
            <span>{describeScopes(props.devices.scopes)}</span>
          </SettingsRow>
          {props.logoutSlot}
        </div>
      </SettingsCard>

      <Show
        when={props.devices.canManage}
        fallback={<p class="muted">当前设备没有管理（manage）权限，不能生成配对码或撤销设备。</p>}
      >
        <section class="settings-card settings-card-embed">
          <Devices {...props.devices} />
        </section>
      </Show>
    </div>
  );
}
