import { createSignal, For, Show } from "solid-js";
import { Portal } from "solid-js/web";
import "./tool-images.css";
import { type ToolPreview, toolPreviews } from "./toolImageCore.ts";
export function ToolImages(props: { images: unknown }) {
  const [selected, setSelected] = createSignal<ToolPreview | null>(null);
  return (
    <>
      <div class="tool-image-thumbs">
        <For each={toolPreviews(props.images)}>
          {(image) => (
            <button
              type="button"
              class="tool-image-thumb"
              aria-label={"放大截图 " + image.width + "×" + image.height}
              onClick={() => setSelected(image)}
            >
              <img src={image.url} alt="工具截图" loading="lazy" />
              <span>
                {image.width}×{image.height}
              </span>
            </button>
          )}
        </For>
      </div>
      <Show when={selected()}>
        {(image) => (
          <Portal>
            <div
              class="tool-image-backdrop"
              role="dialog"
              aria-modal="true"
              aria-label="截图预览"
              onClick={() => setSelected(null)}
              onKeyDown={(e) => {
                if (e.key === "Escape") setSelected(null);
              }}
              tabindex="-1"
            >
              <div class="tool-image-view" onClick={(e) => e.stopPropagation()}>
                <button type="button" autofocus aria-label="关闭截图预览" onClick={() => setSelected(null)}>
                  关闭
                </button>
                <a href={image().url} target="_blank" rel="noopener noreferrer">
                  原图
                </a>
                <img src={image().url} alt={"截图 " + image().width + "×" + image().height} />
              </div>
            </div>
          </Portal>
        )}
      </Show>
    </>
  );
}
