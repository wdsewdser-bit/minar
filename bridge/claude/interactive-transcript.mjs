import fs from "node:fs";
import path from "node:path";
import { INTERACTIVE_LOGIN, ptyError } from "./interactive-env.mjs";
import { stopTextHash } from "./interactive-hook.mjs";
import { LogTail } from "./log-tail.mjs";

const EMPTY_STOP_TEXT = stopTextHash("");
const TERMINAL_REASONS = new Set(["end_turn", "stop_sequence", "max_tokens", "refusal"]);

function inside(root, candidate) {
  const relative = path.relative(root, candidate);
  return relative && relative !== ".." && !relative.startsWith(".." + path.sep) && !path.isAbsolute(relative);
}

/** Only a real file of this session below `root` is a transcript to read. */
export function checkTranscript(root, file, sid) {
  if (
    typeof file !== "string" ||
    !path.isAbsolute(file) ||
    path.basename(file).toLowerCase() !== sid.toLowerCase() + ".jsonl" ||
    !inside(root, file)
  ) {
    throw ptyError("PTY_TRANSCRIPT_UNSAFE", "CLI reported a transcript outside the isolated profile");
  }
  // New transcripts may not exist at SessionStart. Do not traverse links or junctions.
  for (let p = file; p === root || inside(root, p); p = path.dirname(p)) {
    if (fs.lstatSync(p, { throwIfNoEntry: false })?.isSymbolicLink())
      throw ptyError("PTY_TRANSCRIPT_UNSAFE", "CLI transcript paths must not be links");
  }
  return file;
}

function assistantFrame(row, sid) {
  if (row.type !== "assistant" || row.isSidechain || !row.message || row.message.role !== "assistant") return null;
  if (row.isApiErrorMessage || row.message.model === "<synthetic>" || row.error) {
    const kind = typeof row.error === "string" ? row.error : "";
    if (/rate_limit|usage_limit/.test(kind))
      throw ptyError("PTY_RATE_LIMIT", "Claude CLI recorded a quota or API rate-limit error");
    if (/auth/.test(kind))
      throw ptyError("PTY_LOGIN_REQUIRED", "Interactive Claude CLI login required: " + INTERACTIVE_LOGIN);
    throw ptyError("PTY_API_FAILED", "Claude CLI recorded an API error in the transcript");
  }
  const msg = row.message;
  if (!Array.isArray(msg.content) || typeof msg.id !== "string") return null;
  if (
    msg.content.some(
      (b) => b?.type === "server_tool_use" || (b?.type === "tool_use" && !String(b.name).startsWith("mcp__")),
    )
  )
    throw ptyError("PTY_UNEXPECTED_TOOL", "Interactive Claude CLI reported a non-Harness tool; turn terminated");
  const content = msg.content.filter((b) => ["text", "thinking", "redacted_thinking", "tool_use"].includes(b?.type));
  return content.length || (msg.content.length === 0 && TERMINAL_REASONS.has(msg.stop_reason))
    ? {
        type: "assistant",
        uuid: row.uuid,
        session_id: sid,
        message: {
          id: msg.id,
          role: "assistant",
          model: msg.model,
          content,
          stop_reason: msg.stop_reason,
          usage: msg.usage,
        },
      }
    : null;
}

function toolResultFrame(row, sid) {
  const content = row.message?.content;
  if (
    row.type !== "user" ||
    row.isSidechain ||
    !Array.isArray(content) ||
    !content.some((b) => b?.type === "tool_result")
  )
    return null;
  return { type: "user", uuid: row.uuid, session_id: sid, message: { role: "user", content } };
}

/** The CLI writes a row per block of an answer, each with the usage so far. */
function mergedUsage(earlier, later) {
  return {
    ...earlier,
    ...later,
    cache_creation: { ...earlier.cache_creation, ...later.cache_creation },
    output_tokens_details: { ...earlier.output_tokens_details, ...later.output_tokens_details },
  };
}

function combinedUsage(usageById) {
  if (![...usageById.values()].some(Boolean)) return undefined;
  const result = { input_tokens: 0, output_tokens: 0, cache_creation_input_tokens: 0, cache_read_input_tokens: 0 };
  const known = (n) => Number.isSafeInteger(n) && n >= 0;
  let thinkingTotal = 0;
  let thinkingKnown = true;
  for (const u of usageById.values()) {
    if (!u) {
      thinkingKnown = false;
      continue;
    }
    for (const key of ["input_tokens", "output_tokens", "cache_read_input_tokens"]) {
      if (known(u[key])) result[key] += u[key];
    }
    let cacheCreation = 0;
    for (const key of ["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"]) {
      const count = u.cache_creation?.[key];
      if (!known(count)) continue;
      result.cache_creation ??= {};
      result.cache_creation[key] = (result.cache_creation[key] ?? 0) + count;
      cacheCreation += count;
    }
    result.cache_creation_input_tokens += known(u.cache_creation_input_tokens)
      ? u.cache_creation_input_tokens
      : cacheCreation;
    const thinking = u.output_tokens_details?.thinking_tokens;
    if (known(thinking)) thinkingTotal += thinking;
    else thinkingKnown = false;
  }
  if (thinkingKnown) result.output_tokens_details = { thinking_tokens: thinkingTotal };
  return result;
}

