export function chatGptAuthorizationUrl(value: unknown): string {
  if (typeof value !== "string") throw new Error("授权地址无效");
  const parsed = new URL(value);
  if (parsed.origin !== "https://auth.openai.com" || parsed.username || parsed.password) throw new Error("授权地址无效");
  return parsed.href;
}
