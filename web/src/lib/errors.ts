import { zhOnly } from "./text.ts";

/** What an error says, as it came. */
export const errorText = (err: unknown): string => (err instanceof Error ? err.message : String(err));

/** The page says this before it sends, and the server when it refuses. */
export const ARCHIVED_SEND_HINT = "会话已归档，请先取消归档再发送";

/** Says in one line what went wrong and what to do about it. The full text belongs into a closed fold next to it. */
export const explainError = (err: unknown): string => zhOnly(explain(errorText(err)));

function explain(raw: string): string {
  // PTY_* errors carry text that says what to do; they are no network timeouts.
  const pty = raw.match(/\[(PTY_[A-Z_]+)\]\s*([\s\S]*)/);
  if (pty) {
    if (pty[1] === "PTY_WORKSPACE_UNTRUSTED") {
      const dir = pty[2].split("Directory: ")[1]?.trim();
      return `交互式 CLI 尚未信任此目录${dir ? `（${dir}）` : ""}。请在该目录打开 PowerShell，运行 $env:CLAUDE_CONFIG_DIR = Join-Path $env:USERPROFILE ".harness/claude-cli"; claude，亲自确认信任后重试`;
    }
    return `交互式 Claude CLI：${pty[2].trim() || pty[1]}`;
  }
  if (/^(?:error|unknown error|failed|backend request failed|internal_error)$/i.test(raw.trim()))
    return "服务端未提供具体原因，请检查供应商状态并先核对工具执行记录。";
  if (/^TURN_PERSIST_SKIPPED/.test(raw)) return "这一轮没存进数据库，只留在当前进程里；服务重启后模型会忘记这一轮";
  if (/capability unsupported: provider:/i.test(raw)) return "此模型通道当前不可用，请重新检测供应商或选择其他模型";
  if (/NOTHING_TO_REVERT/.test(raw)) return "没有可回退的内容";
  if (/NOTHING_TO_UNDO/.test(raw)) return "没有可撤销的回退（发出新消息后不能再撤销）";
  if (/reasoning_extraction|safeguards flagged/i.test(raw))
    return "所选模型拒绝了后续请求（安全策略），不是发送或网络超时；可在新会话重述请求";
  if (/AGY_TIMEOUT/.test(raw)) return "AGY 响应超时，回合已失败，可以重试";
  if (/^AGY 回合已提交/.test(raw)) return raw;
  if (/FILE_REVERT_EXEC_REQUIRED|session\.revert.*FORBIDDEN/.test(raw))
    return "当前设备没有文件恢复（exec）权限。请在电脑本机通过管理员登录链接或主密钥登录后再回退文件；普通配对码不授予此权限";
  if (/FORBIDDEN/.test(raw)) return "当前设备没有执行此操作所需的权限，请使用有相应权限的电脑本机管理员登录";
  if (/WORKSPACE_PATH_INVALID/.test(raw)) return "工作目录不存在或不是有效文件夹，请检查路径后重试";
  if (/SESSION_ARCHIVED/.test(raw)) return ARCHIVED_SEND_HINT;
  if (/SESSION_BUSY|\bBUSY\b/.test(raw)) return "会话仍在运行或收尾，请先停止并等待完成后重试";
  if (/REVISION_CONFLICT/.test(raw)) return "会话刚有更新，请等待同步后重试；不要重复发送";
  if (/密钥无效或过期/.test(raw)) return raw;
  if (/主供应商.*备用/.test(raw)) return raw;
  if (/REWIND_RECOVERED|Squash.*prefix|Squash.*上下文/.test(raw))
    return "回退上下文已恢复，已新开后端会话，可以继续对话";
  if (/key missing|missing key|auth required|401|缺密钥|未登录/i.test(raw))
    return "后端尚未登录或缺少密钥，请到供应商 / 账户重新检测并按指引配置";
  if (/UNSAFE_REWIND|WHITELIST/.test(raw)) return "无法使用这个回退点，请选择其他检查点或新建会话";
  if (/CAPABILITY_UNSUPPORTED|METHOD_NOT_FOUND/.test(raw)) return "此操作暂不可用，请重新检测供应商并检查设置";
  if (/\b(?:overloaded_error|HTTP\s+529)\b/i.test(raw)) return "供应商暂时过载，请稍后重试";
  if (/\binsufficient[ _-]quota\b/i.test(raw))
    return "供应商余额不足或达到计费上限，请检查供应商账户的余额和计费设置后重试";
  if (
    /\b(?:usage[ _-]limit|out of usage credits|quota[ _-]exceeded|resource_exhausted|rate[ _-]limit(?:ed)?(?:_error)?|too many requests|429)\b|hit your[^\r\n]*?\bhour limit\b/i.test(
      raw,
    )
  ) {
    const reset = raw
      .match(/\bresets?\s+(?:at\s+|on\s+|in\s+)?[^·;\r\n"}]+/i)?.[0]
      .trim()
      .replace(/[,.]$/, "");
    return "供应商额度已用尽或达到请求限流，请等待额度恢复后重试" + (reset ? ": " + reset : "");
  }
  if (/WebSocket|connect|transport|timeout|网络/i.test(raw)) return "连接中断或超时，请检查网络和供应商状态后重试";
  if (/中断|cancel|interrupt|user_stop/i.test(raw)) return "已中断";
  const first =
    raw
      .split(/\r?\n/)
      .find((l) => l.trim())
      ?.trim() ?? "";
  if (!first) return "后端提示：请检查供应商状态；必要时重试";
  return first.length > 200 ? first.slice(0, 200) + "…" : first;
}
