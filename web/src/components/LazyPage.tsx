import { createSignal, type JSX, onCleanup, Show } from "solid-js";
import { errorText } from "../lib/errors.ts";
import { Dialog } from "./Dialog.tsx";

/** A dialog that says "loading" for a moment only flashes. */
const HINT_AFTER_MS = 300;

/** A page downloaded on first use and kept afterwards; a failed download can be tried again. */
export function createLazyPage<T extends object>(load: () => Promise<T>) {
  const [module, setModule] = createSignal<T>();
  const [error, setError] = createSignal("");
  let loading = false;
  const start = async () => {
    if (loading || module()) return;
    loading = true;
    setError("");
    try {
      const loaded = await load();
      setModule(() => loaded);
    } catch (err) {
      setError(errorText(err));
    } finally {
      loading = false;
    }
  };
  return { module, error, start };
}

type Page<T extends object> = ReturnType<typeof createLazyPage<T>>;

function Waiting(props: { name: string; page: Page<object> }) {
  return (
    <Show
      when={props.page.error()}
      fallback={
        <div class="empty-state" role="status">
          <span class="spinner" aria-hidden="true" />
          <p class="muted">正在加载{props.name}…</p>
        </div>
      }
    >
      <div class="empty-state" role="alert">
        <p class="empty-title">{props.name}没有加载出来</p>
        <p>可能是网络断了，或服务刚更新过。先重试，不行再刷新页面。</p>
        <p class="muted">{props.page.error()}</p>
        <button type="button" class="btn-primary" onClick={() => void props.page.start()}>
          重试
        </button>
        <button type="button" class="btn-link" onClick={() => window.location.reload()}>
          刷新页面
        </button>
      </div>
    </Show>
  );
}

export function LazyPage<T extends object>(props: {
  name: string;
  page: Page<T>;
  children: (module: T) => JSX.Element;
}) {
  void props.page.start();
  return (
    <Show keyed when={props.page.module()} fallback={<Waiting name={props.name} page={props.page} />}>
      {(module) => props.children(module)}
    </Show>
  );
}

/** The same for a dialog: until it is there, a dialog that can be closed says what it waits for. */
export function LazyDialog<T extends object>(props: {
  name: string;
  page: Page<T>;
  onClose: () => void;
  children: (module: T) => JSX.Element;
}) {
  void props.page.start();
  const [slow, setSlow] = createSignal(false);
  const timer = setTimeout(() => setSlow(true), HINT_AFTER_MS);
  onCleanup(() => clearTimeout(timer));
  return (
    <Show
      keyed
      when={props.page.module()}
      fallback={
        <Show when={slow() || props.page.error()}>
          <Dialog title={props.name} onClose={props.onClose}>
            <Waiting name={props.name} page={props.page} />
          </Dialog>
        </Show>
      }
    >
      {(module) => props.children(module)}
    </Show>
  );
}
