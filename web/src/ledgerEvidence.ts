import type { LedgerRecord } from "./ledgerView.ts";
import { formatMessageTime } from "./messageTime.ts";

export type EvidenceAddress = { session_id: string; note_id: string; seq: string };
export type ReadEvidence = (address: EvidenceAddress) => Promise<unknown>;

function decimal(value: unknown): string | undefined {
  if (typeof value === "number" && Number.isSafeInteger(value)) value = String(value);
  if (typeof value !== "string" || !/^[1-9][0-9]{0,18}$/.test(value)) return;
  return BigInt(value) <= 9223372036854775807n ? value : undefined;
}

/** record.seq is only the UI sort order; never send it as a citation. */
export function citations(record: LedgerRecord) {
  const primary = decimal(record.evidenceSeq);
  const listed = (record.entry?.evidence ?? []).slice(0, 12).map(decimal);
  const bridge = record.noteId?.startsWith("bridge-ledger-") && record.source === "user_rpc" && listed[0] === primary;
  const refs = primary && !bridge ? [primary] : listed;
  const readable = !!(primary && record.noteId && !record.unverified);
  return [...new Set(refs)].flatMap((seq) => (seq ? [{ seq, readable }] : []));
}

export interface EvidenceView {
  seq: string;
  title: string;
  meta?: string;
  text?: string;
  loading?: boolean;
}

function describe(raw: unknown, seq: string): EvidenceView {
  const invalid = { seq, title: "无法核实这条引用。" };
  if (!raw || typeof raw !== "object") return invalid;
  const value = raw as Record<string, unknown>;
  if (value.seq !== seq) return invalid;
  switch (value.status) {
    case "missing":
      return { seq, title: "找不到原记录。" };
    case "evicted":
      return { seq, title: "已清理原文，无法显示。" };
    case "unsupported":
      return { seq, title: "这条记录没有可安全显示的内容。" };
    case "available":
      break;
    default:
      return invalid;
  }
  if (typeof value.at_ms !== "number" || !Number.isFinite(new Date(value.at_ms).getTime())) return invalid;
  const meta = [formatMessageTime(value.at_ms)];
  if (value.archived === true) meta.push("已折叠或回退");
  if (value.kind === "tool") {
    const state =
      value.state === "completed"
        ? "已完成"
        : value.state === "failed"
          ? "失败"
          : value.state === "cancelled"
            ? "已取消"
            : undefined;
    if (!state || typeof value.tool_name !== "string" || !/^[a-zA-Z0-9_.:-]{1,128}$/.test(value.tool_name))
      return invalid;
    if (value.archived == null) meta.push("归档状态未知");
    if (value.mutated === true) meta.push("记录有改动或后台任务");
    meta.push("仅显示回执，不含参数和输出");
    return { seq, title: "工具回执 · " + value.tool_name + " · " + state, meta: meta.join(" · ") };
  }
  if (
    (value.kind !== "user" && value.kind !== "assistant") ||
    typeof value.text !== "string" ||
    !value.text.trim() ||
    value.text.length > 2400 ||
    typeof value.archived !== "boolean"
  )
    return invalid;
  const source = decimal(value.display_seq);
  if (value.kind === "user" && source && source !== seq) meta.push("原始输入 #" + source);
  if (value.truncated === true) meta.push("仅显示开头");
  return { seq, title: value.kind === "user" ? "用户消息" : "助手回复", text: value.text, meta: meta.join(" · ") };
}

/** One explicit read per click. Closing, changing notes or switching sessions
 * invalidates a slow response; never cache or display raw transport errors. */
export function evidenceViewer(show: (view?: EvidenceView) => void) {
  let generation = 0;
  return {
    close() {
      generation++;
      show();
    },
    async open(read: ReadEvidence, address: EvidenceAddress) {
      const ticket = ++generation;
      const seq = address.seq;
      show({ seq, title: "正在读取…", loading: true });
      try {
        const raw = await read(address);
        if (ticket === generation) show(describe(raw, seq));
      } catch {
        if (ticket === generation) show({ seq, title: "读取失败，请检查连接和读取权限。" });
      }
    },
  };
}