/** What the CLI writes to its transcript during one turn, as messages like those of the SDK. */
export class TurnTranscript {
  /** When the last row came. */
  activeAt = 0;
  #root;
  #file;
  #sid;
  #model;
  #log;
  /** The last answer of the model. */
  #last;
  /** A tool has ended, and the model has not answered since. */
  #awaitingReply = false;
  /** What the safeguards saw in the last answer, when they stopped it. */
  #refusedFor;
  #openTools = new Set();
  #usageById = new Map();
  #finalText = "";

  /** What the file already holds belongs to earlier turns. */
  constructor(root, file, sid, model) {
    this.#root = root;
    this.#file = checkTranscript(root, file, sid);
    this.#sid = sid;
    this.#model = model;
    this.#log = new LogTail(file, fs.statSync(file, { throwIfNoEntry: false })?.size ?? 0);
  }

  get toolRuns() {
    return this.#openTools.size > 0;
  }

  *newMessages() {
    checkTranscript(this.#root, this.#file, this.#sid);
    for (const row of this.#log.rows()) {
      if (!row || (row.sessionId && row.sessionId !== this.#sid)) continue;
      this.activeAt = Date.now();
      const toolResult = toolResultFrame(row, this.#sid);
      if (toolResult) {
        this.#endTools(toolResult.message.content);
        yield toolResult;
        continue;
      }
      const answer = assistantFrame(row, this.#sid);
      if (!answer) continue;
      if (!this.#last) yield { type: "system", subtype: "init", session_id: this.#sid, model: this.#model };
      this.#addAnswer(answer.message);
      this.#refusedFor = row.message.stop_details?.category;
      yield answer;
    }
  }

  #endTools(content) {
    for (const block of content) if (block.type === "tool_result") this.#openTools.delete(block.tool_use_id);
    this.#finalText = "";
    this.#awaitingReply = true;
  }

  #addAnswer({ id, content, stop_reason, usage }) {
    const text = content
      .filter(({ type }) => type === "text")
      .map((block) => block.text)
      .join("");
    const tools = content.filter(({ type }) => type === "tool_use");
    const earlier = !this.#awaitingReply && this.#last?.id === id ? this.#last : undefined;
    this.#last = {
      id,
      stopReason: stop_reason ?? earlier?.stopReason,
      text: (earlier?.text ?? "") + text,
      toolUse: tools.length > 0 || Boolean(earlier?.toolUse),
    };
    this.#awaitingReply = false;
    for (const tool of tools) this.#openTools.add(tool.id);
    const earlierUsage = this.#usageById.get(id);
    if (!earlierUsage) this.#usageById.set(id, usage);
    else if (usage) this.#usageById.set(id, mergedUsage(earlierUsage, usage));
    this.#finalText += text;
  }

  /**
   * Stop can precede the transcript flush. Match its final text against complete JSONL records, or use an explicit
   * terminal marker when the hook didn't provide text.
   */
  isComplete(textHash) {
    if (!this.#last || this.toolRuns || this.#log.endsWithinLine) return false;
    const { text, stopReason, toolUse } = this.#last;
    if (textHash && textHash !== EMPTY_STOP_TEXT) return !this.#awaitingReply && stopTextHash(text) === textHash;
    if (this.#awaitingReply) return toolUse && (textHash === EMPTY_STOP_TEXT || stopReason === "tool_use");
    return TERMINAL_REASONS.has(stopReason) && (textHash === undefined || !text);
  }

  result() {
    return {
      type: "result",
      subtype: "success",
      is_error: false,
      session_id: this.#sid,
      result: this.#finalText,
      usage: combinedUsage(this.#usageById),
    };
  }

  /** The end of a turn whose answer the safeguards stopped. The host knows a block by these words, and tries again. */
  refusal() {
    const details = this.#refusedFor ? ` Details: [${this.#refusedFor}]` : "";
    return { ...this.result(), is_error: true, result: "API Error: the safeguards flagged this message." + details };
  }
}
