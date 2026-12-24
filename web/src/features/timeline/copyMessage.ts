/**
 * 复制一条消息。正文只加载了预览时先取全文；取到了但写剪贴板失败（等回包后浏览器不再认这次点击）
 * 就请用户再点一次，那时全文已在本地，复制是同步的。
 * Copy a message. A deferred body is loaded first; if the clipboard then refuses (the click is no
 * longer a user gesture after the round trip) ask for one more click, which copies synchronously.
 */
export async function copyMessageText(input: {
  deferred: () => boolean;
  text: () => string;
  loadFull: () => Promise<unknown> | void;
  write: (text: string) => Promise<boolean>;
}): Promise<string> {
  if (!input.deferred())
    return (await input.write(input.text())) ? "已复制到剪贴板" : "复制失败：浏览器未授予剪贴板权限";
  try {
    await input.loadFull();
  } catch {
    /* 按仍未加载处理 / Treated as still deferred below. */
  }
  if (input.deferred()) return "复制失败：完整正文没有读到，请稍后重试";
  return (await input.write(input.text())) ? "已复制完整正文到剪贴板" : "完整正文已加载，请再点一次“复制”";
}
