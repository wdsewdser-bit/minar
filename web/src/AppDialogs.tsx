import { Show } from "solid-js";
import { zhOnly } from "./prefs.ts";
import { workspaceOptionLabel } from "./state.tsx";
import type { WorkspaceInfo } from "./types.ts";
import { Dialog, Select } from "./ui.tsx";

export function CreateSessionDialog(props: {
  open: boolean;
  creating: boolean;
  title: string;
  onTitle: (v: string) => void;
  wsMode: "existing" | "custom";
  onWsMode: (mode: "existing" | "custom") => void;
  wsSelected: string;
  onWsSelected: (v: string) => void;
  wsCustom: string;
  onWsCustom: (v: string) => void;
  workspaces: WorkspaceInfo[];
  ultra: boolean;
  onUltra: (v: boolean) => void;
  error: string;
  onClearError: () => void;
  onClose: () => void;
  onSubmit: (e: Event) => void;
}) {
  return (
    <Show when={props.open}>
      <Dialog
        title="新建会话"
        as="form"
        busy={props.creating}
        onClose={props.onClose}
        onSubmit={props.onSubmit}
        footer={
          <>
            <button type="button" class="btn-secondary" disabled={props.creating} onClick={props.onClose}>
              取消
            </button>
            <button type="submit" class="btn-primary" disabled={props.creating}>
              {props.creating ? "创建中…" : "确认创建"}
            </button>
          </>
        }
      >
        <label class="field">
          <span>会话标题（可选）</span>
          <input
            type="text"
            placeholder="留空将使用默认标题"
            value={props.title}
            onInput={(e) => props.onTitle(e.currentTarget.value)}
          />
        </label>
        <div class="field">
          <span>工作目录</span>
          <div class="segmented" role="radiogroup" aria-label="工作目录选择方式">
            <button
              type="button"
              role="radio"
              aria-checked={props.wsMode === "existing"}
              class={props.wsMode === "existing" ? "on" : ""}
              onClick={() => {
                props.onWsMode("existing");
                props.onClearError();
              }}
            >
              已有工作区
            </button>
            <button
              type="button"
              role="radio"
              aria-checked={props.wsMode === "custom"}
              class={props.wsMode === "custom" ? "on" : ""}
              onClick={() => {
                props.onWsMode("custom");
                props.onClearError();
              }}
            >
              手动输入路径
            </button>
          </div>
          <Show
            when={props.wsMode === "existing"}
            fallback={
              <>
                <input
                  type="text"
                  aria-label="手动输入工作目录路径"
                  placeholder="例如 D:\Projects\my-repo"
                  value={props.wsCustom}
                  onInput={(e) => props.onWsCustom(e.currentTarget.value)}
                />
                <span class="row-d">提交后由服务端校验该目录是否存在</span>
              </>
            }
          >
            <Select
              ariaLabel="选择已有工作区"
              class="full"
              width={400}
              value={props.wsSelected}
              onChange={props.onWsSelected}
              options={props.workspaces.map((ws) => ({
                value: ws.workspace_id,
                label: workspaceOptionLabel(ws),
                hint: (ws.session_count ?? 0) > 0 ? `${ws.session_count} 个会话` : undefined,
                disabled: ws.exists === false,
              }))}
            />
          </Show>
        </div>
        <label class="inline-field">
          <input type="checkbox" checked={props.ultra} onChange={(e) => props.onUltra(e.currentTarget.checked)} />以
          Ultra 模式创建（使用主会话默认档位）
        </label>
        <Show when={props.error}>
          <p class="inline-alert" role="alert">
            {zhOnly(props.error)}
          </p>
        </Show>
      </Dialog>
    </Show>
  );
}

export function DeleteSessionDialog(props: {
  target: { session_id: string; title: string; lastSeq: string } | null;
  deleting: boolean;
  onClose: () => void;
  onConfirm: () => void;
}) {
  return (
    <Show when={props.target}>
      {(target) => (
        <Dialog
          title="确认删除会话"
          busy={props.deleting}
          onClose={props.onClose}
          footer={
            <>
              <button type="button" class="btn-secondary" disabled={props.deleting} onClick={props.onClose}>
                取消
              </button>
              <button type="button" class="btn-danger" disabled={props.deleting} onClick={props.onConfirm}>
                {props.deleting ? "删除中…" : "永久删除"}
              </button>
            </>
          }
        >
          <p>
            确定要永久删除会话「<strong>{target().title || "未命名会话"}</strong>」吗？
          </p>
          <p class="row-d">
            删除后将彻底清除该会话的事件、消息、检查点、账本、工作集及不再被引用的文件快照，且无法恢复。只想收起它可以改用“归档”。
          </p>
        </Dialog>
      )}
    </Show>
  );
}

export function RenameSessionDialog(props: {
  open: boolean;
  text: string;
  renaming: boolean;
  onText: (v: string) => void;
  onClose: () => void;
  onSubmit: (e: Event) => void;
}) {
  return (
    <Show when={props.open}>
      <Dialog
        title="重命名会话"
        as="form"
        busy={props.renaming}
        onClose={props.onClose}
        onSubmit={props.onSubmit}
        footer={
          <>
            <button type="button" class="btn-secondary" disabled={props.renaming} onClick={props.onClose}>
              取消
            </button>
            <button type="submit" class="btn-primary" disabled={props.renaming || !props.text.trim()}>
              {props.renaming ? "保存中…" : "保存"}
            </button>
          </>
        }
      >
        <label class="field">
          <span>会话标题</span>
          <input type="text" value={props.text} onInput={(e) => props.onText(e.currentTarget.value)} />
        </label>
      </Dialog>
    </Show>
  );
}
