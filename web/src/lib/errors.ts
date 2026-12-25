import { serverText } from "../i18n/serverText.ts";
import { t } from "../i18n/translate.ts";

/** What an error says, as it came. */
export const rawError = (err: unknown): string => (err instanceof Error ? err.message : String(err));

/** What an error says, in the language of the page. */
export const errorText = (err: unknown): string => serverText(rawError(err));

/** The page says this before it sends, and the server when it refuses. */
export const ARCHIVED_SEND_HINT = t("This session is archived. Take it out of the archive before you send");

/** Sentences of the server that say what happened themselves, though they hold a word of the rules below. */
const OWN_SENTENCE =
  /^\(?(?:The (?:main provider|connection|warm-up|call|session|start|last turn)|An earlier revert|A restart of the server|Interrupted by) |is not valid or has expired|密钥无效或过期|主供应商.*备用/;

/** Says in one line what went wrong and what to do about it. The full text belongs into a closed fold next to it. */
export const explainError = (err: unknown): string => explain(rawError(err));

function explain(raw: string): string {
  // PTY_* errors carry text that says what to do; they are no network timeouts.
  const pty = raw.match(/\[(PTY_[A-Z_]+)\]\s*([\s\S]*)/);
  if (pty) {
    if (pty[1] === "PTY_WORKSPACE_UNTRUSTED") {
      const dir = pty[2].split("Directory: ")[1]?.trim();
      return t(
        'The interactive CLI does not trust this directory yet{dir}. Open PowerShell there, run $env:CLAUDE_CONFIG_DIR = Join-Path $env:USERPROFILE ".harness/claude-cli"; claude, confirm yourself that you trust it, then try again',
        { dir: dir ? t(" ({dir})", { dir }) : "" },
      );
    }
    return t("Interactive Claude CLI: {error}", { error: serverText(pty[2].trim()) || pty[1] });
  }
  if (/^(?:error|unknown error|failed|backend request failed|internal_error)$/i.test(raw.trim()))
    return t("The server gave no reason. Look at the tool calls of this turn first, then check the provider.");
  if (/^TURN_PERSIST_SKIPPED/.test(raw))
    return t("This turn was not saved in the database. The model forgets it when the server restarts");
  if (/capability unsupported: provider:/i.test(raw))
    return t("This model cannot be reached right now. Check the provider again or choose another model");
  if (/NOTHING_TO_REVERT/.test(raw)) return t("There is nothing to go back to");
  if (/NOTHING_TO_UNDO/.test(raw)) return t("There is nothing to undo (after a new message it is no longer possible)");
  if (/reasoning_extraction|safeguards flagged/i.test(raw))
    return t(
      "The model refused to go on (safety rules). This is no network error. You can ask in other words in a new session",
    );
  if (/AGY_TIMEOUT/.test(raw)) return t("AGY did not answer in time and the turn failed. You can try again");
  if (/FILE_REVERT_EXEC_REQUIRED|session\.revert.*FORBIDDEN/.test(raw))
    return t(
      "This device may not restore files (right “exec”). Sign in on the computer itself, with the administrator link or the master key, then go back. A normal pairing code does not give this right",
    );
  if (/FORBIDDEN/.test(raw))
    return t("This device has no right to do this. Sign in as administrator on the computer itself");
  if (/WORKSPACE_PATH_INVALID/.test(raw))
    return t("The working directory does not exist or is not a folder. Check the path, then try again");
  if (/SESSION_ARCHIVED/.test(raw)) return ARCHIVED_SEND_HINT;
  if (/SESSION_BUSY|\bBUSY\b/.test(raw))
    return t("The session is still running. Stop it, wait until it has ended, then try again");
  if (/REVISION_CONFLICT/.test(raw))
    return t("The session has just changed. Wait a moment, then try again. Do not send the message twice");
  if (OWN_SENTENCE.test(raw)) return serverText(raw);
  if (/REWIND_RECOVERED|Squash.*prefix|Squash.*上下文/.test(raw))
    return t("The earlier context is restored in a new session of the backend. You can go on");
  if (/key missing|missing key|auth required|401|缺密钥|未登录/i.test(raw))
    return t(
      "The backend is not logged in or has no key. Open “Providers and accounts”, check it again and follow the steps",
    );
  if (/UNSAFE_REWIND|WHITELIST/.test(raw))
    return t("This point cannot be used to go back. Choose another one or start a new session");
  if (/CAPABILITY_UNSUPPORTED|METHOD_NOT_FOUND/.test(raw))
    return t("This is not available right now. Check the provider again and look at the settings");
  if (/\b(?:overloaded_error|HTTP\s+529)\b/i.test(raw)) return t("The provider is overloaded. Try again in a moment");
  if (/\binsufficient[ _-]quota\b/i.test(raw))
    return t(
      "The balance at the provider is used up, or its billing limit is reached. Check the account there, then try again",
    );
  if (
    /\b(?:usage[ _-]limit|out of usage credits|quota[ _-]exceeded|resource_exhausted|rate[ _-]limit(?:ed)?(?:_error)?|too many requests|429)\b|hit your[^\r\n]*?\bhour limit\b/i.test(
      raw,
    )
  ) {
    const reset = raw
      .match(/\bresets?\s+(?:at\s+|on\s+|in\s+)?[^·;\r\n"}]+/i)?.[0]
      .trim()
      .replace(/[,.]$/, "");
    return t(
      "The quota of the provider is used up, or it limits the requests. Try again when the quota is back{reset}",
      { reset: reset ? ": " + reset : "" },
    );
  }
  if (/WebSocket|connect|transport|timeout|网络/i.test(raw))
    return t("The connection was lost or took too long. Check the network and the provider, then try again");
  if (/中断|cancel|interrupt|user_stop/i.test(raw)) return t("Interrupted");
  const first = serverText(
    raw
      .split(/\r?\n/)
      .find((l) => l.trim())
      ?.trim() ?? "",
  );
  if (!first) return t("The backend gave no details. Check the provider, then try again if needed");
  return first.length > 200 ? first.slice(0, 200) + "…" : first;
}
