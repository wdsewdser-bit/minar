// How the model sees the results of tools. One that a script prints or returns as it is becomes plain text. In another
// value it stays JSON, without the parts of a result of h.read or h.bash that the rest of it says as well, as in
// crates/tools/src/model_view.rs. A value that the script changed no longer repeats itself and stays whole.

/** Whether `numbered_content` holds the same lines as `content`. */
function repeatsContent({ content, numbered_content: numbered, start_line: start, end_line: end }) {
  if (typeof content !== "string" || content === "") return false;
  const lines = content.split("\n");
  const last = lines.pop();
  const texts = lines.map((line) => line.replace(/\r$/, ""));
  if (last !== "") texts.push(last);
  return texts.length === end - start + 1 && numbered === texts.map((text, i) => `${start + i}: ${text}`).join("\n");
}

function combineStreams(stdout, stderr) {
  const out = stdout.replace(/[\r\n]+$/, "");
  const err = stderr.replace(/[\r\n]+$/, "");
  if (err.length === 0) return out;
  if (out.length === 0) return err;
  return out + "\n" + err;
}

const BASH_FLAGS = [
  "compressed",
  "timed_out",
  "cancelled",
  "stdout_truncated",
  "stderr_truncated",
  "stdout_lossy",
  "stderr_lossy",
  "cleanup_incomplete",
];

/** Whether `output` is both streams in full, followed by the warnings. */
function outputIsComplete(raw) {
  const combined = combineStreams(raw.stdout, raw.stderr);
  const warnings = raw.warnings === undefined ? [] : raw.warnings;
  if (combined === "" || !Array.isArray(warnings)) return false;
  return raw.output === combined + warnings.map((text) => `\n[warning: ${text}]`).join("");
}

function omittedBashKeys(raw) {
  const { stdout, stderr, output } = raw;
  if (typeof stdout !== "string" || typeof stderr !== "string" || typeof output !== "string") return [];
  const omit = ["output_ref", "output_meta_ref", ...BASH_FLAGS.filter((flag) => raw[flag] === false)];
  if (raw.status !== "succeeded") {
    // The output of a failed command is an extract of its streams.
    if (stdout !== "" || stderr !== "") omit.push("output");
  } else if (outputIsComplete(raw)) {
    omit.push("stdout", "stderr");
  }
  return omit.filter((key) => Object.hasOwn(raw, key));
}

/** The text without line numbers, the symbols a second time, and the long form of the revision. */
function omittedReadKeys(raw) {
  const omit = repeatsContent(raw) ? ["content"] : [];
  const symbols = Array.isArray(raw.outline) ? raw.outline.map(({ line, text }) => `${line}: ${text}`) : [];
  if (symbols.length > 0 && symbols.join("\n") === raw.numbered_content) omit.push("outline");
  if (raw.rev_short && typeof raw.blake3 === "string" && raw.blake3.startsWith(raw.rev_short)) omit.push("blake3");
  return omit;
}

export function omittedKeys(toolName, raw) {
  try {
    if (toolName === "read" || toolName === "h.read") return omittedReadKeys(raw);
    if (toolName === "bash" || toolName === "h.bash") return omittedBashKeys(raw);
  } catch {
    // No object, or a getter of the script threw.
  }
  return [];
}

export function projectToolResult(toolName, raw) {
  const omit = omittedKeys(toolName, raw);
  if (omit.length === 0) return raw;
  return Object.fromEntries(
    Object.keys(raw)
      .filter((key) => !omit.includes(key))
      .map((key) => [key, raw[key]]),
  );
}

/** So much of a line that a search has found, and of all of its lines, is shown. */
const LINE_CHARS = 200;
const LIST_CHARS = 8_000;
/** A failed command shows this much whole, and of more only what the gateway has picked: the lines around its errors. */
const FAILED_CHARS = 4_096;

const counted = (n, one, many) => `${n} ${n === 1 ? one : many}`;

/** The fields that the text says nothing about, so that none of what a script has added gets lost. */
function otherFields(raw, said) {
  const left = Object.keys(raw).filter((key) => !said.includes(key) && raw[key] !== false);
  return left.length === 0 ? [] : [JSON.stringify(Object.fromEntries(left.map((key) => [key, raw[key]])))];
}

const READ_SAID = ["path", "rev_short", "blake3", "bytes", "total_lines", "start_line", "end_line", "numbered_content"];

function readText(raw) {
  const { path, rev_short: rev, start_line: start, end_line: end, total_lines: total } = raw;
  const { content, numbered_content: numbered, outline, output_truncated: isCut, hint } = raw;
  // An image has no lines.
  if (typeof numbered !== "string") return null;
  const said = [...READ_SAID, "output_truncated", "hint", "outline"];
  if (content === "" || isCut === true || repeatsContent(raw)) said.push("content");
  const place = content === "" && outline?.length > 0 ? `symbols of ${total} lines` : `${start}-${end}/${total}`;
  return [
    `${path} ${total === 0 ? "is empty" : place} rev ${rev}`,
    ...(numbered === "" ? [] : [numbered]),
    ...(isCut === true ? [`[${hint}]`] : []),
    ...otherFields(raw, said),
  ].join("\n");
}

