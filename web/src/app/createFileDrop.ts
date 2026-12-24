import { createSignal, onCleanup, onMount } from "solid-js";

/** Files dragged over the page: tells whether it would take them, and hands over what is dropped. */
export function createFileDrop(deps: { accepts: () => boolean; onFiles: (files: File[]) => void }) {
  const { accepts } = deps;
  const [dragging, setDragging] = createSignal(false);
  let dragDepth = 0;
  const isFiles = (e: DragEvent) => !!e.dataTransfer && Array.from(e.dataTransfer.types).includes("Files");
  const enter = (e: DragEvent) => {
    if (!isFiles(e)) return;
    dragDepth++;
    if (accepts()) setDragging(true);
  };
  const leave = (e: DragEvent) => {
    if (!isFiles(e)) return;
    dragDepth = Math.max(0, dragDepth - 1);
    if (!dragDepth) setDragging(false);
  };
  const over = (e: DragEvent) => {
    if (!isFiles(e)) return;
    e.preventDefault();
    if (e.dataTransfer) e.dataTransfer.dropEffect = accepts() ? "copy" : "none";
  };
  const drop = (e: DragEvent) => {
    dragDepth = 0;
    setDragging(false);
    if (!isFiles(e) || e.defaultPrevented) return;
    e.preventDefault();
    if (accepts()) deps.onFiles(Array.from(e.dataTransfer?.files ?? []));
  };
  onMount(() => {
    window.addEventListener("dragenter", enter);
    window.addEventListener("dragleave", leave);
    window.addEventListener("dragover", over);
    window.addEventListener("drop", drop);
    onCleanup(() => {
      window.removeEventListener("dragenter", enter);
      window.removeEventListener("dragleave", leave);
      window.removeEventListener("dragover", over);
      window.removeEventListener("drop", drop);
    });
  });
  return dragging;
}
