import { t } from "../../i18n/translate.ts";
import { formatTime } from "../../lib/format/time.ts";
import type { EvidenceAddress } from "../../rpc/wire.ts";
import type { LedgerRecord } from "./ledgerView.ts";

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
  const invalid = { seq, title: t("This reference could not be checked.") };
  if (!raw || typeof raw !== "object") return invalid;
  const value = raw as Record<string, unknown>;
  if (value.seq !== seq) return invalid;
  switch (value.status) {
    case "missing":
      return { seq, title: t("The original entry was not found.") };
    case "evicted":
      return { seq, title: t("The original text has been cleaned up and cannot be shown.") };
    case "unsupported":
      return { seq, title: t("This entry has nothing that can be shown safely.") };
    case "available":
      break;
    default:
      return invalid;
  }
  if (typeof value.at_ms !== "number" || !Number.isFinite(new Date(value.at_ms).getTime())) return invalid;
  const meta = [formatTime(value.at_ms)];
  if (value.archived === true) meta.push(t("Folded or taken back"));
  if (value.kind === "tool") {
    const state =
      value.state === "completed"
        ? t("Done")
        : value.state === "failed"
          ? t("Failed")
          : value.state === "cancelled"
            ? t("Cancelled")
            : undefined;
    if (!state || typeof value.tool_name !== "string" || !/^[a-zA-Z0-9_.:-]{1,128}$/.test(value.tool_name))
      return invalid;
    if (value.archived == null) meta.push(t("not known whether it is archived"));
    if (value.mutated === true) meta.push(t("it changed something or started a background job"));
    meta.push(t("only the receipt, without arguments and output"));
    return {
      seq,
      title: t("Tool receipt · {name} · {state}", { name: value.tool_name, state }),
      meta: meta.join(" · "),
    };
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
  if (value.kind === "user" && source && source !== seq) meta.push(t("original input #{seq}", { seq: source }));
  if (value.truncated === true) meta.push(t("only the start is shown"));
  return {
    seq,
    title: value.kind === "user" ? t("Message of the user") : t("Reply of the assistant"),
    text: value.text,
    meta: meta.join(" · "),
  };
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
      show({ seq, title: t("Reading…"), loading: true });
      try {
        const raw = await read(address);
        if (ticket === generation) show(describe(raw, seq));
      } catch {
        if (ticket === generation)
          show({ seq, title: t("It could not be read. Check the connection and the right to read.") });
      }
    },
  };
}
