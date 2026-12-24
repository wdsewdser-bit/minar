import { createSignal, Show } from "solid-js";
import { confirmDialog } from "../../components/ConfirmDialog.tsx";
import { Icon } from "../../components/Icon.tsx";
import { errorText } from "../../lib/errors.ts";

/** 注销当前设备：在「设置 › 设备与配对」里 / Sign this device out; lives under Settings › Devices. */
export function LogoutButton(props: { ready: boolean; unsaved: boolean; onLogout: () => Promise<void> | void }) {
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  const logout = async () => {
    setError("");
    const yes = await confirmDialog({
      title: "确认注销？",
      text: `注销会撤销当前设备的登录凭据并断开连接。再次使用需要重新登录或配对。${
        props.unsaved ? "设置里未保存的改动也会丢弃。" : ""
      }`,
      confirm: "确认注销",
    });
    if (!yes) return;
    setBusy(true);
    try {
      await props.onLogout();
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };
  return (
    <>
      <button
        type="button"
        class="btn-danger-ghost btn-sm"
        disabled={!props.ready || busy()}
        title={!props.ready ? "先配对或等待重新连接" : "注销并断开连接"}
        onClick={() => void logout()}
      >
        <Icon name="logout" size={15} />
        <span>{busy() ? "注销中…" : "注销这台设备"}</span>
      </button>
      <Show when={error()}>
        <p class="inline-alert" role="alert">
          {error()}
        </p>
      </Show>
    </>
  );
}
