// User input validation; tool-result contracts are intentionally unchanged.
export function validPrompt(prompt) {
  if (typeof prompt === "string") return prompt.length > 0;
  return (
    Array.isArray(prompt) &&
    prompt.length > 0 &&
    prompt.every((b) =>
      b?.type === "text"
        ? typeof b.text === "string"
        : b?.type === "image" &&
          b.source?.type === "base64" &&
          ["image/png", "image/jpeg", "image/gif", "image/webp"].includes(b.source.media_type) &&
          typeof b.source.data === "string" &&
          b.source.data.length > 0,
    )
  );
}
export function userContent(value) {
  return Array.isArray(value) ? value : String(value);
}
