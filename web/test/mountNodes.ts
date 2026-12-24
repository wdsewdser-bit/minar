import { after } from "node:test";
import type { Plugin } from "vite";
import solid from "vite-plugin-solid";
import { createServer } from "./viteServer.ts";

export type MountedNode = {
  tag: string;
  text?: string;
  props: Record<string, any>;
  children: MountedNode[];
  parent: MountedNode | null;
};

const NODES = `
import { createRenderer } from "solid-js/universal";
const detach = (node) => { if (node.parent) { node.parent.children.splice(node.parent.children.indexOf(node), 1); node.parent = null; } };
export const { render, effect, memo, createComponent, createElement, createTextNode, insertNode, insert, spread, setProp, mergeProps, use } = createRenderer({
  createElement: (tag) => ({ tag, props: {}, children: [], parent: null }),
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

/**
 * Compiles JSX onto plain objects, so a test can mount a real component without a browser and see
 * which nodes an update keeps. Components that need a document (Portal, layout reads) cannot be mounted.
 */
export const mountable = (): Plugin[] => [
  {
    name: "mount-nodes",
    enforce: "pre",
    resolveId: (id) => (id === "virtual:nodes" ? "\0nodes" : undefined),
    load: (id) => (id === "\0nodes" ? NODES : undefined),
  },
  solid({ ssr: false, solid: { generate: "universal", moduleName: "virtual:nodes" } }) as Plugin,
];

/** Loads source files for `mountWith`: Solid's browser build, and components that render onto plain nodes. */
export async function mountServer() {
  const vite = await createServer({
    configFile: false,
    plugins: mountable(),
    resolve: { conditions: ["browser"] },
    ssr: { resolve: { conditions: ["browser"], externalConditions: ["browser"] }, noExternal: ["solid-js"] },
    server: { middlewareMode: true, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
    appType: "custom",
  });
  after(() => vite.close());
  const load = (path: string) => vite.ssrLoadModule(path);
  return { vite, load, nodes: await load("virtual:nodes") };
}

/** Mounts a component with the renderer loaded from "virtual:nodes" by the same server. */
export function mountWith(nodes: any, component: unknown, props: object) {
  const root: MountedNode = { tag: "root", props: {}, children: [], parent: null };
  const dispose: () => void = nodes.render(() => nodes.createComponent(component, props), root);
  return { root, dispose };
}

export const textOf = (node: MountedNode): string => node.text ?? node.children.map(textOf).join("");
export const findAll = (node: MountedNode, match: (node: MountedNode) => boolean): MountedNode[] => [
  ...(match(node) ? [node] : []),
  ...node.children.flatMap((child) => findAll(child, match)),
];
