import { createSignal, For, Show } from "solid-js";
import { decisionNotice, prefetchAutoOffNotice, type DecisionSettings as Settings } from "./decisionCore.ts";
import { Icon, Select, Toggle } from "./ui.tsx";

/**
 * 自动化分区，只编辑草稿；持久化统一走设置页底部保存条 / Decision API section; edits a draft only,
 * persistence goes through the settings save bar. 密钥不回显 / keys are never echoed back.
 */
export function DecisionSection(props: {
  settings: Settings | undefined;
  loadError: string;
  keyText: string;
  onKey: (v: string) => void;
  patch: (value: Partial<Settings>) => void;
  onRefresh: () => void;
  busy: boolean;
  onDeleteKey?: (keyId: string) => Promise<void>;
}) {
  const [keyBusy, setKeyBusy] = createSignal("");
  const [keyError, setKeyError] = createSignal("");
  const removeKey = async (keyId: string, label: string) => {
    if (
      !props.onDeleteKey ||
      !window.confirm(
        `删除 ${label}？保存态密钥会从本机加密存储中移除，环境变量引用会尝试删除本机用户环境变量，不会撤销远端密钥。`,
      )
    )
      return;
    setKeyBusy(keyId);
    setKeyError("");
    try {
      await props.onDeleteKey(keyId);
    } catch (e) {
      setKeyError("删除失败：" + (e instanceof Error ? e.message : String(e)));
    } finally {
      setKeyBusy("");
    }
  };
  const num = (fn: (n: number) => void) => (e: InputEvent & { currentTarget: HTMLInputElement }) =>
    fn(Number(e.currentTarget.value));
  return (
    <>
      <div class="note-box">
        使用 Gemini 做决策时，可能按请求发送相关对话、账本或代码片段。开启前请确认允许将这些数据发给 Google。
      </div>
      <Show when={props.loadError}>
        <p class="warn-text" role="alert">
          {props.loadError}
        </p>
      </Show>
      <Show when={props.settings}>
        {(s) => (
          <>
            <Show when={decisionNotice(s())}>
              <p class="inline-alert" role="status">
                {decisionNotice(s())}；自动选择回退到保存的基准值；预取按原规则回退，发送不受影响。
              </p>
            </Show>
            <Show when={prefetchAutoOffNotice(s())}>
              <div class="inline-alert" role="status">
                <span>{prefetchAutoOffNotice(s())}</span>{" "}
                <button
                  type="button"
                  class="btn-secondary btn-sm"
                  onClick={() => props.patch({ prefetch_backend: "gemini" })}
                >
                  手动重新开启决策 API
                </button>
              </div>
            </Show>
            <h3 class="group-h">后端</h3>
            <div class="settings-group">
              <div class="row">
                <div class="row-l">
                  <div>预取分流后端</div>
                  <div class="row-d">回答前的预取分流由谁来判断</div>
                </div>
                <Select
                  ariaLabel="预取分流后端"
                  placement="bottom-end"
                  value={s().prefetch_backend}
                  onChange={(v) => props.patch({ prefetch_backend: v as Settings["prefetch_backend"] })}
                  options={[
                    { value: "low", label: "low 档模型（默认）" },
                    { value: "gemini", label: "Gemini 决策 API" },
                  ]}
                />
              </div>
            </div>

            <h3 class="group-h">自动选档</h3>
            <div class="settings-group">
              <div class="row">
                <div class="row-l">
                  <div>自动决策</div>
                  <div class="row-d">
                    默认关闭；仅在会话选择器设为“自动”时生效。开启并保存后，会话的档位或思考选择器里会出现“自动”项。
                  </div>
                </div>
                <Toggle
                  label="自动选档"
                  checked={s().auto_tier ?? false}
                  onChange={(v) => props.patch({ auto_tier: v })}
                />
              </div>
              <Show when={s().auto_tier}>
                <div class="row">
                  <div class="row-l">
                    <div>自动模式</div>
                  </div>
                  <Select
                    ariaLabel="自动模式"
                    placement="bottom-end"
                    width={280}
                    value={s().auto_tier_mode ?? "effort"}
                    onChange={(v) => props.patch({ auto_tier_mode: v as Settings["auto_tier_mode"] })}
                    options={[
                      { value: "effort", label: "仅调整当前模型思考强度（默认）" },
                      { value: "tier", label: "切换 low / med / high 档位" },
                    ]}
                  />
                </div>
                <div class="row">
                  <div class="row-l">
                    <div>降档保守策略</div>
                    <div class="row-d">
                      同一模型仅调思考时，Claude / GPT 订阅可自由升降；换模型、第三方或 AGY
                      改思考会重建缓存，默认连续两轮同一降档建议才采用。0 表示只升不降。未知模型或不支持独立 effort
                      的后端保留现状，仅在回合开始时调整。
                    </div>
                  </div>
                  <Select
                    ariaLabel="降档保守策略"
                    placement="bottom-end"
                    width={260}
                    value={String(s().tier_downgrade_confirmations ?? 2)}
                    onChange={(v) => props.patch({ tier_downgrade_confirmations: Number(v) })}
                    options={[
                      { value: "0", label: "只升不降" },
                      ...[2, 3, 4, 5, 6, 7, 8, 9, 10].map((n) => ({
                        value: String(n),
                        label: `连续 ${n} 次相同建议才降档`,
                      })),
                    ]}
                  />
                </div>
              </Show>
              <div class="row">
                <div class="row-l">
                  <div>影子模式</div>
                  <div class="row-d">只记录建议，不改变手选；在同一次回合前请求</div>
                </div>
                <Toggle
                  label="影子模式"
                  checked={s().auto_tier_shadow ?? false}
                  onChange={(v) => props.patch({ auto_tier_shadow: v })}
                />
              </div>
            </div>

            <h3 class="group-h">自动续跑</h3>
            <div class="settings-group">
              <div class="row">
                <div class="row-l">
                  <div>提前停止时自动续跑一次</div>
                  <div class="row-d">只在符合提前停止条件且不需要用户补充信息时续跑。</div>
                </div>
                <Toggle
                  label="提前停止自动续跑"
                  checked={s().early_stop ?? false}
                  onChange={(v) => props.patch({ early_stop: v })}
                />
              </div>
              <Show when={s().early_stop}>
                <div class="row">
                  <div class="row-l">
                    <div>续跑阈值</div>
                    <div class="row-d">至少 0.85</div>
                  </div>
                  <input
                    class="num"
                    aria-label="自动续跑概率阈值"
                    type="number"
                    min="0.85"
                    max="1"
                    step="0.01"
                    value={s().early_stop_threshold ?? 0.9}
                    onInput={num((n) => props.patch({ early_stop_threshold: n }))}
                  />
                </div>
                <div class="row">
                  <div class="row-l">
                    <div>回合末决策超时</div>
                    <div class="row-d">毫秒</div>
                  </div>
                  <input
                    class="num"
                    aria-label="回合末决策超时"
                    type="number"
                    min="100"
                    max="8000"
                    step="100"
                    value={s().early_stop_timeout_ms ?? 6000}
                    onInput={num((n) => props.patch({ early_stop_timeout_ms: n }))}
                  />
                </div>
              </Show>
            </div>

            <Show when={s().prefetch_backend === "gemini" || s().early_stop || s().auto_tier}>
              <h3 class="group-h">决策 API 密钥</h3>
              <div class="settings-group">
                <div class="row">
                  <div class="row-l">
                    <div>密钥状态</div>
                    <div class="row-d">不回显明文</div>
                  </div>
                  <span class={s().configured ? "tag ok" : "tag warn"}>{s().configured ? "已配置" : "未配置"}</span>
                </div>
                <div class="row">
                  <div class="row-l">
                    <div>环境变量名</div>
                    <div class="row-d">
                      读取 Windows 用户环境变量 GEMINI_API_KEY、GEMINI_API_KEY_2
                      等，跳过空值。每日限额在太平洋时间零点恢复。
                    </div>
                  </div>
                  <input
                    aria-label="决策密钥环境变量"
                    value={s().api_key_env}
                    placeholder="GEMINI_API_KEY"
                    onInput={(e) => props.patch({ api_key_env: e.currentTarget.value })}
                  />
                </div>
                <div class="row stack">
                  <div class="row-l">
                    <div>或设置多个新 key</div>
                    <div class="row-d">每行一个，仅加密保存；保存后不回显</div>
                  </div>
                  <textarea
                    aria-label="决策 API 新密钥"
                    class="secret"
                    autocomplete="off"
                    spellcheck={false}
                    value={props.keyText}
                    onInput={(e) => props.onKey(e.currentTarget.value)}
                  />
                </div>
                <Show when={keyError()}>
                  <p class="inline-alert" role="alert">
                    {keyError()}
                  </p>
                </Show>
                <For each={s().saved_keys ?? []}>
                  {(k) => (
                    <div class="row">
                      <div class="row-l">
                        <div>已保存的密钥</div>
                        <div class="row-d mono">…{k.suffix}</div>
                      </div>
                      <span class="muted">{s().keys?.find((x) => x.suffix === k.suffix)?.status ?? ""}</span>
                      <Show when={props.onDeleteKey}>
                        <button
                          type="button"
                          class="btn-ghost btn-sm danger-text"
                          disabled={keyBusy() === k.key_id}
                          aria-label={`删除密钥 …${k.suffix}`}
                          onClick={() => void removeKey(k.key_id, `密钥 …${k.suffix}`)}
                        >
                          <Icon name="trash" size={14} />
                          {keyBusy() === k.key_id ? "删除中…" : "删除"}
                        </button>
                      </Show>
                    </div>
                  )}
                </For>
                <For each={s().environment_keys ?? []}>
                  {(k) => (
                    <div class="row">
                      <div class="row-l">
                        <div>环境变量</div>
                        <div class="row-d mono">{k.name}</div>
                      </div>
                      <Show when={props.onDeleteKey}>
                        <button
                          type="button"
                          class="btn-ghost btn-sm danger-text"
                          disabled={keyBusy() === k.key_id}
                          aria-label={`删除环境变量引用 ${k.name}`}
                          onClick={() => void removeKey(k.key_id, `环境变量 ${k.name}`)}
                        >
                          <Icon name="trash" size={14} />
                          {keyBusy() === k.key_id ? "删除中…" : "删除"}
                        </button>
                      </Show>
                    </div>
                  )}
                </For>
                <Show when={!s().saved_keys && !s().environment_keys}>
                  <For each={s().keys ?? []}>
                    {(k) => (
                      <div class="row">
                        <div class="row-l">
                          <div>Key {k.index}</div>
                          <div class="row-d mono">…{k.suffix}</div>
                        </div>
                        <span class="muted">
                          {k.status}
                          <Show when={k.cooldown_until_ms > Date.now()}>
                            {" "}
                            · 冷却至 {new Date(k.cooldown_until_ms).toLocaleString("zh-CN")}
                          </Show>
                        </span>
                      </div>
                    )}
                  </For>
                </Show>
              </div>

              <h3 class="group-h">预取方式</h3>
              <div class="settings-group">
                <div class="row">
                  <div class="row-l">
                    <div>先判断要不要预取，需要时由低价模型只读调查</div>
                    <div class="row-d">决策 API 不可用时，按当前配置和任务条件走其他预取路径，也可能跳过预取。</div>
                  </div>
                  <Show when={(s().prefetch_mode ?? "agent") !== "agent"} fallback={<span class="tag ok">默认</span>}>
                    <button
                      type="button"
                      class="btn-secondary btn-sm"
                      onClick={() => props.patch({ prefetch_mode: "agent" })}
                    >
                      恢复默认
                    </button>
                  </Show>
                </div>
              </div>
            </Show>

            <details class="advanced">
              <summary>高级：技术参数与开发开关</summary>
              <div class="settings-group">
                <div class="row">
                  <div class="row-l">
                    <div>省钱预取第二阶段（开发）</div>
                    <div class="row-d">本地优先、显示进度并可跳过；默认关闭</div>
                  </div>
                  <Toggle
                    label="省钱预取第二阶段"
                    checked={s().prefetch_next ?? false}
                    onChange={(v) => props.patch({ prefetch_next: v })}
                  />
                </div>
                <Show when={s().prefetch_next}>
                  <div class="row">
                    <div class="row-l">
                      <div>净成本门槛（开发）</div>
                      <div class="row-d">价格未知、主模型并不更贵或预计没有净收益时，不派调查子代理。</div>
                    </div>
                    <Toggle
                      label="预取净成本门槛"
                      checked={s().prefetch_cost_gate ?? true}
                      onChange={(v) => props.patch({ prefetch_cost_gate: v })}
                    />
                  </div>
                </Show>
                <div class="row">
                  <div class="row-l">
                    <div>升档置信门槛</div>
                  </div>
                  <input
                    class="num"
                    aria-label="升档置信门槛"
                    type="number"
                    min="0"
                    max="1"
                    step="0.01"
                    value={s().tier_upgrade_threshold ?? 0.6}
                    onInput={num((n) => props.patch({ tier_upgrade_threshold: n }))}
                  />
                </div>
                <div class="row">
                  <div class="row-l">
                    <div>降档置信门槛</div>
                  </div>
                  <input
                    class="num"
                    aria-label="降档置信门槛"
                    type="number"
                    min="0"
                    max="1"
                    step="0.01"
                    value={s().tier_downgrade_threshold ?? 0.85}
                    onInput={num((n) => props.patch({ tier_downgrade_threshold: n }))}
                  />
                </div>
                <div class="row">
                  <div class="row-l">
                    <div>防滑坡保护轮数</div>
                  </div>
                  <input
                    class="num"
                    aria-label="防滑坡保护轮数"
                    type="number"
                    min="0"
                    max="20"
                    value={s().tier_slump_protection_turns ?? 3}
                    onInput={num((n) => props.patch({ tier_slump_protection_turns: n }))}
                  />
                </div>
                <div class="row">
                  <div class="row-l">
                    <div>净收益自动关统计窗口</div>
                    <div class="row-d">统计近 N 轮 prefetch.outcome（0 表示不自动关闭，默认 50）</div>
                  </div>
                  <input
                    class="num"
                    aria-label="净收益自动关统计窗口"
                    type="number"
                    min="0"
                    max="500"
                    step="1"
                    value={s().prefetch_auto_off_window ?? 50}
                    onInput={num((n) => props.patch({ prefetch_auto_off_window: n }))}
                  />
                </div>
                <Show when={s().prefetch_backend === "gemini" || s().early_stop || s().auto_tier}>
                  <div class="row">
                    <div class="row-l">
                      <div>预取阈值</div>
                      <div class="row-d mono">prefetch_threshold</div>
                    </div>
                    <input
                      class="num"
                      aria-label="预取阈值"
                      type="number"
                      min="0"
                      max="1"
                      step="0.05"
                      value={s().prefetch_threshold}
                      onInput={num((n) => props.patch({ prefetch_threshold: n }))}
                    />
                  </div>
                  <div class="row">
                    <div class="row-l">
                      <div>文件相关性阈值</div>
                      <div class="row-d mono">relevance_threshold</div>
                    </div>
                    <input
                      class="num"
                      aria-label="文件相关性阈值"
                      type="number"
                      min="0"
                      max="1"
                      step="0.05"
                      value={s().relevance_threshold}
                      onInput={num((n) => props.patch({ relevance_threshold: n }))}
                    />
                  </div>
                  <Show when={(s().prefetch_mode ?? "agent") === "agent"}>
                    <div class="row">
                      <div class="row-l">
                        <div>子代理超时</div>
                        <div class="row-d">毫秒</div>
                      </div>
                      <input
                        class="num"
                        aria-label="子代理超时"
                        type="number"
                        min="100"
                        max="120000"
                        step="1000"
                        value={s().prefetch_subagent_timeout_ms ?? 30000}
                        onInput={num((n) => props.patch({ prefetch_subagent_timeout_ms: n }))}
                      />
                    </div>
                  </Show>
                  <Show when={s().prefetch_next}>
                    <div class="row stack">
                      <div class="row-l">
                        <div>净收益估算单价（USD / 百万 token）</div>
                        <div class="row-d">
                          这些是可覆盖的费用假设，不是账单。配置键 prefetch_prices 使用精确
                          provider/model；未知价格不派子代理。调查预算：6500 缓存写入 + 1000 输出；另扣 1000 token
                          注入费用。可在 config.json 或 decision.set 中覆盖单价。
                        </div>
                      </div>
                      <pre class="code-block">{JSON.stringify(s().prefetch_prices ?? {}, null, 2)}</pre>
                    </div>
                  </Show>
                </Show>
              </div>
            </details>
            <div class="section-tools">
              <button type="button" class="btn-secondary btn-sm" disabled={props.busy} onClick={props.onRefresh}>
                刷新配置状态
              </button>
              <span class="muted">只读取服务端当前配置，不保存</span>
            </div>
          </>
        )}
      </Show>
    </>
  );
}
