/** 消息时间按浏览器时区显示：当天只到分钟，跨天带日期 / Browser time zone; date only when not today. */
export function formatMessageTime(ms: number, now: number = Date.now()): string {
  const at = new Date(ms),
    today = new Date(now);
  const time = at.toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
  if (at.toDateString() === today.toDateString()) return time;
  const year = at.getFullYear() === today.getFullYear() ? "" : at.getFullYear() + "年";
  return year + (at.getMonth() + 1) + "月" + at.getDate() + "日 " + time;
}
