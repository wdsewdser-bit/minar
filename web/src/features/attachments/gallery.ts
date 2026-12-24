import { createSignal } from "solid-js";
import type { ToolPreview } from "./toolPreviews.ts";

/** 聊天内图片预览开关（来自 enable_chat_image_preview，默认开）/ Chat image preview switch, synced from features. */
export const [chatImagePreviewOn, setChatImagePreviewOn] = createSignal(true);

type GalleryItem = { key: string; preview: ToolPreview; name: string };

type Owner = { id: string; items: GalleryItem[] };

export const [owners, setOwners] = createSignal<Owner[]>([]);

/** 会话范围内的全部工具图片，按卡片挂载顺序 / All tool images in the session, in card mount order. */
export function sessionImages(): GalleryItem[] {
  return owners().flatMap((o) => o.items);
}

export const galleryPos = (key: string) => sessionImages().findIndex((x) => x.key === key) + 1;

// 新事件会让工具卡重新挂载、卡片 id 随之改变，所以灯箱同时记住内容寻址的图片地址 /
// New events can remount tool cards and change their ids, so the lightbox also remembers the content-addressed URL.
export const [opened, setOpened] = createSignal<GalleryItem | null>(null);

export function openedItem(): GalleryItem | undefined {
  const cur = opened();
  if (!cur) return undefined;
  const list = sessionImages();
  // 卡片被折叠或卸载时仍显示打开时的那张，只有用户能关闭 / Only the user closes it, even if the card unmounts.
  return (
    list.find((x) => x.key === cur.key && x.preview.url === cur.preview.url) ??
    list.find((x) => x.preview.url === cur.preview.url) ??
    cur
  );
}

export function stepLightbox(delta: number) {
  const list = sessionImages();
  const cur = openedItem();
  const i = list.findIndex((x) => x.key === cur?.key);
  if (list.length === 0) return;
  setOpened(list[(Math.max(i, 0) + delta + list.length) % list.length]);
}

export function closeLightbox() {
  setOpened(null);
}
