const normalizeLines = (text: string) => text.replace(/\r\n/g, "\n");

function unescapeExcerpt(text: string): string {
  // Decode a single JSON escaping layer; a literal backslash before “n” stays literal.
  return normalizeLines(
    text.replace(/\\(?:u([0-9a-fA-F]{4})|(["\\/bfnrt]))/g, (_, hex, escape) =>
      hex ? String.fromCharCode(parseInt(hex, 16)) : JSON.parse('"\\' + escape + '"'),
    ),
  );
}

function recoverToolExcerpt(json: string): string {
  let content: string | undefined;
  // Scan JSON string tokens so an escaped field name inside another value is not a key.
  for (const token of json.matchAll(/"(?:[^"\\]|\\[\s\S])*"?/g)) {
    if (token[0] !== '"numbered_content"' && token[0] !== '"content"') continue;
    const next = json.slice(token.index + token[0].length);
    const value = next.match(/^\s*:\s*"((?:[^"\\]|\\[\s\S])*)/);
    if (!value) continue;
    const body = unescapeExcerpt(value[1]);
    if (token[0] === '"numbered_content"') return body;
    content ??= body;
  }
  return content ?? unescapeExcerpt(json);
}

export function toolDisplayName(name: string): string {
  // These names were persisted before the bridge/catalog agreed on a canonical name.
  const unwrapped = name.replace(/^(?:mcp_harness_|mcp__harness__)(?=mcp__)/, "");
  if (/^mcp__.+?__.+$/.test(unwrapped)) return unwrapped;
  const anode = /^mcp__anode_(.+)$/.exec(unwrapped);
  return anode ? `mcp__anode__${anode[1]}` : unwrapped;
}

/** 活动行最左的两字动作；认不出的工具统一写“工具”，原名放悬停提示 / Two-character verb that leads an activity row. */
export function toolVerb(name: string): string {
  const shown = toolDisplayName(name).toLowerCase();
  if (shown.startsWith("mcp__")) return "工具";
  const base = shown.replace(/^.*[.:/]/, "");
  if (/(^|_)(read|view|cat|open)(_|$)/.test(base)) return "读取";
  if (/(edit|patch|replace)/.test(base)) return "编辑";
  if (/(write|create)/.test(base)) return "写入";
  if (/(grep|glob|search|find)/.test(base) || /^(ls|list)(_|$)/.test(base)) return "搜索";
  if (/(fetch|browser|http|web)/.test(base)) return "联网";
  if (/(bash|shell|exec|run|command|powershell|terminal)/.test(base)) return "运行";
  return "工具";
}

const isMcpTool = (name: string | undefined) => name && toolDisplayName(name).startsWith("mcp__");

function parseJson(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

function formatMcpValue(value: unknown): string {
  const blocks = Array.isArray(value)
    ? value
    : value && typeof value === "object"
      ? (value as Record<string, unknown>).content
      : undefined;
  if (Array.isArray(blocks)) {
    const texts = blocks.flatMap((block) => {
      if (block?.type !== "text" || typeof block.text !== "string" || !block.text.trim()) return [];
      const parsed = parseJson(block.text);
      return [parsed === undefined ? normalizeLines(block.text) : JSON.stringify(parsed, null, 2)];
    });
    if (texts.length) return texts.join("\n\n");
  }
  return JSON.stringify(value, null, 2) ?? String(value);
}

/** 优先使用服务端下发的 display 展示字段，保留行号且不含哈希与转义 / Prefer server-formatted display payload. */
export function formatToolDisplay(display: unknown, name?: string): string | null {
  if (!display || typeof display !== "object" || Array.isArray(display)) return null;
  const d = display as Record<string, unknown>;
  if (typeof d.body !== "string") return null;
  const summary = typeof d.summary === "string" ? d.summary.trim() : "";
  const body = normalizeLines(d.body);
  if (isMcpTool(name)) {
    const parsed = parseJson(body);
    if (parsed !== undefined) return formatMcpValue(parsed);
  }
  if (!summary) return body;
  if (!body) return summary;
  const first =
    body
      .split("\n")
      .map((l) => l.trim())
      .find(Boolean) ?? "";
  if (first === summary) return body;
  return `${summary}\n\n${body}`;
}

/** 工具输出转成可读文本：读文件类只显示带行号的正文，其余 JSON 缩进展示 / Human-readable tool output. */
export function formatToolOutput(raw: unknown, name?: string): string {
  if (isMcpTool(name)) {
    if (typeof raw === "string") {
      const parsed = parseJson(raw);
      return parsed === undefined ? normalizeLines(raw) : formatMcpValue(parsed);
    }
    try {
      return formatMcpValue(raw);
    } catch {
      return String(raw);
    }
  }
  let v: unknown = raw;
  if (typeof raw === "string") {
    const s = raw.trim();
    if (!(s.startsWith("{") || s.startsWith("["))) return normalizeLines(raw);
    try {
      v = JSON.parse(s);
    } catch {
      return recoverToolExcerpt(raw);
    }
  }
  if (v && typeof v === "object" && !Array.isArray(v)) {
    const o = v as Record<string, unknown>;
    const body =
      typeof o.numbered_content === "string" ? o.numbered_content : typeof o.content === "string" ? o.content : null;
    if (body !== null) {
      const path = o.path ?? o.file;
      const a = o.start_line,
        b = o.end_line;
      const head = [
        path ? String(path) : "",
        typeof a === "number" || typeof b === "number" ? `第 ${a ?? 1}–${b ?? "?"} 行` : "",
      ]
        .filter(Boolean)
        .join(" · ");
      const text = normalizeLines(body);
      return head ? `${head}\n\n${text}` : text;
    }
  }
  if (typeof v === "string") return v;
  try {
    return JSON.stringify(v, null, 2);
  } catch {
    return String(v);
  }
}
