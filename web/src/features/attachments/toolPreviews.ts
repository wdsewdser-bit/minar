export interface ToolPreview {
  url: string;
  width: number;
  height: number;
  path?: string;
}
export function toolPreviews(value: unknown): ToolPreview[] {
  if (!Array.isArray(value)) return [];
  return value.filter(
    (v): v is ToolPreview =>
      !!v &&
      typeof v === "object" &&
      typeof v.url === "string" &&
      /^\/api\/sessions\/[^/]+\/attachments\/att_tool_[a-f0-9]{64}$/.test(v.url) &&
      typeof v.width === "number" &&
      typeof v.height === "number",
  );
}
