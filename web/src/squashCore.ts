/** rewind_squash 生成的系统摘要消息识别 / Detect system summaries produced by rewind_squash. */
export interface SquashInfo {
  from: string;
  through: string;
  steps: number | undefined;
}

const HEAD = /^已完成微事务 \[#(\d+)~#(\d+)\]/;

export function squashInfo(msg: { role?: string; message_id?: string; text?: string }): SquashInfo | undefined {
  if (msg.role !== "system") return undefined;
  const m = HEAD.exec(msg.text ?? "");
  if (!m && !msg.message_id?.startsWith("squash_")) return undefined;
  const byId = /^squash_(\d+)_(\d+)$/.exec(msg.message_id ?? "");
  const src = m ?? byId;
  if (!src) return { from: "?", through: "?", steps: undefined };
  const from = src[1],
    through = src[2];
  const span = Number(through) - Number(from) + 1;
  return { from, through, steps: Number.isSafeInteger(span) && span > 0 ? span : undefined };
}

export function squashLabel(info: SquashInfo): string {
  const steps = info.steps === undefined ? "" : ` ${info.steps} 步操作`;
  return `已折叠 #${info.from}~#${info.through} 的${steps || "操作"}`;
}
