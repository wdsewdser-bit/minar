import { createEffect, createMemo, createSignal, For, onCleanup, Show } from "solid-js";
import { Portal, render } from "solid-js/web";
import { Backdrop } from "../../components/Backdrop.tsx";
import { registerModal } from "../../lib/modalStack.ts";
import { type ToolPreview, toolPreviews } from "./toolPreviews.ts";
import "./chat-image-preview.css";

/** 聊天内图片预览开关（来自 enable_chat_image_preview，默认开）/ Chat image preview switch, synced from features. */
export const [chatImagePreviewOn, setChatImagePreviewOn] = createSignal(true);

type GalleryItem = { key: string; preview: ToolPreview; name: string };
type Owner = { id: string; items: GalleryItem[] };
const [owners, setOwners] = createSignal<Owner[]>([]);
let seq = 0;

/** 会话范围内的全部工具图片，按卡片挂载顺序 / All tool images in the session, in card mount order. */
export function sessionImages(): GalleryItem[] {
  return owners().flatMap((o) => o.items);
}
const galleryPos = (key: string) => sessionImages().findIndex((x) => x.key === key) + 1;

// 新事件会让工具卡重新挂载、卡片 id 随之改变，所以灯箱同时记住内容寻址的图片地址 /
// New events can remount tool cards and change their ids, so the lightbox also remembers the content-addressed URL.
const [opened, setOpened] = createSignal<GalleryItem | null>(null);
function openedItem(): GalleryItem | undefined {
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
let lightboxHost: HTMLElement | null = null;
export function openChatLightbox(key: string) {
  const item = sessionImages().find((x) => x.key === key);
  if (!item) return;
  setOpened(item);
  if (!lightboxHost) {
    lightboxHost = document.createElement("div");
    document.body.appendChild(lightboxHost);
    render(() => <ChatLightbox />, lightboxHost);
  }
}
function stepLightbox(delta: number) {
  const list = sessionImages();
  const cur = openedItem();
  const i = list.findIndex((x) => x.key === cur?.key);
  if (list.length === 0) return;
  setOpened(list[(Math.max(i, 0) + delta + list.length) % list.length]);
}
function closeLightbox() {
  setOpened(null);
}

const baseName = (p: unknown) => (typeof p === "string" ? (p.split(/[\\/]/).pop() ?? "") : "");

/** 工具卡摘要行右侧的缩略图；悬停预览，点击开灯箱 / Summary-row thumbnails: hover preview, click opens lightbox. */
export function ChatImageThumbs(props: { name: () => string; images: unknown; grid?: boolean }) {
  const id = String(++seq);
  const previews = () => toolPreviews(props.images);
  const keyOf = (i: number) => id + "#" + i;
  const [hover, setHover] = createSignal<{ key: string; x: number; y: number } | null>(null);
  createEffect(() => {
    const items = previews().map((p, i) => ({ key: keyOf(i), preview: p, name: baseName(p.path) || props.name() }));
    // 多数工具卡没有图片，不登记，免得每来一条事件就把所有卡片走一遍 / Most cards have no image; registering them would make every event walk all cards.
    setOwners((o) => {
      const rest = o.filter((x) => x.id !== id);
      if (items.length === 0) return rest.length === o.length ? o : rest;
      return [...rest, { id, items }].sort((a, b) => Number(a.id) - Number(b.id));
    });
  });
  // 流式渲染可能替换缩略图按钮，旧按钮收不到 mouseleave；滚动也不会触发它。
  // 预览显示期间改用全局指针/滚动判定，指针不在缩略图上就关闭 /
  // Re-rendered thumbs never get mouseleave and scrolling does not fire it; close on any pointer move off a thumb or scroll.
  createEffect(() => {
    if (!hover()) return;
    const onMove = (e: PointerEvent) => {
      const t = e.target as Element | null;
      if (!t?.closest?.(".chat-img-thumb")) setHover(null);
    };
    const onScroll = () => setHover(null);
    document.addEventListener("pointermove", onMove, true);
    window.addEventListener("scroll", onScroll, true);
    window.addEventListener("blur", onScroll);
    onCleanup(() => {
      document.removeEventListener("pointermove", onMove, true);
      window.removeEventListener("scroll", onScroll, true);
      window.removeEventListener("blur", onScroll);
    });
  });
  onCleanup(() => {
    setHover(null);
    setOwners((o) => o.filter((x) => x.id !== id));
  });
  const stopAll = (e: Event) => {
    e.preventDefault();
    e.stopPropagation();
  };
  return (
    <Show when={previews().length > 0}>
      <span class={props.grid ? "chat-img-strip chat-img-grid" : "chat-img-strip"}>
        <For each={previews()}>
          {(p, i) => (
            <button
              type="button"
              class="chat-img-thumb"
              aria-label={
                "放大预览 " +
                (baseName(p.path) || props.name()) +
                "，第 " +
                (i() + 1) +
                " 项，共 " +
                previews().length +
                " 项"
              }
              onClick={(e) => {
                stopAll(e);
                openChatLightbox(keyOf(i()));
              }}
              onMouseEnter={(e) => {
                const r = e.currentTarget.getBoundingClientRect();
                setHover({ key: keyOf(i()), x: r.left, y: r.bottom + 6 });
              }}
              onMouseLeave={() => setHover(null)}
              onFocus={(e) => {
                // 只有键盘焦点才预览；点击或灯箱关闭后归还的焦点不应留下浮层 / Keyboard focus only.
                if (!e.currentTarget.matches(":focus-visible")) return;
                const r = e.currentTarget.getBoundingClientRect();
                setHover({ key: keyOf(i()), x: r.left, y: r.bottom + 6 });
              }}
              onBlur={() => setHover(null)}
            >
              <img src={p.url} alt="" loading="lazy" />
            </button>
          )}
        </For>
        <Show when={hover()}>
          {(h) => (
            <Show when={sessionImages().find((x) => x.key === h().key)}>
              {(it) => (
                <Portal>
                  <div
                    class="chat-img-hover"
                    role="tooltip"
                    style={{
                      left: Math.max(8, Math.min(h().x, window.innerWidth - 340)) + "px",
                      top: Math.max(8, Math.min(h().y, window.innerHeight - 280)) + "px",
                    }}
                  >
                    <img src={it().preview.url} alt="" />
                    <span>
                      {it().name + " · 第 " + galleryPos(it().key) + " 项，共 " + sessionImages().length + " 项"}
                    </span>
                  </div>
                </Portal>
              )}
            </Show>
          )}
        </Show>
      </span>
    </Show>
  );
}

function ChatLightbox() {
  let root: HTMLDivElement | undefined;
  const visible = createMemo(() => !!openedItem());
  createEffect(() => {
    if (!visible()) return;
    const modal = registerModal({ root: () => root, close: closeLightbox, initial: 'button[aria-label="关闭"]' });
    onCleanup(modal.dispose);
  });
  const onKey = (e: KeyboardEvent) => {
    if (!opened()) return;
    if (e.key === "ArrowLeft") {
      e.preventDefault();
      stepLightbox(-1);
    } else if (e.key === "ArrowRight") {
      e.preventDefault();
      stepLightbox(1);
    }
  };
  return (
    <Show when={openedItem()}>
      {(it) => (
        <div
          ref={root}
          class="chat-lightbox"
          tabindex={-1}
          role="dialog"
          aria-modal="true"
          aria-label="会话图片预览"
          onKeyDown={onKey}
        >
          <Backdrop onClose={closeLightbox} />
          <div class="chat-lightbox-body">
            <img src={it().preview.url} alt="" />
            <div class="chat-lightbox-bar">
              <button type="button" aria-label="上一张" onClick={() => stepLightbox(-1)}>
                &lsaquo;
              </button>
              <span>{it().name + " · 第 " + galleryPos(it().key) + " 项，共 " + sessionImages().length + " 项"}</span>
              <button type="button" aria-label="下一张" onClick={() => stepLightbox(1)}>
                &rsaquo;
              </button>
              <a href={it().preview.url} target="_blank" rel="noopener noreferrer">
                原图
              </a>
              <button type="button" aria-label="关闭" onClick={closeLightbox}>
                &times;
              </button>
            </div>
          </div>
        </div>
      )}
    </Show>
  );
}
