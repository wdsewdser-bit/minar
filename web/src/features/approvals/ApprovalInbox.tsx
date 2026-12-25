import { createSignal, For, onCleanup, onMount, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { Icon } from "../../components/Icon.tsx";
import { rich, t } from "../../i18n/translate.ts";
import { formatTime } from "../../lib/format/time.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { ApprovalInboxSnapshot, InboxSession } from "../../rpc/wire.ts";
import { readApprovalInbox } from "./approvals.ts";

export function ApprovalInbox(props: {
  client: Pick<HarnessRpcClient, "call">;
  ready: boolean;
  onClose: () => void;
  onOpen: (item: InboxSession) => void;
}) {
  const [snapshot, setSnapshot] = createSignal<ApprovalInboxSnapshot>();
  const [busy, setBusy] = createSignal(false);
  const [failed, setFailed] = createSignal(false);
  let disposed = false;
  const load = async () => {
    if (busy() || !props.ready) return;
    setBusy(true);
    setFailed(false);
    try {
      const result = await readApprovalInbox(props.client);
      if (!disposed) setSnapshot(result);
    } catch {
      if (!disposed) {
        setSnapshot(undefined);
        setFailed(true);
      }
    } finally {
      if (!disposed) setBusy(false);
    }
  };
  onMount(() => {
    void load();
    const onVisibility = () => {
      if (document.visibilityState === "visible") void load();
    };
    document.addEventListener("visibilitychange", onVisibility);
    onCleanup(() => document.removeEventListener("visibilitychange", onVisibility));
  });
  onCleanup(() => {
    disposed = true;
  });

  return (
    <Dialog
      title={t("Waiting for approval in all sessions")}
      onClose={props.onClose}
      footer={
        <>
          <button type="button" class="btn-secondary" disabled={busy() || !props.ready} onClick={() => void load()}>
            {t("Refresh the list")}
          </button>
          <button type="button" class="btn-secondary" onClick={props.onClose}>
            {t("Close")}
          </button>
        </>
      }
    >
      <p class="muted">{t("Click a session to get to its approval card. Nothing is approved or rejected here.")}</p>
      <Show when={!props.ready}>
        <p role="status">
          {t("No connection, so this list may be out of date. Refresh it when the connection is back.")}
        </p>
      </Show>
      <Show when={busy()}>
        <p role="status">{t("Reading what waits for approval…")}</p>
      </Show>
      <Show when={failed() && props.ready}>
        <p role="alert">{t("The list cannot be read right now. Refresh to try again.")}</p>
      </Show>
      <Show when={snapshot()}>
        {(data) => (
          <>
            <For
              each={data().items}
              fallback={
                <Show when={props.ready && !busy()}>
                  <p>{t("No session waits for your approval.")}</p>
                </Show>
              }
            >
              {(item) => (
                <button
                  type="button"
                  class="approval-inbox-row"
                  disabled={!props.ready || busy()}
                  onClick={() => props.onOpen(item)}
                >
                  <span>
                    <strong>{item.title || t("Untitled session")}</strong>
                    <small class="muted">
                      {t("{n} waiting for approval · the first expires at {time}", {
                        n: item.pending_count,
                        time: formatTime(item.next_expires_at_ms),
                      })}
                    </small>
                  </span>
                  <Icon name="chevron" />
                </button>
              )}
            </For>
            <p class="muted">
              {rich("Checked at {time}.{more}", {
                time: formatTime(data().as_of_ms),
                more: <Show when={data().truncated}>{t(" Only the 40 sessions that expire first are shown.")}</Show>,
              })}
            </p>
          </>
        )}
      </Show>
    </Dialog>
  );
}
