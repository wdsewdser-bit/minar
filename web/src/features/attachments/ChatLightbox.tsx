import { createEffect, createMemo, onCleanup, Show } from "solid-js";
import { render } from "solid-js/web";
import { Backdrop } from "../../components/Backdrop.tsx";
import { registerModal } from "../../lib/modalStack.ts";
import { closeLightbox, galleryPos, opened, openedItem, sessionImages, setOpened, stepLightbox } from "./gallery.ts";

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
