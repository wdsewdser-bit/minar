import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { ApprovalInboxSnapshot } from "../../rpc/wire.ts";
import type { PermissionRule } from "../../types.ts";

export const APPROVAL_INBOX_METHOD = "permission.inbox";

export async function readApprovalInbox(client: Pick<HarnessRpcClient, "call">): Promise<ApprovalInboxSnapshot> {
  const result = await client.call("permission.inbox");
  if (
    !Array.isArray(result?.items) ||
    !Number.isFinite(result.as_of_ms) ||
    typeof result.truncated !== "boolean" ||
    result.items.some(
      (item) =>
        !item?.session_id ||
        typeof item.title !== "string" ||
        !Number.isSafeInteger(item.pending_count) ||
        item.pending_count <= 0 ||
        !Number.isFinite(item.next_expires_at_ms),
    )
  ) {
    throw new Error("待审批列表格式不匹配");
  }
  return result;
}

// A truncated snapshot reports a lower bound; never present it as a global total.
export function approvalBadge(snapshot: ApprovalInboxSnapshot): string {
  const total = snapshot.items.reduce((count, item) => count + item.pending_count, 0);
  if (!total) return "";
  return total > 99 ? "99+" : String(total) + (snapshot.truncated ? "+" : "");
}

export function permissionReplyFeedback(decision: string) {
  return decision === "reject" ? "拒绝已提交" : "批准已提交；若再次出现，请核对新请求 ID 和文件内容";
}

export const POLICY_OPTIONS: Array<[string, string, string]> = [
  ["default", "每次询问", "每个需要权限的操作都弹出审批"],
  ["auto_edits", "自动允许编辑", "文件编辑自动通过，其他操作仍需审批"],
  ["auto_approve", "全部允许", "高风险：所有操作自动通过，不再审批"],
];

export const policyLabel = (id: string | undefined) =>
  POLICY_OPTIONS.find((p) => p[0] === (id ?? "default"))?.[1] ?? id ?? "每次询问";

/** 权限动作的人话名称；没收录的按原名显示 / Plain-language names for permission actions. */
const ACTION_LABELS: Record<string, string> = {
  bash: "运行命令",
  write: "写文件",
  edit: "修改文件",
  apply_patch: "修改文件",
  read: "读取文件",
  browser: "使用浏览器",
  run_code: "运行代码",
  subagent: "派发子代理",
};

export const permissionActionLabel = (action: string) => {
  const name = action.replace(/^h\./, ""); // 脚本里的 h.bash 就是 bash / A script's h.bash is the same tool.
  return (
    ACTION_LABELS[name] ?? (name.startsWith("mcp__") ? `调用 MCP 工具 ${name.split("__").slice(1).join(" · ")}` : name)
  );
};

/** 建议规则的按钮文字和说明；文件夹只写最后一级，全路径在说明里 / Button text and tooltip of a suggested rule. */
export const ruleLabel = (rule: PermissionRule, action: string) => {
  if (rule.command_prefix)
    return {
      text: `总是允许 ${rule.command_prefix}`,
      title: `本会话里，以“${rule.command_prefix}”开头的命令不再询问；和别的命令连写时仍会询问`,
    };
  const folder = rule.directory ?? "";
  return {
    text: `总是允许改 …${folder.match(/[\\/][^\\/]+(?=[\\/]*$)/)?.[0] ?? folder}`,
    title: `本会话里，在 ${folder} 里“${permissionActionLabel(action)}”不再询问`,
  };
};
