import { createSignal } from "solid-js";
import type { ToolPreview } from "./toolPreviews.ts";

/** Chat image preview switch, synced from features. */
export const [chatImagePreviewOn, setChatImagePreviewOn] = createSignal(true);

type GalleryItem = { key: string; preview: ToolPreview; name: string };

type Owner = { id: string; items: GalleryItem[] };

export const [owners, setOwners] = createSignal<Owner[]>([]);

/** All tool images in the session, in card mount order. */
export function sessionImages(): GalleryItem[] {
  return owners().flatMap((o) => o.items);
}

export const galleryPos = (key: string) => sessionImages().findIndex((x) => x.key === key) + 1;

// New events can remount tool cards and change their ids, so the lightbox also remembers the content-addressed
// URL.
export const [opened, setOpened] = createSignal<GalleryItem | null>(null);

export function openedItem(): GalleryItem | undefined {
  const cur = opened();
  if (!cur) return undefined;
  const list = sessionImages();
  // Only the user closes it, even if the card unmounts.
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
