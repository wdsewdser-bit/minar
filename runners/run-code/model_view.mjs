// Which parts of a result of h.read or h.bash the model does not need, as in crates/tools/src/model_view.rs: only what the
// rest of the value says as well. A value that the script changed no longer repeats itself and stays whole.

function isPlainObject(v) {
  return v !== null && typeof v === "object" && !Array.isArray(v);
}

function isNonNegSafeInt(v) {
  return typeof v === "number" && Number.isInteger(v) && v >= 0 && v <= Number.MAX_SAFE_INTEGER;
}

export function readBodyMatches(raw) {
  const content = raw.content;
  const numbered = raw.numbered_content;
  const start = raw.start_line;
  const end = raw.end_line;
  if (typeof content !== "string" || typeof numbered !== "string") {
    return false;
  }
  if (
    !isNonNegSafeInt(start) ||
    !isNonNegSafeInt(end) ||
    content.length === 0 ||
    numbered.length === 0 ||
    start === 0 ||
    end < start
  ) {
    return false;
  }
  const count = end - start + 1;
  const numberedLines = numbered.split("\n");
  let seen = 0;
  let pos = 0;
  while (pos < content.length) {
    const nlIdx = content.indexOf("\n", pos);
    let line;
    if (nlIdx === -1) {
      line = content.slice(pos);
      pos = content.length;
    } else {
      line = content.slice(pos, nlIdx);
      if (line.endsWith("\r")) {
        line = line.slice(0, -1);
      }
      pos = nlIdx + 1;
    }
    if (seen >= numberedLines.length) {
      return false;
    }
    const nlLine = numberedLines[seen];
    const sepIdx = nlLine.indexOf(": ");
    if (sepIdx === -1) {
      return false;
    }
    const number = nlLine.slice(0, sepIdx);
    const body = nlLine.slice(sepIdx + 2);
    if (number !== String(start + seen) || body !== line) {
      return false;
    }
    seen += 1;
  }
  return seen === count && seen === numberedLines.length;
}

export function combineStreams(stdout, stderr) {
  const out = stdout.replace(/[\r\n]+$/, "");
  const err = stderr.replace(/[\r\n]+$/, "");
  if (out.length === 0 && err.length === 0) return "";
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
  const omit = readBodyMatches(raw) ? ["content"] : [];
  const symbols = Array.isArray(raw.outline) ? raw.outline.map(({ line, text }) => `${line}: ${text}`) : [];
  if (symbols.length > 0 && symbols.join("\n") === raw.numbered_content) omit.push("outline");
  if (raw.rev_short && typeof raw.blake3 === "string" && raw.blake3.startsWith(raw.rev_short)) omit.push("blake3");
  return omit;
}

export function omittedKeys(toolName, raw) {
  try {
    if (!isPlainObject(raw)) return [];
    if (toolName === "read" || toolName === "h.read") return omittedReadKeys(raw);
    if (toolName === "bash" || toolName === "h.bash") return omittedBashKeys(raw);
  } catch {
    // A getter of the script threw.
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
