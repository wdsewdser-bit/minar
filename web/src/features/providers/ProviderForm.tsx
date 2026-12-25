import { createEffect, createSignal, For, onCleanup, Show } from "solid-js";
import { Select } from "../../components/Select.tsx";
import { errorText } from "../../lib/errors.ts";
import { zhOnly } from "../../lib/text.ts";
import {
  addCustomModel,
  KIND_OPTIONS,
  looksLikeKey,
  type ProviderDraft,
  validateProviderDraft,
  withPastedKey,
} from "./providerDraft.ts";

type EditDraft = (part: Partial<ProviderDraft>) => void;

/** Where the key comes from: typed here, or the name of an environment variable. */
function KeyFields(props: { draft: ProviderDraft; onEdit: EditDraft; onSwitch: EditDraft }) {
  return (
    <>
      <div class="field">
        <span>密钥来源</span>
        <Select
          ariaLabel="密钥来源"
          value={props.draft.keyMode ?? "env"}
          options={[
            { value: "direct", label: "直接填写密钥" },
            { value: "env", label: "使用环境变量名" },
          ]}
          onChange={(v) => props.onSwitch({ keyMode: v === "direct" ? "direct" : "env", key: "" })}
        />
      </div>
      <Show
        when={props.draft.keyMode === "direct"}
        fallback={
          <>
            <label class="field">
              <span>密钥环境变量名</span>
              <input
                aria-label="密钥环境变量名"
                autocomplete="off"
                type={looksLikeKey(props.draft.keyEnv) ? "password" : "text"}
                placeholder="MY_API_KEY"
                value={props.draft.keyEnv}
                onInput={(e) => props.onEdit({ keyEnv: e.currentTarget.value })}
              />
            </label>
            <Show when={looksLikeKey(props.draft.keyEnv)}>
              <p class="inline-alert" role="status">
                粘贴的内容像密钥，不是环境变量名。
                <button
                  type="button"
                  class="btn-secondary btn-sm"
                  onClick={() => props.onSwitch(withPastedKey(props.draft))}
                >
                  改用直接填写密钥
                </button>
              </p>
            </Show>
          </>
        }
      >
        <label class="field">
          <span>密钥{props.draft.keepKey ? "（留空保持不变）" : ""}</span>
          <input
            aria-label="密钥"
            type="password"
            autocomplete="new-password"
            value={props.draft.key ?? ""}
            onInput={(e) => props.onEdit({ key: e.currentTarget.value })}
          />
        </label>
      </Show>
    </>
  );
}

/** Model ids typed by the user; they stand next to the ones the server fetched. */
function CustomModels(props: {
  models: string[];
  /** The id that is not added yet. The form owns it: it counts as an unsaved change. */
  typed: string;
  onType: (text: string) => void;
  onChange: (models: string[]) => void;
}) {
  const [error, setError] = createSignal("");
  const add = () => {
    const result = addCustomModel(props.models, props.typed);
    setError(result.error ?? "");
    if (result.error) return;
    props.onChange(result.list);
    props.onType("");
  };
  return (
    <fieldset class="field custom-models">
      <legend>手动添加模型 ID</legend>
      <div class="row">
        <input
          aria-label="手动模型 ID"
          value={props.typed}
          placeholder="如 @preset/dsk 或 deepseek/deepseek-v4:floor"
          onInput={(e) => {
            props.onType(e.currentTarget.value);
            setError("");
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              add();
            }
          }}
        />
        <button type="button" class="btn-secondary btn-sm" onClick={add}>
          添加
        </button>
      </div>
      <Show when={error()}>
        <p class="inline-alert" role="alert">
          {error()}
        </p>
      </Show>
      <ul class="ref-list">
        <For each={props.models}>
          {(m) => (
            <li>
              <code>{m}</code> <small class="menu-hint">自定义</small>
              <button
                type="button"
                class="btn-ghost btn-sm"
                aria-label={"删除模型 " + m}
                onClick={() => props.onChange(props.models.filter((x) => x !== m))}
              >
                删除
              </button>
            </li>
          )}
        </For>
      </ul>
      <small class="muted">与自动拉取的模型并存，重新检测不会删除；不要求出现在上游 /models 列表中。</small>
    </fieldset>
  );
}

