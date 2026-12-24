import { Show } from "solid-js";

/** A failed read and the way to repeat it. */
export function LoadError(props: { message: string; busy?: boolean; onRetry: () => void }) {
  return (
    <p class="inline-alert load-error" role="alert">
      <span>{props.message}</span>
      <button type="button" class="btn-link" disabled={props.busy} onClick={() => props.onRetry()}>
        重试
      </button>
    </p>
  );
}

/** Stands in for the fields of a settings draft until its first read is done. */
export function DraftPending(props: { state: { error: () => string; load: () => Promise<void> } }) {
  return (
    <Show when={props.state.error()} fallback={<p class="muted">正在读取服务端设置…</p>}>
      {(error) => <LoadError message={"读取失败：" + error()} onRetry={() => void props.state.load()} />}
    </Show>
  );
}
