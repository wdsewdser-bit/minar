import { createSignal, Show } from "solid-js";
import { confirmDialog } from "../../components/ConfirmDialog.tsx";
import { Icon } from "../../components/Icon.tsx";
import { t } from "../../i18n/translate.ts";
import { errorText } from "../../lib/errors.ts";

/** Sign this device out; lives under Settings › Devices. */
export function LogoutButton(props: { ready: boolean; unsaved: boolean; onLogout: () => Promise<void> | void }) {
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  const logout = async () => {
    setError("");
    const yes = await confirmDialog({
      title: t("Log this device out?"),
      text: t(
        "This revokes the login of this device and disconnects it. To use it again, log in or pair it again.{unsaved}",
        { unsaved: props.unsaved ? t(" Unsaved changes in the settings are lost too.") : "" },
      ),
      confirm: t("Log out"),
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
        title={!props.ready ? t("Pair this device first, or wait for the connection") : t("Log out and disconnect")}
        onClick={() => void logout()}
      >
        <Icon name="logout" size={15} />
        <span>{busy() ? t("Logging out…") : t("Log this device out")}</span>
      </button>
      <Show when={error()}>
        <p class="inline-alert" role="alert">
          {error()}
        </p>
      </Show>
    </>
  );
}
