// Collects the licences of everything that is inside the program or the web interface, for all systems.
//
//   node scripts/release/licenses.mjs THIRD-PARTY-LICENSES.txt
//
// Needs the installed packages of web. Fails when a package has a licence that is not in the list below.

import { execFileSync } from "node:child_process";
import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { isMain } from "../../bridge/is-main.mjs";

/** Licences that ask for nothing more than this notice. A new one is a decision, not a matter of adding a line. */
const ALLOWED = new Set([
  "Apache-2.0",
  "BSD-3-Clause",
  "CDLA-Permissive-2.0",
  "ISC",
  "MIT",
  "OFL-1.1",
  "Unicode-3.0",
  "Zlib",
]);

/** Whether an SPDX expression can be met with the allowed licences. Old packages write "/" instead of OR. */
export function isAllowed(expression) {
  const tokens = expression.replaceAll("/", " OR ").match(/\(|\)|[^\s()]+/g) ?? [];
  const either = () => {
    let result = both();
    while (tokens[0] === "OR") {
      tokens.shift();
      result = both() || result;
    }
    return result;
  };
  const both = () => {
    let result = one();
    while (tokens[0] === "AND") {
      tokens.shift();
      result = one() && result;
    }
    return result;
  };
  const one = () => {
    const token = tokens.shift();
    if (token === "(") {
      const result = either();
      tokens.shift();
      return result;
    }
    return ALLOWED.has(tokens[0] === "WITH" ? [token, ...tokens.splice(0, 2)].join(" ") : token);
  };
  const result = either();
  return result && tokens.length === 0;
}

/** The crates that end up in the program: normal dependencies, not those of tests and build scripts. */
export function shippedCrates(metadata) {
  const nodes = new Map(metadata.resolve.nodes.map((node) => [node.id, node]));
  const packages = new Map(metadata.packages.map((item) => [item.id, item]));
  const found = new Set();
  const visit = (id) => {
    if (found.has(id)) return;
    found.add(id);
    for (const dep of nodes.get(id).deps) if (dep.dep_kinds.some((kind) => kind.kind === null)) visit(dep.pkg);
  };
  visit(metadata.packages.find((item) => item.name === "harness-cli").id);
  return [...found]
    .map((id) => packages.get(id))
    .filter((item) => item.source)
    .map(({ name, version, license, repository, manifest_path }) => {
      return { name, version, license, source: repository, dir: dirname(manifest_path) };
    });
}

/** The packages that are built into the web interface. */
function webPackages(root) {
  const names = Object.keys(JSON.parse(readFileSync(join(root, "web/package.json"), "utf8")).dependencies);
  return names.map((name) => {
    const dir = join(root, "web/node_modules", name);
    const { version, license, homepage } = JSON.parse(readFileSync(join(dir, "package.json"), "utf8"));
    return { name, version, license, source: homepage, dir };
  });
}

/** The characters of the pictures that Minar draws. */
function glyphs(root) {
  const source =
    "https://github.com/microsoft/cascadia-code, https://github.com/notofonts/noto-cjk, https://github.com/liberationfonts/liberation-fonts";
  const dir = join(root, "crates/server/src/text_picture");
  return {
    name: "Cascadia Mono, Noto Sans SC and Liberation Mono",
    version: "bitmaps",
    license: "OFL-1.1",
    source,
    dir,
  };
}

/** One list of all packages, then every licence text once, with the packages that it belongs to. */
export function render(packages) {
  const refused = packages.filter((item) => !item.license || !isAllowed(item.license));
  if (refused.length) {
    const list = refused.map((item) => `${item.name} ${item.version}: ${item.license ?? "no licence"}`);
    throw new Error("Not in the list of allowed licences:\n" + list.join("\n"));
  }
  const texts = new Map();
  for (const item of packages) {
    for (const file of readdirSync(item.dir).filter((name) =>
      /^(licen[cs]e|copying|copyright|notice|unlicense)/i.test(name),
    )) {
      const text = readFileSync(join(item.dir, file), "utf8").replaceAll("\r\n", "\n").trim();
      const key = text.replace(/\s+/g, " ");
      if (!texts.has(key)) texts.set(key, { text, names: new Set() });
      texts.get(key).names.add(`${item.name} ${item.version}`);
    }
  }
  const line = "=".repeat(80);
  return (
    [
      "Minar contains the packages below. Their licence texts follow the list.",
      packages
        .map((item) => `${item.name} ${item.version}: ${item.license}, ${item.source ?? "no address given"}`)
        .join("\n"),
      ...[...texts.values()].map(({ text, names }) => `${line}\n${[...names].join(", ")}\n${line}\n\n${text}`),
    ].join("\n\n") + "\n"
  );
}

if (isMain(import.meta.url)) {
  const file = process.argv[2];
  if (!file) throw new Error("missing the file to write");
  const root = resolve(dirname(fileURLToPath(import.meta.url)), "../..");
  const metadata = JSON.parse(
    execFileSync("cargo", ["metadata", "--format-version", "1", "--locked"], { cwd: root, maxBuffer: 1 << 28 }),
  );
  const packages = [...shippedCrates(metadata), ...webPackages(root), glyphs(root)].sort((a, b) =>
    a.name.localeCompare(b.name, "en"),
  );
  writeFileSync(file, render(packages));
  console.log(`${packages.length} packages, ${readFileSync(file).length} bytes`);
}
