import { createSignal, For, Show } from "solid-js";
import { confirmDialog } from "../../../components/ConfirmDialog.tsx";
import { Icon } from "../../../components/Icon.tsx";
import { SettingsRow } from "../../../components/SettingsCard.tsx";
import { errorText } from "../../../lib/errors.ts";
import { formatTime } from "../../../lib/format/time.ts";
import type { DecisionSettings } from "../../../rpc/wire.ts";
import type { DecisionDraft } from "../drafts/createDecisionDraft.ts";

/** The keys of the decision service. Only the last characters of a saved key are shown. */
export function DecisionKeys(props: { decision: DecisionDraft; settings: DecisionSettings }) {
  const { edit, newKeys, setNewKeys, canDeleteKeys, deleteKey } = props.decision;
  const [deleting, setDeleting] = createSignal("");
  const [error, setError] = createSignal("");
  const remove = async (keyId: string, label: string) => {
    const yes = await confirmDialog({
      title: `删除 ${label}？`,
      text: "保存态密钥会从本机加密存储中移除，环境变量引用会尝试删除本机用户环境变量，不会撤销远端密钥。",
      confirm: "删除",
    });
    if (!yes) return;
    setDeleting(keyId);
    setError("");
    try {
      await deleteKey(keyId);
    } catch (reason) {
      setError(`删除失败：${errorText(reason)}`);
    } finally {
      setDeleting("");
    }
  };
  const DeleteButton = (button: { keyId: string; label: string; ariaLabel: string }) => (
    <Show when={canDeleteKeys()}>
      <button
        type="button"
        class="btn-ghost btn-sm danger-text"
        disabled={deleting() === button.keyId}
        aria-label={button.ariaLabel}
        onClick={() => void remove(button.keyId, button.label)}
      >
        <Icon name="trash" size={14} />
        {deleting() === button.keyId ? "删除中…" : "删除"}
      </button>
    </Show>
  );
  return (
    <>
      <h3 class="group-h">决策 API 密钥</h3>
      <div class="settings-group">
        <SettingsRow title="密钥状态" desc="不回显明文">
          <span class={props.settings.configured ? "tag ok" : "tag warn"}>
            {props.settings.configured ? "已配置" : "未配置"}
          </span>
        </SettingsRow>
        <SettingsRow
          title="环境变量名"
          desc="读取 Windows 用户环境变量 GEMINI_API_KEY、GEMINI_API_KEY_2 等，跳过空值。每日限额在太平洋时间零点恢复。"
        >
          <input
            aria-label="决策密钥环境变量"
            value={props.settings.api_key_env}
            placeholder="GEMINI_API_KEY"
            onInput={(e) => edit({ api_key_env: e.currentTarget.value })}
          />
        </SettingsRow>
        <SettingsRow title="或设置多个新 key" desc="每行一个，仅加密保存；保存后不回显" stack>
          <textarea
            aria-label="决策 API 新密钥"
            class="secret"
            autocomplete="off"
            spellcheck={false}
            value={newKeys()}
            onInput={(e) => setNewKeys(e.currentTarget.value)}
          />
        </SettingsRow>
        <Show when={error()}>
          <p class="inline-alert" role="alert">
            {error()}
          </p>
        </Show>
        <For each={props.settings.saved_keys ?? []}>
          {(key) => (
            <SettingsRow title="已保存的密钥" desc={<>…{key.suffix}</>} mono>
              <span class="muted">
                {props.settings.keys?.find((known) => known.suffix === key.suffix)?.status ?? ""}
              </span>
              <DeleteButton keyId={key.key_id} label={`密钥 …${key.suffix}`} ariaLabel={`删除密钥 …${key.suffix}`} />
            </SettingsRow>
          )}
        </For>
        <For each={props.settings.environment_keys ?? []}>
          {(key) => (
            <SettingsRow title="环境变量" desc={key.name} mono>
              <DeleteButton
                keyId={key.key_id}
                label={`环境变量 ${key.name}`}
                ariaLabel={`删除环境变量引用 ${key.name}`}
              />
            </SettingsRow>
          )}
        </For>
        {/* A server that does not say where its keys come from. */}
        <Show when={!props.settings.saved_keys && !props.settings.environment_keys}>
          <For each={props.settings.keys ?? []}>
            {(key) => (
              <SettingsRow title={<>Key {key.index}</>} desc={<>…{key.suffix}</>} mono>
                <span class="muted">
                  {key.status}
                  <Show when={key.cooldown_until_ms > Date.now()}> · 冷却至 {formatTime(key.cooldown_until_ms)}</Show>
                </span>
              </SettingsRow>
            )}
          </For>
        </Show>
      </div>
    </>
  );
}
