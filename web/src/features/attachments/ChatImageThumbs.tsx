import { createEffect, createSignal, For, onCleanup, Show } from "solid-js";
import { Portal } from "solid-js/web";
import { t } from "../../i18n/translate.ts";
import { openChatLightbox } from "./ChatLightbox.tsx";
import { galleryPos, sessionImages, setOwners } from "./gallery.ts";
import { toolPreviews } from "./toolPreviews.ts";

let seq = 0;

const baseName = (p: unknown) => (typeof p === "string" ? (p.split(/[\\/]/).pop() ?? "") : "");

/** Summary-row thumbnails: hover preview, click opens lightbox. */
export function ChatImageThumbs(props: { name: () => string; images: unknown; grid?: boolean }) {
  const id = String(++seq);
  const previews = () => toolPreviews(props.images);
  const keyOf = (i: number) => id + "#" + i;
  const [hover, setHover] = createSignal<{ key: string; x: number; y: number } | null>(null);
  createEffect(() => {
    const items = previews().map((p, i) => ({ key: keyOf(i), preview: p, name: baseName(p.path) || props.name() }));
    // Most cards have no image; registering them would make every event walk all cards.
    setOwners((o) => {
      const rest = o.filter((x) => x.id !== id);
      if (items.length === 0) return rest.length === o.length ? o : rest;
      return [...rest, { id, items }].sort((a, b) => Number(a.id) - Number(b.id));
    });
  });
  // Re-rendered thumbs never get mouseleave and scrolling does not fire it; close on any pointer move off a thumb
  // or scroll.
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
              aria-label={t("Enlarge {name}, {place} of {total}", {
                name: baseName(p.path) || props.name(),
                place: i() + 1,
                total: previews().length,
              })}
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
                // Preview only on keyboard focus: focus that comes back after a click or the lightbox must not
                // leave a preview open.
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
                      {t("{name} · {place} of {total}", {
                        name: it().name,
                        place: galleryPos(it().key),
                        total: sessionImages().length,
                      })}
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
