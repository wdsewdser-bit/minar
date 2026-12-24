import { Show } from "solid-js";
import { Choices } from "../../components/Choices.tsx";
import { Dialog } from "../../components/Dialog.tsx";
import { Select } from "../../components/Select.tsx";
import { zhOnly } from "../../lib/text.ts";
import { workspaceOptionLabel } from "../../state/selectors.ts";
import type { WorkspaceInfo } from "../../types.ts";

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
          <Choices
            label="工作目录选择方式"
            class="segmented"
            options={["existing", "custom"]}
            value={props.wsMode}
            onChange={(mode) => {
              props.onWsMode(mode);
              props.onClearError();
            }}
          >
            {(mode) => (mode === "existing" ? "已有工作区" : "手动输入路径")}
          </Choices>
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
