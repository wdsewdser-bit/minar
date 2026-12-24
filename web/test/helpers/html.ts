import type { JSX } from "solid-js";
import { renderToString } from "solid-js/web";

/** The HTML of a component without the marks that Solid leaves in it for the browser. */
export const htmlOf = (view: () => unknown): string =>
  renderToString(view as () => JSX.Element).replace(/<!--[\s\S]*?-->| data-hk="[^"]*"/g, "");

/** What a reader sees of it. */
export const visibleText = (html: string): string =>
  html
    .replace(/<!--[\s\S]*?-->/g, "")
    .replace(/<[^>]+>/g, " ")
    .replace(/\s+/g, " ");
