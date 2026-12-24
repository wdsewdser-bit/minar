import { createEffect, createSignal, For, onCleanup, Show } from "solid-js";
import { confirmDialog } from "../../components/ConfirmDialog.tsx";
import { RawText } from "../../components/Fold.tsx";
import { Dialog, Icon, Select } from "../../components/ui.tsx";
import { errorText } from "../../lib/errors.ts";
import { formatTime } from "../../lib/format/time.ts";
import { zhOnly, zhReason } from "../../lib/text.ts";
import type { ProviderSave, ProviderStatus } from "../../rpc/wire.ts";
import type { ProviderDeleteResult } from "../../types.ts";
import {
  addCustomModel,
  customDraftFields,
  looksLikeKey,
  type ProviderDraft,
  providerPayload,
  validateProviderDraft,
  withPastedKey,
} from "./providerDraft.ts";
import { providerAvailability, unavailableProviderLabel } from "./providerStatus.ts";

const CONNECTIVITY: Record<string, string> = { unchecked: "未检测", reachable: "可连通", unreachable: "不可连通" };
const CONVERSATION: Record<string, string> = {
  unverified: "待验证",
  checking: "检测中",
  unknown: "未确认",
  ready: "已验证",
  auth_invalid: "认证无效",
  unavailable: "不可用",
};
const SOURCE: Record<string, string> = {
  fallback: "回退列表",
  discovered: "已发现",
  sdk: "SDK",
  config: "配置",
  api: "接口拉取",
};
const KIND_OPTIONS = [
  { value: "chat_completions", label: "OpenAI chat" },
  { value: "responses", label: "OpenAI responses" },
  { value: "deepseek", label: "DeepSeek" },
  { value: "anthropic", label: "Anthropic" },
];

/** 保存时只回传自动拉取的模型；手动模型单独保存，避免删除后残留 / Send only discovered models; manual ones travel separately. */
export function discoveredModels(p: ProviderStatus | undefined): string[] {
  const custom = new Set(p?.custom_models ?? []);
  return (p?.models ?? []).filter((m) => !custom.has(m));
}

export const EMPTY_PROVIDER_DRAFT: ProviderDraft = {
  id: "",
  url: "",
  keyEnv: "",
  keyMode: "direct",
  kind: "chat_completions",
};

/** 删除接口的错误码转中文 / Chinese text for provider.delete errors. */
export function providerDeleteError(err: unknown): string {
  const raw = errorText(err);
  const code = (err as { codeName?: string } | null)?.codeName ?? raw;
  if (/PROVIDER_BUSY/.test(code + raw)) return "有回合正在运行或待提交，等回合完成后再删除";
  if (/BUILTIN_CHATGPT/.test(code + raw)) return "ChatGPT 是内置供应商，不能删除；可在上方管理订阅账号";
  if (/KEY_DELETE_FAILED/.test(code + raw)) return "本地密钥清理失败，供应商未删除";
  if (/FORBIDDEN/.test(raw)) return "当前设备没有管理权限";
  return "删除失败：" + raw.split(/\r?\n/)[0];
}

