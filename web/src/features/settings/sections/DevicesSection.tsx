import { type JSX, Show } from "solid-js";
import { SettingsCard, SettingsRow } from "../../../components/SettingsCard.tsx";
import { t } from "../../../i18n/translate.ts";
import { Devices, type DevicesProps } from "../../auth/Devices.tsx";
import { describeScopes } from "../../auth/pairing.ts";

export function DevicesSection(props: {
  devices: DevicesProps & { canManage: boolean; deviceId?: string; scopes: string[] };
  logoutSlot?: JSX.Element;
}) {
  return (
    <div class="settings-stack">
      <SettingsCard
        title={t("This device")}
        sub={t("The login of this browser, its rights and the state of the connection.")}
        aside={
          <span class={`micro-badge${props.devices.connected ? " ok" : " warn"}`}>
            {props.devices.connected ? t("Connected") : t("Not connected")}
          </span>
        }
      >
        <div class="settings-card-body">
          <SettingsRow title={t("Device ID")}>
            <span class="mono">{props.devices.deviceId ? props.devices.deviceId.slice(0, 8) : "—"}</span>
          </SettingsRow>
          <SettingsRow title={t("Rights")}>
            <span>{describeScopes(props.devices.scopes)}</span>
          </SettingsRow>
          {props.logoutSlot}
        </div>
      </SettingsCard>

      <Show
        when={props.devices.canManage}
        fallback={
          <p class="muted">
            {t("This device has no right to manage (manage), so it cannot create pairing codes or revoke devices.")}
          </p>
        }
      >
        <section class="settings-card settings-card-embed">
          <Devices {...props.devices} />
        </section>
      </Show>
    </div>
  );
}
