import { readFileSync } from "node:fs";
import vm from "node:vm";

// The files of guest/ in the order in which they run. Together they are the body of one function: they share their
// names, and the script sees only what the last of them puts into its globals.
const GUEST_FILES = [
  "intrinsics",
  "abort",
  "calls",
  "console",
  "tools",
  "timers",
  "bytes",
  "buffer",
  "path",
  "url",
  "text",
  "crypto",
  "clone",
  "store",
  "install",
];

const GUEST = new URL("./guest/", import.meta.url);
const read = (name) => readFileSync(new URL(`${name}.js`, GUEST), "utf8");

/** Prepares a new sandbox: it runs in each before the script does. */
export const SANDBOX_BOOTSTRAP_SCRIPT = new vm.Script(
  `"use strict";\n(function () {\n${GUEST_FILES.map(read).join("\n")}})();\n`,
  { filename: "run_code_bootstrap.mjs" },
);