/** JSON that goes into every request of this provider, or of one model. */
function RequestParameters(props: { draft: ProviderDraft; onEdit: EditDraft }) {
  return (
    <>
      <label class="field">
        <span>自定义请求参数（JSON，渠道级）</span>
        <textarea
          aria-label="渠道级自定义请求参数"
          rows="4"
          spellcheck={false}
          placeholder={'{"provider":{"order":["fireworks"],"allow_fallbacks":false}}'}
          value={props.draft.extraBodyText ?? ""}
          onInput={(e) => props.onEdit({ extraBodyText: e.currentTarget.value })}
        />
      </label>
      <label class="field">
        <span>自定义请求参数（JSON，模型级，优先于渠道级）</span>
        <textarea
          aria-label="模型级自定义请求参数"
          rows="4"
          spellcheck={false}
          placeholder={'{"模型ID":{"service_tier":"flex"}}'}
          value={props.draft.modelExtraText ?? ""}
          onInput={(e) => props.onEdit({ modelExtraText: e.currentTarget.value })}
        />
      </label>
      <small class="muted">
        深度合并进请求体。model、messages、input、tools、stream、stream_options、tool_choice
        由系统管理，不能覆盖。请勿在此填写密钥。
      </small>
    </>
  );
}

/** The form of a native API provider. Saving also checks the provider. */
export function ProviderForm(props: {
  initial: ProviderDraft;
  idLocked?: boolean;
  onSave: (d: ProviderDraft) => Promise<string>;
  onCancel?: () => void;
  onDirtyChange?: (dirty: boolean) => void;
  submitLabel?: string;
}) {
  const [baseline, setBaseline] = createSignal<ProviderDraft>({ ...props.initial });
  const [d, setD] = createSignal<ProviderDraft>({ ...props.initial });
  const [busy, setBusy] = createSignal(false);
  const [newModel, setNewModel] = createSignal("");
  createEffect(() => {
    const dirty = JSON.stringify(d()) !== JSON.stringify(baseline()) || newModel().trim().length > 0;
    props.onDirtyChange?.(dirty);
  });
  onCleanup(() => props.onDirtyChange?.(false));
  const edit = (part: Partial<ProviderDraft>) => setD({ ...d(), ...part });
  const switchKey = (part: Partial<ProviderDraft>) => {
    edit(part);
    setMsg(null);
  };
  const [msg, setMsg] = createSignal<{ ok: boolean; text: string } | null>(null);
  const submit = async (e: Event) => {
    e.preventDefault();
    const invalid = validateProviderDraft(d());
    if (invalid) {
      setMsg({ ok: false, text: invalid });
      return;
    }
    setBusy(true);
    setMsg(null);
    try {
      const saved = d();
      const text = zhOnly(await props.onSave(saved));
      const clean = { ...saved, key: "", keepKey: saved.keyMode === "direct" };
      setBaseline(clean);
      // Keep what was typed while the request was on its way.
      setD((current) => (current === saved ? clean : current));
      setMsg({ ok: true, text });
    } catch (err) {
      setMsg({ ok: false, text: "保存失败：" + errorText(err) });
    } finally {
      setBusy(false);
    }
  };
  return (
    <form class="provider-form" onSubmit={(e) => void submit(e)}>
      <label class="field">
        <span>供应商 ID</span>
        <input
          aria-label="供应商 ID"
          value={d().id}
          disabled={props.idLocked}
          placeholder="字母、数字、下划线或连字符"
          onInput={(e) => edit({ id: e.currentTarget.value })}
        />
      </label>
      <label class="field">
        <span>地址</span>
        <input
          aria-label="供应商地址"
          type="url"
          placeholder="https://api.example.com/v1"
          value={d().url}
          onInput={(e) => edit({ url: e.currentTarget.value })}
        />
      </label>
      <KeyFields draft={d()} onEdit={edit} onSwitch={switchKey} />
      <div class="field">
        <span>协议</span>
        <Select ariaLabel="协议" value={d().kind} options={KIND_OPTIONS} onChange={(kind) => edit({ kind })} />
      </div>
      <label class="field row">
        <input
          type="checkbox"
          aria-label="自动获取模型列表"
          checked={d().discoverModels !== false}
          onChange={(e) => edit({ discoverModels: e.currentTarget.checked })}
        />
        <span>自动获取模型列表</span>
        <small class="muted">
          {d().discoverModels === false
            ? "已关闭：不再请求 /models，自动拉取的模型不显示，只使用下面手动添加的模型。"
            : "开启时从上游 /models 拉取模型，并与手动添加的模型并存。"}
        </small>
      </label>
      <CustomModels
        models={d().customModels ?? []}
        typed={newModel()}
        onType={setNewModel}
        onChange={(customModels) => edit({ customModels })}
      />
      <RequestParameters draft={d()} onEdit={edit} />
      <Show when={msg()}>
        <p class={msg()!.ok ? "form-msg ok" : "inline-alert"} role="status">
          {msg()!.text}
        </p>
      </Show>
      <div class="form-actions">
        <Show when={props.onCancel}>
          <button type="button" class="btn-secondary btn-sm" disabled={busy()} onClick={props.onCancel}>
            取消
          </button>
        </Show>
        <button type="submit" class="btn-primary btn-sm" disabled={busy()}>
          {busy() ? "保存并检测中…" : (props.submitLabel ?? "保存并检测")}
        </button>
      </div>
    </form>
  );
}
