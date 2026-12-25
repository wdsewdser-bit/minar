// Splits a stream of text into lines.

/** `onLine` gets every line without its line end and outer spaces. Empty lines are left out. */
export function lineReader(onLine) {
  let rest = "";
  return {
    push(chunk) {
      rest += typeof chunk === "string" ? chunk : Buffer.from(chunk).toString("utf8");
      let end;
      while ((end = rest.indexOf("\n")) >= 0) {
        const line = rest.slice(0, end).trim();
        rest = rest.slice(end + 1);
        if (line) onLine(line);
      }
    },
    /** The stream is over: what is left is a line too. */
    end() {
      const line = rest.trim();
      rest = "";
      if (line) onLine(line);
    },
  };
}