function shortLine(text) {
  const line = text.trimEnd();
  return line.length <= LINE_CHARS ? line : `${line.slice(0, LINE_CHARS).toWellFormed()}…`;
}

/** The lines of one file that a search has found, each once, with the lines around them. */
function foundLines(matches) {
  const lines = new Map();
  for (const { before = [], after = [] } of matches) {
    for (const { line, text } of [...before, ...after]) lines.set(line, `${line}- ${shortLine(text)}`);
  }
  const hasContext = lines.size > 0;
  for (const { line, text } of matches) lines.set(line, `${line}: ${shortLine(text)}`);
  const shown = [];
  let last;
  for (const line of [...lines.keys()].sort((a, b) => a - b)) {
    if (hasContext && last !== undefined && line > last + 1) shown.push("--");
    shown.push(lines.get(line));
    last = line;
  }
  return shown;
}

function searchText(raw) {
  const { matches, truncated, skipped = [] } = raw;
  const files = Map.groupBy(matches, ({ path }) => path);
  const shown = [];
  let room = LIST_CHARS;
  let left = matches.length;
  for (const [path, found] of files) {
    const text = [path, ...foundLines(found)].join("\n");
    // The first file is cut rather than left out.
    if (text.length > room && shown.length > 0) break;
    shown.push(text.length > room ? text.slice(0, text.lastIndexOf("\n", room)) : text);
    if (text.length > room) {
      shown.push(`[${path} has more, use a narrower pattern]`);
      left -= found.length;
      break;
    }
    room -= text.length;
    left -= found.length;
  }
  if (matches.length === 0) shown.push("[no matches]");
  if (left > 0) shown.push(`[${counted(left, "more match", "more matches")} in other files not shown]`);
  if (truncated) shown.push(`[the search stopped after ${matches.length} matches]`);
  if (skipped.length > 0) {
    const some = skipped.slice(0, 3).map(({ path, reason }) => `${path} (${reason})`);
    shown.push(
      `[${counted(skipped.length, "file", "files")} skipped: ${some.join(", ")}${skipped.length > 3 ? ", …" : ""}]`,
    );
  }
  return [...shown, ...otherFields(raw, ["matches", "returned_count", "truncated", "skipped"])].join("\n");
}

function filesText(raw) {
  const { files, truncated } = raw;
  const shown = [];
  let room = LIST_CHARS;
  for (const path of files) {
    room -= path.length + 1;
    if (room < 0) break;
    shown.push(path);
  }
  const left = files.length - shown.length;
  if (files.length === 0) shown.push("[no files]");
  if (left > 0) shown.push(`[${counted(left, "more file", "more files")} not shown]`);
  if (truncated) shown.push(`[the search stopped after ${files.length} files]`);
  return [...shown, ...otherFields(raw, ["files", "returned_count", "truncated"])].join("\n");
}

const COMMAND_SAID = ["status", "exit_code", "stdout", "stderr", "output", "warnings", "job_id", "duration_ms"];
const COMMAND_SILENT = ["output_ref", "output_meta_ref", "evidence_handle", "evidence_hint", "file_changes"];

/** `whole` is the result of h.bash, of which h.sh returns a part. */
function commandText(raw, whole) {
  const { status, exit_code: code, stdout, stderr, warnings = [] } = raw;
  const streams = combineStreams(stdout, stderr);
  const isDone = status === "succeeded" && (code ?? 0) === 0;
  const isUnchanged = stdout === whole.stdout && stderr === whole.stderr;
  // What the gateway has made of the streams: shorter where they are long, with the way to the rest.
  const isPicked =
    isUnchanged && (isDone ? whole.compressed || outputIsComplete(whole) : streams.length > FAILED_CHARS);
  const shown = isDone ? [] : [`[${status}${code === null || code === undefined ? "" : `, exit ${code}`}]`];
  if (isPicked) {
    shown.push(whole.output.trimEnd());
    if (!isDone && whole.evidence_hint) shown.push(`[${whole.evidence_hint}]`);
  } else {
    if (streams !== "") shown.push(streams);
    shown.push(...warnings.map((text) => `[warning: ${text}]`));
  }
  if (shown.length === 0) shown.push("[no output]");
  const said = [...COMMAND_SAID, ...COMMAND_SILENT, "compressed", "timed_out", "cancelled"];
  return [...shown, ...otherFields(raw, said)].join("\n");
}

const TEXTS = {
  "h.read": readText,
  "h.grep": searchText,
  "h.glob": filesText,
  "h.bash": commandText,
  "h.sh": commandText,
};

/**
 * What a script that prints or returns this value as it is shows of it: the text of a tool result, or of a list of
 * nothing else. Null for every other value. `views` knows the results.
 */
export function resultText(views, value) {
  try {
    const texts = [];
    for (const item of Array.isArray(value) ? value : [value]) {
      // h.read_many returns a list, and may be one of several calls.
      for (const result of Array.isArray(item) ? item : [item]) {
        const view = views.get(result);
        const text = view && typeof result.toJSON !== "function" ? TEXTS[view.tool]?.(result, view.whole) : null;
        if (typeof text !== "string") return null;
        texts.push(text);
      }
    }
    return texts.length === 0 ? null : texts.join("\n\n");
  } catch {
    // The script has made something else of the result.
    return null;
  }
}
