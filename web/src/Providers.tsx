import { For, Show } from "solid-js";
import type { ProviderStatus } from "./providerCore.ts";
import type { ProviderDraft } from "./settingsSave.ts";
import { Icon } from "./ui.tsx";
import { zhOnly } from "./prefs.ts";

const CONNECTIVITY: Record<string, string> = { unchecked: "未检测", reachable: "可连通", unreachable: "不可连通" };
const CONVERSATION: Record<string, string> = { unverified: "待验证", ready: "已验证", auth_invalid: "认证无效", unavailable: "不可用" };
const SOURCE: Record<string, string> = { fallback: "回退列表", discovered: "已发现", sdk: "SDK", config: "配置" };

export const EMPTY_PROVIDER_DRAFT: ProviderDraft = { id: "", url: "", keyEnv: "", kind: "chat_completions" };

/**
 * 供应商分区：状态卡即时重检；原生 API 表单只填草稿，保存走底部保存条 /
 * Provider cards recheck immediately; the native API form edits a draft saved via the save bar.
 */
export function ProvidersSection(props: {
  items: ProviderStatus[];
  draft: ProviderDraft;
  onDraft: (d: ProviderDraft) => void;
  onRecheck: (id: string) => void;
  busyId: string;
  checkError: string;
}) {
  const status = (p: ProviderStatus) =>
    p.conversation_status === "ready" ? ["ok", "可对话"] : p.available ? ["ac", "可连通 · 对话待验证"] : ["warn", "不可用"];
  return (
    <>
      <div class="note-box">原生 API 直连上游，不经过 CPA。这里只保存密钥所在的环境变量名，不保存密钥值。</div>
      <Show when={props.checkError}><p class="inline-alert" role="alert">检测失败：{props.checkError}</p></Show>
      <div class="provider-list">
        <For each={props.items} fallback={<p class="empty-hint">尚未取得供应商列表</p>}>
          {(p) => (
            <article class="card provider-card">
              <div class="provider-head">
                <div class="provider-name">
                  <strong>{p.provider_id}</strong>
                  <span class={`tag ${status(p)[0]}`}>{status(p)[1]}</span>
                </div>
                <div class="provider-ops">
                  <button type="button" class="btn-secondary btn-sm" disabled={!!props.busyId} onClick={() => props.onRecheck(p.provider_id)}>
                    <Icon name="refresh" size={14} />{props.busyId === p.provider_id ? "检测中…" : "重新检测"}
                  </button>
                  <Show when={p.api_key_env}>
                    <button type="button" class="btn-ghost btn-sm" disabled={!!props.busyId} onClick={() => props.onDraft({ id: p.provider_id, url: p.base_url, keyEnv: p.api_key_env, kind: p.kind })}>编辑</button>
                  </Show>
                </div>
              </div>
              <p class="provider-reason">{zhOnly(p.reason)}</p>
              <dl class="facts">
                <dt>地址</dt><dd class="mono wrap">{p.base_url || "—"}</dd>
                <dt>检测时间</dt><dd>{p.checked_at_ms ? new Date(p.checked_at_ms).toLocaleString("zh-CN") : "检测中"}</dd>
                <dt>连通性</dt><dd>{CONNECTIVITY[p.connectivity ?? "unchecked"] ?? p.connectivity} · 对话 {CONVERSATION[p.conversation_status ?? "unverified"] ?? p.conversation_status}</dd>
                <Show when={p.api_key_env}><dt>密钥变量</dt><dd><span class="mono">{p.api_key_env}</span> · {p.key_set ? "已设置" : <span class="warn-text">未设置</span>}</dd></Show>
                <Show when={p.kind === "agy" || p.kind.startsWith("claude")}>
                  <dt>账户</dt><dd>{p.account ?? "账户未知"}</dd>
                  <dt>登录</dt>
                  <dd>请在电脑终端登录：<code>{p.kind === "agy" ? "agy login" : "claude auth login"}</code>；退出：<code>{p.kind === "agy" ? "agy logout" : "claude auth logout"}</code>，然后重新检测。</dd>
                </Show>
                <dt>模型来源</dt><dd>{SOURCE[p.models_source] ?? p.models_source}</dd>
                <dt>模型</dt><dd class="mono wrap">{p.models.join(", ") || "—"}</dd>
                <Show when={p.models_supplemental?.length}><dt>补充</dt><dd>{p.models_supplemental?.join(", ")}：列表未收录，按已知可用加入</dd></Show>
              </dl>
              <Show when={p.last_error}><details class="raw"><summary>对话失败原因</summary><pre>{p.last_error}</pre></details></Show>
              <Show when={p.models_error}><details class="raw"><summary>模型拉取详情</summary><pre>{p.models_error}</pre></details></Show>
            </article>
          )}
        </For>
      </div>

      <h3 class="group-h">添加 / 编辑原生 API</h3>
      <div class="card">
        <div class="row">
          <div class="row-l"><div>供应商 ID</div><div class="row-d">字母、数字、下划线或连字符；与已有 ID 相同即为编辑</div></div>
          <input aria-label="供应商 ID" value={props.draft.id} onInput={(e) => props.onDraft({ ...props.draft, id: e.currentTarget.value })} />
        </div>
        <div class="row">
          <div class="row-l"><div>地址</div></div>
          <input aria-label="供应商地址" type="url" placeholder="https://api.example.com/v1" value={props.draft.url} onInput={(e) => props.onDraft({ ...props.draft, url: e.currentTarget.value })} />
        </div>
        <div class="row">
          <div class="row-l"><div>密钥环境变量名</div><div class="row-d">填变量名，不是密钥值</div></div>
          <input aria-label="密钥环境变量名" placeholder="MY_API_KEY" value={props.draft.keyEnv} onInput={(e) => props.onDraft({ ...props.draft, keyEnv: e.currentTarget.value })} />
        </div>
        <div class="row">
          <div class="row-l"><div>协议</div></div>
          <select aria-label="协议" value={props.draft.kind} onChange={(e) => props.onDraft({ ...props.draft, kind: e.currentTarget.value })}>
            <option value="chat_completions">OpenAI chat</option>
            <option value="responses">OpenAI responses</option>
            <option value="deepseek">DeepSeek</option>
            <option value="anthropic">Anthropic</option>
          </select>
        </div>
        <div class="row">
          <span class="muted">保存后会检测连通性并拉取模型列表，结果在保存条里逐项报告。</span>
          <button type="button" class="btn-ghost btn-sm" onClick={() => props.onDraft({ ...EMPTY_PROVIDER_DRAFT })}>清空表单</button>
        </div>
      </div>
    </>
  );
}