/** 可编辑的原生 API 表单：卡片内展开，有明确的“保存并检测” / Inline native API form with an explicit save-and-check. */
function ProviderForm(props: {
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
  const [modelErr, setModelErr] = createSignal("");
  createEffect(() => {
    const dirty = JSON.stringify(d()) !== JSON.stringify(baseline()) || newModel().trim().length > 0;
    props.onDirtyChange?.(dirty);
  });
  onCleanup(() => props.onDirtyChange?.(false));
  const addModel = () => {
    const r = addCustomModel(d().customModels ?? [], newModel());
    if (r.error) {
      setModelErr(r.error);
      return;
    }
    setD({ ...d(), customModels: r.list });
    setNewModel("");
    setModelErr("");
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
          onInput={(e) => setD({ ...d(), id: e.currentTarget.value })}
        />
      </label>
      <label class="field">
        <span>地址</span>
        <input
          aria-label="供应商地址"
          type="url"
          placeholder="https://api.example.com/v1"
          value={d().url}
          onInput={(e) => setD({ ...d(), url: e.currentTarget.value })}
        />
      </label>
      <div class="field">
        <span>密钥来源</span>
        <Select
          ariaLabel="密钥来源"
          value={d().keyMode ?? "env"}
          options={[
            { value: "direct", label: "直接填写密钥" },
            { value: "env", label: "使用环境变量名" },
          ]}
          onChange={(v) => {
            setD({ ...d(), keyMode: v === "direct" ? "direct" : "env", key: "" });
            setMsg(null);
          }}
        />
      </div>
      <Show
        when={d().keyMode === "direct"}
        fallback={
          <>
            <label class="field">
              <span>密钥环境变量名</span>
              <input
                aria-label="密钥环境变量名"
                autocomplete="off"
                type={looksLikeKey(d().keyEnv) ? "password" : "text"}
                placeholder="MY_API_KEY"
                value={d().keyEnv}
                onInput={(e) => setD({ ...d(), keyEnv: e.currentTarget.value })}
              />
            </label>
            <Show when={looksLikeKey(d().keyEnv)}>
              <p class="inline-alert" role="status">
                粘贴的内容像密钥，不是环境变量名。
                <button
                  type="button"
                  class="btn-secondary btn-sm"
                  onClick={() => {
                    setD(withPastedKey(d()));
                    setMsg(null);
                  }}
                >
                  改用直接填写密钥
                </button>
              </p>
            </Show>
          </>
        }
      >
        <label class="field">
          <span>密钥{d().keepKey ? "（留空保持不变）" : ""}</span>
          <input
            aria-label="密钥"
            type="password"
            autocomplete="new-password"
            value={d().key ?? ""}
            onInput={(e) => setD({ ...d(), key: e.currentTarget.value })}
          />
        </label>
      </Show>
      <div class="field">
        <span>协议</span>
        <Select ariaLabel="协议" value={d().kind} options={KIND_OPTIONS} onChange={(v) => setD({ ...d(), kind: v })} />
      </div>
      <label class="field row">
        <input
          type="checkbox"
          aria-label="自动获取模型列表"
          checked={d().discoverModels !== false}
          onChange={(e) => setD({ ...d(), discoverModels: e.currentTarget.checked })}
        />
        <span>自动获取模型列表</span>
        <small class="muted">
          {d().discoverModels === false
            ? "已关闭：不再请求 /models，自动拉取的模型不显示，只使用下面手动添加的模型。"
            : "开启时从上游 /models 拉取模型，并与手动添加的模型并存。"}
        </small>
      </label>
      <fieldset class="field custom-models">
        <legend>手动添加模型 ID</legend>
        <div class="row">
          <input
            aria-label="手动模型 ID"
            value={newModel()}
            placeholder="如 @preset/dsk 或 deepseek/deepseek-v4:floor"
            onInput={(e) => {
              setNewModel(e.currentTarget.value);
              setModelErr("");
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                e.preventDefault();
                addModel();
              }
            }}
          />
          <button type="button" class="btn-secondary btn-sm" onClick={addModel}>
            添加
          </button>
        </div>
        <Show when={modelErr()}>
          <p class="inline-alert" role="alert">
            {modelErr()}
          </p>
        </Show>
        <ul class="ref-list">
          <For each={d().customModels ?? []}>
            {(m) => (
              <li>
                <code>{m}</code> <small class="menu-hint">自定义</small>
                <button
                  type="button"
                  class="btn-ghost btn-sm"
                  aria-label={"删除模型 " + m}
                  onClick={() => setD({ ...d(), customModels: (d().customModels ?? []).filter((x) => x !== m) })}
                >
                  删除
                </button>
              </li>
            )}
          </For>
        </ul>
        <small class="muted">与自动拉取的模型并存，重新检测不会删除；不要求出现在上游 /models 列表中。</small>
      </fieldset>
      <label class="field">
        <span>自定义请求参数（JSON，渠道级）</span>
        <textarea
          aria-label="渠道级自定义请求参数"
          rows="4"
          spellcheck={false}
          placeholder={'{"provider":{"order":["fireworks"],"allow_fallbacks":false}}'}
          value={d().extraBodyText ?? ""}
          onInput={(e) => setD({ ...d(), extraBodyText: e.currentTarget.value })}
        />
      </label>
      <label class="field">
        <span>自定义请求参数（JSON，模型级，优先于渠道级）</span>
        <textarea
          aria-label="模型级自定义请求参数"
          rows="4"
          spellcheck={false}
          placeholder={'{"模型ID":{"service_tier":"flex"}}'}
          value={d().modelExtraText ?? ""}
          onInput={(e) => setD({ ...d(), modelExtraText: e.currentTarget.value })}
        />
      </label>
      <small class="muted">
        深度合并进请求体。model、messages、input、tools、stream、stream_options、tool_choice
        由系统管理，不能覆盖。请勿在此填写密钥。
      </small>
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

/**
 * 供应商分区：状态卡可重检、在卡内编辑（保存并检测）、删除（先列出引用再确认）/
 * Provider cards: recheck, inline edit with save-and-check, and delete with a reference confirmation.
 */
export function ProvidersSection(props: {
  items: ProviderStatus[];
  onRecheck: (id: string) => void;
  busyId: string;
  checkError: string;
  canManage: boolean;
  onSave: (provider: ProviderSave) => Promise<string>;
  onDelete?: (id: string, force: boolean) => Promise<ProviderDeleteResult>;
  /** Called with the way to close the forms while one of them has changes that are not saved. */
  onUnsavedForm?: (form?: { close: () => void }) => void;
}) {
  const [editing, setEditing] = createSignal("");
  const [adding, setAdding] = createSignal(false);
  const [editDirty, setEditDirty] = createSignal(false);
  const [addDirty, setAddDirty] = createSignal(false);
  const close = () => {
    setEditing("");
    setAdding(false);
  };
  createEffect(() => props.onUnsavedForm?.(editDirty() || addDirty() ? { close } : undefined));
  onCleanup(() => props.onUnsavedForm?.());
  const [del, setDel] = createSignal<{
    id: string;
    refs: ProviderDeleteResult["references"] | null;
    busy: boolean;
    error: string;
    done?: ProviderDeleteResult;
  } | null>(null);
  const status = (p: ProviderStatus) =>
    p.conversation_status === "ready"
      ? ["ok", "可对话"]
      : p.available
        ? ["ac", "可连通 · 对话待验证"]
        : [providerAvailability(p) === "unavailable" ? "warn" : "ac", unavailableProviderLabel(p)];
  const save = (d: ProviderDraft) =>
    props.onSave(providerPayload(d, discoveredModels(props.items.find((p) => p.provider_id === d.id))));
  const native = (p: ProviderStatus) => KIND_OPTIONS.some((k) => k.value === p.kind);
  const builtin = (p: ProviderStatus) => p.provider_id === "chatgpt" || p.kind === "chatgpt";
  const toggleForm = async (id: string) => {
    const lose = () =>
      confirmDialog({
        title: "放弃未保存的改动？",
        text: "这份供应商配置有未保存的改动，收起会丢弃草稿。",
        confirm: "放弃并收起",
      });
    if (editDirty() && !(await lose())) return;
    setEditing(editing() === id ? "" : id);
  };
  // 第一次确认后才调用；服务端若要求确认（有引用），列出引用再二次确认并 force / Confirm first; force only after showing references.
  const startDelete = (id: string) => setDel({ id, refs: null, busy: false, error: "" });
  const confirmDelete = async () => {
    const cur = del();
    if (!cur || !props.onDelete) return;
    setDel({ ...cur, busy: true, error: "" });
    try {
      const r = await props.onDelete(cur.id, cur.refs !== null);
      if (r.deleted) setDel({ ...cur, busy: false, done: r, refs: r.references });
      else setDel({ ...cur, busy: false, refs: r.references ?? [] });
    } catch (e) {
      setDel({ ...cur, busy: false, error: providerDeleteError(e) });
    }
  };
  const refText = (r: ProviderDeleteResult["references"][number]) =>
    r.kind === "tier"
      ? `档位 ${r.tier ?? "?"}（${r.scope === "project" ? "项目" : "本机"}）${r.primary ? "主模型" : ""}${r.fallback ? "备选" : ""}`
      : `会话「${r.title || r.session_id}」`;
  return (
    <>
      <div class="note-box">
        原生 API 直连上游，不经过 CPA。直接填写的密钥保存在服务端本机的系统凭据库中，保存后不会回显。
      </div>
      <Show when={props.checkError}>
        <p class="inline-alert" role="alert">
          检测失败：{zhOnly(props.checkError)}
        </p>
      </Show>
      <div class="provider-list">
        {/* A refresh brings new objects. Rows made from them would rebuild the cards and drop an open form. */}
        <For each={props.items.map((p) => p.provider_id)} fallback={<p class="empty-hint">尚未取得供应商列表</p>}>
          {(id) => (
            <Show when={props.items.find((p) => p.provider_id === id)}>
              {(p) => (
                <article class={`card provider-card${editing() === p().provider_id ? " editing" : ""}`}>
                  <div class="provider-head">
                    <div class="provider-name">
                      <strong>{p().provider_id}</strong>
                      <span class={`tag ${status(p())[0]}`}>{status(p())[1]}</span>
                    </div>
                    <div class="provider-ops">
                      <button
                        type="button"
                        class="btn-secondary btn-sm"
                        disabled={!!props.busyId}
                        onClick={() => props.onRecheck(p().provider_id)}
                      >
                        <Icon name="refresh" size={14} />
                        {props.busyId === p().provider_id ? "检测中…" : "重新检测"}
                      </button>
                      <Show when={native(p()) && props.canManage}>
                        <button
                          type="button"
                          class="btn-ghost btn-sm"
                          aria-expanded={editing() === p().provider_id}
                          onClick={() => toggleForm(p().provider_id)}
                        >
                          <Icon name="edit" size={14} />
                          {editing() === p().provider_id ? "收起" : "编辑"}
                        </button>
                      </Show>
                      <Show when={props.onDelete && props.canManage && !builtin(p())}>
                        <button
                          type="button"
                          class="btn-ghost btn-sm danger-text"
                          onClick={() => startDelete(p().provider_id)}
                        >
                          <Icon name="trash" size={14} />
                          删除
                        </button>
                      </Show>
                    </div>
                  </div>
                  <p class="provider-reason" title={p().reason}>
                    {zhReason(p().reason, p().available)}
                  </p>
                  <Show when={editing() === p().provider_id}>
                    <ProviderForm
                      initial={{
                        id: p().provider_id,
                        url: p().base_url,
                        keyEnv: p().api_key_env,
                        keyMode: p().key_source ?? (p().api_key_env ? "env" : "direct"),
                        keepKey: !p().api_key_env && p().key_set,
                        kind: p().kind,
                        ...customDraftFields(p()),
                      }}
                      idLocked
                      onDirtyChange={setEditDirty}
                      onSave={save}
                      onCancel={() => setEditing("")}
                    />
                  </Show>
                  <dl class="facts">
                    <dt>地址</dt>
                    <dd class="mono wrap">{p().base_url || "—"}</dd>
                    <dt>检测时间</dt>
                    <dd>
                      {p().checked_at_ms
                        ? formatTime(p().checked_at_ms)
                        : providerAvailability(p()) === "checking"
                          ? "检测中"
                          : "—"}
                    </dd>
                    <dt>连通性</dt>
                    <dd>
                      {CONNECTIVITY[p().connectivity ?? "unchecked"] ?? p().connectivity} · 对话{" "}
                      {CONVERSATION[p().conversation_status ?? "unverified"] ?? p().conversation_status}
                    </dd>
                    <Show when={native(p())}>
                      <dt>密钥</dt>
                      <dd>
                        {p().api_key_env ? "环境变量 " + p().api_key_env : "直接填写"} ·{" "}
                        {p().key_set ? "已设置" : <span class="warn-text">未设置</span>}
                      </dd>
                    </Show>
                    <Show when={p().kind === "agy" || p().kind.startsWith("claude")}>
                      <dt>账户</dt>
                      <dd>{p().account ?? "账户未知"}</dd>
                      <dt>登录</dt>
                      <dd>
                        请在电脑终端登录：<code>{p().kind === "agy" ? "agy login" : "claude auth login"}</code>；退出：
                        <code>{p().kind === "agy" ? "agy logout" : "claude auth logout"}</code>，然后重新检测。
                      </dd>
                    </Show>
                    <dt>模型来源</dt>
                    <dd>{SOURCE[p().models_source] ?? p().models_source}</dd>
                    <dt>模型</dt>
                    <dd>
                      {p().models.length} 个
                      <Show when={p().discover_models === false}>
                        <span class="muted">（自动获取已关闭，仅手动模型）</span>
                      </Show>
                      <span class="muted">（启用与隐藏在“模型档位 · 可用模型”里设置）</span>
                    </dd>
                    <Show when={p().models_supplemental?.length}>
                      <dt>补充</dt>
                      <dd>{p().models_supplemental?.join(", ")}：列表未收录，按已知可用加入</dd>
                    </Show>
                  </dl>
                  <Show when={p().last_error}>{(text) => <RawText label="对话失败原因" text={text()} />}</Show>
                  <Show when={p().models_error}>{(text) => <RawText label="模型拉取详情" text={text()} />}</Show>
                </article>
              )}
            </Show>
          )}
        </For>
      </div>

      <Show when={props.canManage}>
        <Show
          when={adding()}
          fallback={
            <button type="button" class="btn-secondary add-provider" onClick={() => setAdding(true)}>
              <Icon name="plus" size={14} />
              添加原生 API 供应商
            </button>
          }
        >
          <div class="card provider-card editing">
            <div class="provider-head">
              <strong>添加原生 API 供应商</strong>
            </div>
            <ProviderForm
              initial={{ ...EMPTY_PROVIDER_DRAFT }}
              onDirtyChange={setAddDirty}
              onSave={async (d) => {
                const note = await save(d);
                setAdding(false);
                return note;
              }}
              onCancel={() => setAdding(false)}
            />
          </div>
        </Show>
      </Show>

      <Show when={del()}>
        {(cur) => (
          <Dialog
            title={cur().done ? "供应商已删除" : `删除供应商「${cur().id}」？`}
            busy={cur().busy}
            onClose={() => setDel(null)}
            footer={
              <Show
                when={!cur().done}
                fallback={
                  <button type="button" class="btn-primary" onClick={() => setDel(null)}>
                    知道了
                  </button>
                }
              >
                <button type="button" class="btn-secondary" disabled={cur().busy} onClick={() => setDel(null)}>
                  取消
                </button>
                <button type="button" class="btn-danger" disabled={cur().busy} onClick={() => void confirmDelete()}>
                  {cur().busy ? "处理中…" : cur().refs ? "仍然删除" : "确认删除"}
                </button>
              </Show>
            }
          >
            <Show when={cur().error}>
              <p class="inline-alert" role="alert">
                {cur().error}
              </p>
            </Show>
            <Show
              when={cur().done}
              fallback={
                <>
                  <p>删除后会移除该供应商配置并清理它在本机保存的密钥变量（不会撤销远端账号）。</p>
                  <Show when={cur().refs === null}>
                    <p class="muted">删除前会先检查是否有档位或会话在用它。</p>
                  </Show>
                  <Show when={(cur().refs ?? []).length > 0}>
                    <p>
                      以下档位和会话仍引用它。删除后它们会显示“已失效”，发送前需要重新选择模型，不会自动换成别的供应商：
                    </p>
                    <ul class="ref-list">
                      <For each={cur().refs ?? []}>{(r) => <li>{refText(r)}</li>}</For>
                    </ul>
                  </Show>
                </>
              }
            >
              <p>已删除「{cur().id}」。</p>
              <Show when={(cur().done!.references ?? []).length > 0}>
                <p class="inline-alert">以下档位或会话仍指向它，已标为“已失效”，请到“模型档位”或会话里重新选择：</p>
                <ul class="ref-list">
                  <For each={cur().done!.references}>{(r) => <li>{refText(r)}</li>}</For>
                </ul>
              </Show>
            </Show>
          </Dialog>
        )}
      </Show>
    </>
  );
}
