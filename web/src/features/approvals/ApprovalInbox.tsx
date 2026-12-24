import { createSignal, For, onCleanup, onMount, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { Icon } from "../../components/Icon.tsx";
import { formatTime } from "../../lib/format/time.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { ApprovalInboxSnapshot, InboxSession } from "../../rpc/wire.ts";
import { readApprovalInbox } from "./approvals.ts";
import "./approval-inbox.css";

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
      title="跨会话待审批"
      onClose={props.onClose}
      footer={
        <>
          <button type="button" class="btn-secondary" disabled={busy() || !props.ready} onClick={() => void load()}>
            刷新列表
          </button>
          <button type="button" class="btn-secondary" onClick={props.onClose}>
            关闭
          </button>
        </>
      }
    >
      <p class="muted">点会话回到原审批卡；这里不会批准或拒绝任何操作。</p>
      <Show when={!props.ready}>
        <p role="status">已断开，列表可能过期。重连后可刷新。</p>
      </Show>
      <Show when={busy()}>
        <p role="status">正在读取待审批列表…</p>
      </Show>
      <Show when={failed() && props.ready}>
        <p role="alert">暂时读不到待审批列表，请刷新重试。</p>
      </Show>
      <Show when={snapshot()}>
        {(data) => (
          <>
            <For
              each={data().items}
              fallback={
                <Show when={props.ready && !busy()}>
                  <p>没有仍在等你审批的会话。</p>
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
                    <strong>{item.title || "未命名会话"}</strong>
                    <small class="muted">
                      {item.pending_count} 项待审批 · 最早 {formatTime(item.next_expires_at_ms)} 到期
                    </small>
                  </span>
                  <Icon name="chevron" />
                </button>
              )}
            </For>
            <p class="muted">
              检查于 {formatTime(data().as_of_ms)}。<Show when={data().truncated}> 只显示最早到期的 40 个会话。</Show>
            </p>
          </>
        )}
      </Show>
    </Dialog>
  );
}
