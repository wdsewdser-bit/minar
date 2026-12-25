import { Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { LoadError } from "../../components/LoadError.tsx";
import { Popover } from "../../components/Popover.tsx";
import { formatTokens } from "../../lib/format/tokens.ts";
import { createModelPool, type ModelPoolSource, type ModelPoolState } from "./createModelPool.ts";
import { ModelPoolGroup } from "./ModelPoolGroup.tsx";

/**
 * All models in one list, each with a switch and its limits. A model that is switched off is offered neither in the
 * chat nor for a tier. The server keeps the state, so the command line shows the same.
 */
export function ModelPool(props: ModelPoolSource) {
  const pool = createModelPool(props);
  const summary = () => {
    const items = pool.items();
    if (!items) return pool.loadError() ? "模型读取失败" : "正在读取模型…";
    return `已启用 ${items.filter(pool.isEnabled).length} / ${items.length} 个模型`;
  };
  return (
    <div class="pool-row">
      <div class="row-l">
        <div>可用模型</div>
        <div class="row-d">
          关闭的模型会从聊天和档位的备选列表隐藏，不会删除历史记录。设置存在服务端，命令行与网页共用。
        </div>
      </div>
      <Popover
        ariaLabel="管理可用模型"
        value={summary()}
        triggerClass="select-trigger pool-trigger"
        panelClass="pool-popover"
        placement="bottom-end"
        width={760}
        focusSelector="input"
        // The keyboard of a phone resizes and scrolls the page; typing into a field must not close the list.
        explicitDismissal
        label={
          <>
            <span class="select-v">{summary()}</span>
            <Icon name="down" size={13} class="select-caret" />
          </>
        }
      >
        {() => <PoolPanel pool={pool} />}
      </Popover>
    </div>
  );
}

function PoolPanel(props: { pool: ModelPoolState }) {
  const { items, query, setQuery, groups, error, loadError, reload, globalOutput } = props.pool;
  return (
    <div class="pool-panel">
      <input
        class="mt-search"
        type="search"
        aria-label="搜索模型"
        placeholder="搜索模型或供应商"
        value={query()}
        onInput={(e) => setQuery(e.currentTarget.value)}
      />
      <p class="pool-foot muted">
        没有已知输出上限的模型使用全局默认 {formatTokens(globalOutput())}
        ，在「功能与上下文」中修改。优先级：模型单独设置 &gt; 已知能力 &gt; 全局默认
      </p>
      <Show when={error()}>
        <p class="inline-alert" role="alert">
          <Icon name="alert" size={14} />
          {error()}
        </p>
      </Show>
      <Show when={loadError()}>
        <LoadError message={`读取失败：${loadError()}`} onRetry={() => void reload()} />
      </Show>
      <div class="pool-list">
        <KeyedFor
          each={groups()}
          by={([provider]) => provider}
          fallback={
            <Show when={items() || !loadError()}>
              <p class="empty-hint">{items() ? "没有匹配的模型" : "正在读取…"}</p>
            </Show>
          }
        >
          {(group) => <ModelPoolGroup pool={props.pool} provider={group()[0]} models={group()[1]} />}
        </KeyedFor>
      </div>
      <p class="pool-foot muted">
        被档位绑定的模型不能关闭，先在下方改绑定。缓存时间支持 5m / 1h / 秒数（0=关闭），留空=继承；保活间隔需 ≥30s
        且小于缓存时间。注：Claude / Anthropic 通道 wire 上仅支持 5m（300s）和
        1h（3600s），填其它值会阻止保活并回退默认请求 TTL；其它通道仅影响保活计时。
      </p>
    </div>
  );
}
