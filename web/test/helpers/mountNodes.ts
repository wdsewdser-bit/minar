import type { TestContext } from "node:test";
import type { Plugin } from "vite";
import solid from "vite-plugin-solid";
import { reactiveServer } from "./viteServer.ts";

export type MountedNode = {
  tag: string;
  text?: string;
  props: Record<string, any>;
  children: MountedNode[];
  parent: MountedNode | null;
};

/** Nodes have no layout: every box is empty and sits in the top left corner. */
const NODES = `
import { createRenderer } from "solid-js/universal";
const box = { left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0 };
const detach = (node) => { if (node.parent) { node.parent.children.splice(node.parent.children.indexOf(node), 1); node.parent = null; } };
export const { render, effect, memo, createComponent, createElement, createTextNode, insertNode, insert, spread, setProp, mergeProps, use } = createRenderer({
  createElement: (tag) => ({ tag, props: {}, children: [], parent: null, getBoundingClientRect: () => box, contains: () => false, querySelector: () => null, focus() {}, addEventListener() {}, removeEventListener() {} }),
  createTextNode: (text) => ({ tag: "", text: String(text), props: {}, children: [], parent: null }),
  replaceText: (node, text) => { node.text = text; },
  isTextNode: (node) => node.text !== undefined,
  setProperty: (node, name, value) => { node.props[name] = value; },
  insertNode: (parent, node, anchor) => { detach(node); parent.children.splice(anchor ? parent.children.indexOf(anchor) : parent.children.length, 0, node); node.parent = parent; },
  removeNode: (_parent, node) => detach(node),
  getParentNode: (node) => node.parent,
  getFirstChild: (node) => node.children[0],
  getNextSibling: (node) => node.parent?.children[node.parent.children.indexOf(node) + 1],
});
`;

/** Stands in for solid-js/web: a layer appears next to the element that opened it. */
const WEB = `
export { render } from "virtual:nodes";
export const isServer = false;
export const Portal = (props) => props.children;
`;

/**
 * Compiles JSX onto plain objects, so a test can mount a real component without a browser and see
 * which nodes an update keeps. Components that listen to the page or open a layer also need `stubPage`.
 */
export const mountable = (): Plugin[] => [
  {
    name: "mount-nodes",
    enforce: "pre",
    resolveId: (id) => ({ "virtual:nodes": "\0nodes", "solid-js/web": "\0web" })[id],
    load: (id) => ({ "\0nodes": NODES, "\0web": WEB })[id],
  },
  solid({ ssr: false, solid: { generate: "universal", moduleName: "virtual:nodes" } }) as Plugin,
];

/** Loads source files for `mountWith`: Solid's browser build, and components that render onto plain nodes. */
export async function mountServer() {
  const { vite, load } = await reactiveServer(mountable());
  const solid = await load("solid-js");
  /** Runs in a reactive root and always disposes it, so a failed assertion cannot leave timers behind. */
  const inRoot = (run: () => Promise<void>) =>
    solid.createRoot(async (dispose: () => void) => {
      try {
        await run();
      } finally {
        dispose();
      }
    });
  return { vite, load, solid, inRoot, nodes: await load("virtual:nodes") };
}

const mounted = new Set<() => void>();

/** A visible page for the length of a test: a document and a window that take listeners. */
export function stubPage(t: Pick<TestContext, "after">, windowFields: object = {}) {
  const page = {
    document: Object.assign(new EventTarget(), { hidden: false }),
    window: Object.assign(new EventTarget(), { innerWidth: 1440, innerHeight: 900, ...windowFields }),
  };
  Object.assign(globalThis, page);
  t.after(() => {
    // Hooks run in the order they were added: take down what still listens to the page before the page goes.
    for (const dispose of mounted) dispose();
    for (const name of Object.keys(page)) Reflect.deleteProperty(globalThis, name);
  });
  return page;
}

/** Mounts a component with the renderer loaded from "virtual:nodes" by the same server. */
export function mountWith(nodes: any, component: unknown, props: object) {
  const root: MountedNode = { tag: "root", props: {}, children: [], parent: null };
  const unmount: () => void = nodes.render(() => nodes.createComponent(component, props), root);
  const dispose = () => {
    mounted.delete(dispose);
    unmount();
  };
  mounted.add(dispose);
  return { root, dispose };
}

export const textOf = (node: MountedNode): string => node.text ?? node.children.map(textOf).join("");
export const findAll = (node: MountedNode, match: (node: MountedNode) => boolean): MountedNode[] => [
  ...(match(node) ? [node] : []),
  ...node.children.flatMap((child) => findAll(child, match)),
];
/** The control with this label. A button that opens a list adds what it shows: "label: value". */
export const labelled = (root: MountedNode, label: string) =>
  findAll(root, (node) => `${node.props["aria-label"]}: `.startsWith(`${label}: `))[0];
export const button = (root: MountedNode, text: string) =>
  findAll(root, (node) => node.tag === "button" && textOf(node).trim() === text)[0];
export const click = (node: MountedNode) => node.props.onClick({ stopPropagation() {}, preventDefault() {} });
/** What a user types into a field; the field holds the whole text. */
export const type = (field: MountedNode, value: string) => field.props.onInput({ currentTarget: { value } });
