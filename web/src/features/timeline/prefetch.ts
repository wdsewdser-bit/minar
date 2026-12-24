/** 预取公共原因码的中文说明；未知码兜底“已跳过”，不向用户显示原始码 / Chinese labels for prefetch reason codes. */
export const PREFETCH_REASON_LABELS: Record<string, string> = {
  main_not_dearer: "主模型不比子代理贵，预取不省钱",
  non_positive_net: "预计省不下钱",
  positive_net: "预计能省钱",
  unknown_price: "缺少价格数据",
  locating: "正在本地定位",
  investigating: "正在只读调查",
  precise_local: "本地精确定位完成",
  ranked_local: "排名定位完成",
  subagent_disabled: "未启用预取子代理",
  no_evidence: "未注入预取证据",
  agent_finished: "只读调查完成",
  timeout: "预取超时，继续主对话",
  fallback: "已回退到主对话",
  net_negative_auto_off: "净收益为负，已自动关闭决策 API",
  explicit_skip: "本回合已跳过预取",
  disabled: "预取未启用",
  no_source_workset: "没有可定位的源码文件",
  classifier_failed: "预取判断失败",
  slice_generation_failed: "定位坐标生成失败",
  source_read_failed: "源码读取失败",
  slice_rejected: "定位结果未通过校验",
  vision_failed: "图片信息提取失败",
  vision_unsupported: "当前预取模型不支持图片",
  not_needed: "不需要预取",
  evidence_ready: "预取证据已就绪",
};

/**
 * 只用服务端给的中文说明或已知码；原始 reason 文本和未知码一律显示“已跳过” /
 * Prefer the server label, then a known code; raw reasons and unknown codes fall back to “已跳过”.
 */
export function prefetchReasonLabel(data: Record<string, unknown> | undefined): string | null {
  if (!data) return null;
  if (typeof data.reason_label === "string" && data.reason_label.trim() && /[一-鿿]/.test(data.reason_label))
    return data.reason_label;
  const code =
    typeof data.reason_code === "string" ? data.reason_code : typeof data.reason === "string" ? data.reason : "";
  if (!code) return null;
  return PREFETCH_REASON_LABELS[code] ?? "已跳过";
}
