import { createSignal, onCleanup, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { explainError } from "../../lib/errors.ts";
import { formatTime } from "../../lib/format/time.ts";
import {
  CONSTRAINT_MAX_BYTES,
  type ConstraintView,
  constraintBytes,
  constraintRoute,
  readConstraintView,
  validConstraint,
} from "./sessionConstraint.ts";

export function SessionConstraintCard(props: {
  routeKind?: string;
  canManage: boolean;
  canEdit: boolean;
  load: () => Promise<unknown>;
  save: (revision: string, text: string | null) => Promise<void>;
}) {
  const [open, setOpen] = createSignal(false);
  const [loading, setLoading] = createSignal(false);
  const [saving, setSaving] = createSignal(false);
  const [view, setView] = createSignal<ConstraintView>();
  const [draft, setDraft] = createSignal("");
  const [revoke, setRevoke] = createSignal(false);
  const [error, setError] = createSignal("");
  const [feedback, setFeedback] = createSignal("");
  let generation = 0;
  onCleanup(() => {
    generation++;
  });

  const load = async (ticket = ++generation) => {
    setLoading(true);
    setView(undefined);
    setError("");
    try {
      const view = readConstraintView(await props.load());
      if (ticket !== generation) return;
      if (!view) {
        setError("服务端未提供可用的任务约束信息。");
        return;
      }
      setView(view);
      setDraft(view.constraint?.text ?? "");
      setRevoke(false);
    } catch (e) {
      if (ticket === generation) setError(explainError(e));
    } finally {
      if (ticket === generation) setLoading(false);
    }
  };

  const close = () => {
    if (saving()) return;
    generation++;
    setOpen(false);
  };
  const route = () => constraintRoute(props.routeKind);
  const supported = () => route() === "supported";
  const routeNote = () =>
    route() === "unknown"
      ? "当前通道尚未确认，暂不能启用或替换约束。"
      : "当前所选通道不接收任务约束。已保存的约束仍可查看或停用，切到兼容通道后才会生效。";
  const editReady = () => props.canManage && props.canEdit && !!view() && !loading() && !saving();
  const save = async (text: string | null) => {
    const before = view();
    if (
      !before ||
      !editReady() ||
      (text !== null && (!supported() || !validConstraint(text) || text === before.constraint?.text)) ||
      (text === null && (!before.constraint || !revoke()))
    )
      return;
    const ticket = generation;
    setSaving(true);
    setError("");
    setFeedback("");
    try {
      // Use the revision the person actually reviewed, not a later optimistic revision.
      await props.save(before.revision, text);
      if (ticket !== generation) return;
      setFeedback(text === null ? "已停用" : "已保存");
      await load(ticket);
    } catch (e) {
      if (ticket === generation) setError(explainError(e));
    } finally {
      if (ticket === generation) setSaving(false);
    }
  };

  return (
    <>
      {/* The status row of a phone has no room for a button that has nothing to offer. */}
      <button
        type="button"
        class={`status-link${supported() ? "" : " desktop-only"}`}
        onClick={() => {
          setOpen(true);
          setFeedback("");
          void load();
        }}
        title={supported() ? "仅对兼容的原生 API 主模型生效" : routeNote()}
      >
        任务约束{supported() ? "" : route() === "unknown" ? " · 待确认" : " · 不适用"}
      </button>
      <Show when={open()}>
        <Dialog
          title="会话任务约束"
          onClose={close}
          busy={saving()}
          footer={
            <>
              <button type="button" class="btn-secondary" onClick={close} disabled={saving()}>
                关闭
              </button>
              <Show when={view()?.constraint && props.canManage}>
                <button
                  type="button"
                  class="btn-secondary"
                  disabled={!editReady()}
                  onClick={() => {
                    if (revoke()) void save(null);
                    else setRevoke(true);
                  }}
                >
                  {revoke() ? "确认停用" : "停用约束"}
                </button>
              </Show>
              <Show when={view() && supported() && props.canManage && !revoke()}>
                <button
                  type="button"
                  class="btn-primary"
                  disabled={!editReady() || !validConstraint(draft()) || draft() === view()?.constraint?.text}
                  onClick={() => void save(draft())}
                >
                  {view()?.constraint ? "确认替换" : "确认启用"}
                </button>
              </Show>
            </>
          }
        >
          <Show when={!supported()}>
            <p class="warn-text" role="status">
              {routeNote()}
            </p>
          </Show>
          <p class="muted">
            从下一次请求起，只发给本会话直接走接口的主模型（包括 ChatGPT 账号），不发给 Claude、AGY
            通道，也不发给子代理和后台保活。它不是工具权限设置。
          </p>
          <Show when={loading()}>
            <p class="muted" role="status">
              正在读取任务约束…
            </p>
          </Show>
          <Show when={view()} keyed>
            {(current) => (
              <>
                <Show when={current.constraint} keyed fallback={<p class="muted">尚未启用任务约束。</p>}>
                  {(card) => (
                    <p class="muted" title={card.source.device_id}>
                      来源：{card.source.device_label || "管理设备"}确认 · 修订 {card.source.seq} ·{" "}
                      {formatTime(card.source.at_ms)}
                    </p>
                  )}
                </Show>
                <Show when={!props.canManage}>
                  <p class="muted">当前设备只能查看；启用、替换和停用需要管理和发送权限。</p>
                </Show>
                <Show when={props.canManage && !props.canEdit}>
                  <p class="muted">仅可在会话空闲、未归档且已连接时修改。</p>
                </Show>
                <Show when={(props.canManage && supported()) || current.constraint}>
                  <label class="field">
                    <span>约束原文</span>
                    <textarea
                      class="code-input session-constraint-text"
                      rows={4}
                      value={props.canManage && supported() ? draft() : (current.constraint?.text ?? "")}
                      readonly={!supported() || !editReady()}
                      onInput={(e) => {
                        setDraft(e.currentTarget.value);
                        setRevoke(false);
                      }}
                    />
                  </label>
                </Show>
                <Show when={props.canManage && supported()}>
                  <p class="muted">
                    {constraintBytes(draft())} / {CONSTRAINT_MAX_BYTES} 字节
                  </p>
                </Show>
                <Show when={revoke()}>
                  <p>停用只停止今后附带这条约束，不删除已有会话记录。</p>
                </Show>
              </>
            )}
          </Show>
          <Show when={feedback()}>
            <p role="status">{feedback()}</p>
          </Show>
          <Show when={error()}>
            <p role="alert" class="warn-text">
              {error()}
            </p>
            <button type="button" class="btn-secondary" disabled={saving() || loading()} onClick={() => void load()}>
              重新读取（放弃草稿）
            </button>
          </Show>
        </Dialog>
      </Show>
    </>
  );
}
