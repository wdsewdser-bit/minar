import { t } from "../../i18n/translate.ts";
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
    throw new Error(t("The list of approvals has an unknown format"));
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
  return decision === "reject"
    ? t("Your rejection was sent")
    : t("Your approval was sent. If the request comes again, check its new ID and the content of the file");
}

export const POLICY_OPTIONS: Array<[string, string, string]> = [
  ["default", t("Ask every time"), t("Every action that needs a permission asks for your approval")],
  ["auto_edits", t("Allow edits"), t("Edits of files are allowed, everything else still asks")],
  ["auto_approve", t("Allow everything"), t("High risk: every action is allowed without asking")],
];

export const policyLabel = (id: string | undefined) =>
  POLICY_OPTIONS.find((p) => p[0] === (id ?? "default"))?.[1] ?? id ?? t("Ask every time");

/** Plain-language names for permission actions. */
const ACTION_LABELS: Record<string, string> = {
  bash: t("Run a command"),
  write: t("Write a file"),
  edit: t("Change a file"),
  apply_patch: t("Change a file"),
  read: t("Read a file"),
  browser: t("Use the browser"),
  run_code: t("Run code"),
  subagent: t("Start a subagent"),
};

export const permissionActionLabel = (action: string) => {
  const name = action.replace(/^h\./, ""); // h.bash in a script is the bash tool.
  return (
    ACTION_LABELS[name] ??
    (name.startsWith("mcp__") ? t("Call the MCP tool {name}", { name: name.split("__").slice(1).join(" · ") }) : name)
  );
};

/** Text and tooltip of a suggested rule: the button names only the last folder, the tooltip the full path. */
export const ruleLabel = (rule: PermissionRule, action: string) => {
  if (rule.command_prefix)
    return {
      text: t("Always allow {command}", { command: rule.command_prefix }),
      title: t(
        "In this session, commands that start with “{command}” are not asked about again. Combined with another command they still are",
        { command: rule.command_prefix },
      ),
    };
  const folder = rule.directory ?? "";
  return {
    text: t("Always allow changes in …{folder}", { folder: folder.match(/[\\/][^\\/]+(?=[\\/]*$)/)?.[0] ?? folder }),
    title: t("In this session, “{action}” in {folder} is not asked about again", {
      folder,
      action: permissionActionLabel(action),
    }),
  };
};
