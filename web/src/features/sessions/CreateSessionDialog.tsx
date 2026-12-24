import { Show } from "solid-js";
import { Choices } from "../../components/Choices.tsx";
import { Dialog } from "../../components/Dialog.tsx";
import { Select } from "../../components/Select.tsx";
import { zhOnly } from "../../lib/text.ts";
import { workspaceOptionLabel } from "../../state/selectors.ts";
import type { WorkspaceInfo } from "../../types.ts";
import type { createNewSession } from "./createNewSession.ts";

export function CreateSessionDialog(props: {
  newSession: ReturnType<typeof createNewSession>;
  workspaces: WorkspaceInfo[];
}) {
  const form = props.newSession;
  return (
    <Show when={form.dialogOpen()}>
      <Dialog
        title="新建会话"
        as="form"
        busy={form.creating()}
        onClose={form.closeDialog}
        onSubmit={(e) => void form.submit(e)}
        footer={
          <>
            <button type="button" class="btn-secondary" disabled={form.creating()} onClick={form.closeDialog}>
              取消
            </button>
            <button type="submit" class="btn-primary" disabled={form.creating()}>
              {form.creating() ? "创建中…" : "确认创建"}
            </button>
          </>
        }
      >
        <label class="field">
          <span>会话标题（可选）</span>
          <input
            type="text"
            placeholder="留空将使用默认标题"
            value={form.title()}
            onInput={(e) => form.setTitle(e.currentTarget.value)}
          />
        </label>
        <div class="field">
          <span>工作目录</span>
          <Choices
            label="工作目录选择方式"
            class="segmented"
            options={["existing", "custom"]}
            value={form.workspaceMode()}
            onChange={(mode) => {
              form.setWorkspaceMode(mode);
              form.clearError();
            }}
          >
            {(mode) => (mode === "existing" ? "已有工作区" : "手动输入路径")}
          </Choices>
          <Show
            when={form.workspaceMode() === "existing"}
            fallback={
              <>
                <input
                  type="text"
                  aria-label="手动输入工作目录路径"
                  placeholder="例如 D:\Projects\my-repo"
                  value={form.workspacePath()}
                  onInput={(e) => form.setWorkspacePath(e.currentTarget.value)}
                />
                <span class="row-d">提交后由服务端校验该目录是否存在</span>
              </>
            }
          >
            <Select
              ariaLabel="选择已有工作区"
              class="full"
              width={400}
              value={form.workspaceId()}
              onChange={form.setWorkspaceId}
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
          <input type="checkbox" checked={form.ultra()} onChange={(e) => form.setUltra(e.currentTarget.checked)} />以
          Ultra 模式创建（使用主会话默认档位）
        </label>
        <Show when={form.error()}>
          <p class="inline-alert" role="alert">
            {zhOnly(form.error())}
          </p>
        </Show>
      </Dialog>
    </Show>
  );
}
