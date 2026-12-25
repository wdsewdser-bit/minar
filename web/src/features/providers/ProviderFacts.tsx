import { Show } from "solid-js";
import { formatTime } from "../../lib/format/time.ts";
import type { ProviderStatus } from "../../rpc/wire.ts";
import { isNativeApi } from "./providerDraft.ts";
import { providerAvailability } from "./providerStatus.ts";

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

/** What the server knows about a provider: address, last check, key, login and models. */
export function ProviderFacts(props: { provider: ProviderStatus }) {
  return (
    <dl class="facts">
      <dt>地址</dt>
      <dd class="mono wrap">{props.provider.base_url || "—"}</dd>
      <dt>检测时间</dt>
      <dd>
        {props.provider.checked_at_ms
          ? formatTime(props.provider.checked_at_ms)
          : providerAvailability(props.provider) === "checking"
            ? "检测中"
            : "—"}
      </dd>
      <dt>连通性</dt>
      <dd>
        {CONNECTIVITY[props.provider.connectivity ?? "unchecked"] ?? props.provider.connectivity} · 对话{" "}
        {CONVERSATION[props.provider.conversation_status ?? "unverified"] ?? props.provider.conversation_status}
      </dd>
      <Show when={isNativeApi(props.provider.kind)}>
        <dt>密钥</dt>
        <dd>
          {props.provider.api_key_env ? "环境变量 " + props.provider.api_key_env : "直接填写"} ·{" "}
          {props.provider.key_set ? "已设置" : <span class="warn-text">未设置</span>}
        </dd>
      </Show>
      <Show when={props.provider.kind === "agy" || props.provider.kind.startsWith("claude")}>
        <dt>账户</dt>
        <dd>{props.provider.account ?? "账户未知"}</dd>
        <dt>登录</dt>
        <dd>
          请在电脑终端登录：<code>{props.provider.kind === "agy" ? "agy login" : "claude auth login"}</code>；退出：
          <code>{props.provider.kind === "agy" ? "agy logout" : "claude auth logout"}</code>，然后重新检测。
        </dd>
      </Show>
      <dt>模型来源</dt>
      <dd>{SOURCE[props.provider.models_source] ?? props.provider.models_source}</dd>
      <dt>模型</dt>
      <dd>
        {props.provider.models.length} 个
        <Show when={props.provider.discover_models === false}>
          <span class="muted">（自动获取已关闭，仅手动模型）</span>
        </Show>
        <span class="muted">（启用与隐藏在“模型档位 · 可用模型”里设置）</span>
      </dd>
      <Show when={props.provider.models_supplemental?.length}>
        <dt>补充</dt>
        <dd>{props.provider.models_supplemental?.join(", ")}：列表未收录，按已知可用加入</dd>
      </Show>
    </dl>
  );
}
