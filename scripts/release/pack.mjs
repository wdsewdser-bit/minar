// Packs a release archive: the program and the files that it needs when it runs.
//
//   node scripts/release/pack.mjs --exe target/dist/harness --platform linux-x64 --licenses THIRD-PARTY-LICENSES.txt --out dist
//
// The web interface must be built (web/dist). Prints the path of the archive.

import { execFileSync } from "node:child_process";
import { chmodSync, cpSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join, posix, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { parseArgs } from "node:util";

export const PLATFORMS = ["linux-x64", "linux-arm64", "macos-x64", "macos-arm64", "windows-x64"];

/** The scripts that the program starts with Node. */
const SCRIPTS = [
  "bridge/claude/main.mjs",
  "bridge/claude/models.mjs",
  "bridge/mcp/harness-tools.mjs",
  "runners/run-code/runner.mjs",
  "scripts/codex-persistent.mjs",
];
/** For "npm ci": the packages of Claude may not be passed on, so the installer fetches them. */
const PACKAGE_FILES = ["bridge/claude/package.json", "bridge/claude/package-lock.json"];
/** Written while packing; no script needs it to be in the repository. */
const MANIFEST = "deploy-release.json";

/**
 * The scripts and everything that they load from the repository: "import", "import()" and "new URL(…, import.meta.url)".
 * A URL that ends with "/" stands for all files of that directory.
 */
export function withImports(root, scripts) {
  const files = new Set();
  const add = (file) => {
    if (files.has(file) || file === MANIFEST) return;
    if (file.endsWith("/")) {
      for (const name of readdirSync(join(root, file))) add(file + name);
      return;
    }
    const text = readFileSync(join(root, file), "utf8");
    files.add(file);
    if (!file.endsWith(".mjs")) return;
    if (/\bnew URL\(\s*[^"'\s][^)]*,\s*import\.meta\.url/.test(text)) {
      throw new Error(`${file}: the archive cannot know which file a computed URL loads. Name its directory instead.`);
    }
    for (const [, path] of text.matchAll(/(?:\bfrom|\bimport|\bimport\(|\bnew URL\()\s*["'](\.\.?\/[^"']+)["']/g)) {
      add(posix.join(posix.dirname(file), path));
    }
  };
  scripts.forEach(add);
  return [...files].sort();
}

/** Asks the program itself, so that the archive cannot name another version than the one inside. */
export function describeProgram(exe) {
  const ask = (...args) => execFileSync(exe, args, { encoding: "utf8" }).trim();
  const version = ask("--version");
  const [, number, commit] = version.match(/^harness (\d+\.\d+\.\d+\S*) \(([0-9a-f]{40})\)$/) ?? [];
  if (!commit) throw new Error(`this program was not built from a commit: ${version}`);
  return { version: number, commit, hotProtocol: Number(ask("keeper", "protocol")) };
}

/** Puts the content of an archive into a new directory. */
export function stage({ root, exe, program, platform, licenses, dir }) {
  const copy = (from, to) => {
    mkdirSync(dirname(join(dir, to)), { recursive: true });
    cpSync(from, join(dir, to), { recursive: true });
  };
  const name = platform.startsWith("windows") ? "harness.exe" : "harness";
  copy(exe, name);
  chmodSync(join(dir, name), 0o755);
  if (!existsSync(join(root, "web/dist/index.html"))) throw new Error("web/dist is missing: run npm run build in web");
  copy(join(root, "web/dist"), "web/dist");
  for (const file of [...withImports(root, SCRIPTS), ...PACKAGE_FILES]) copy(join(root, file), file);
  for (const file of readdirSync(root))
    if (/^(LICENSE|README|CHANGELOG)(\.|$)/.test(file)) copy(join(root, file), file);
  copy(licenses, "THIRD-PARTY-LICENSES.txt");
  const manifest = { commit: program.commit, built_at: new Date().toISOString(), hot_protocol: program.hotProtocol };
  writeFileSync(join(dir, MANIFEST), JSON.stringify(manifest, null, 2) + "\n");
}

/** Nobody has the user of the build machine: the files belong to whoever unpacks them. */
const NO_OWNER = {
  darwin: ["--uid", "0", "--gid", "0"],
  linux: ["--owner=0", "--group=0", "--numeric-owner"],
};

function compress(parent, name, archive) {
  rmSync(archive, { force: true });
  if (archive.endsWith(".zip")) {
    // The tar of Windows writes zip files. The one of Git, which can come first on PATH, does not.
    execFileSync(join(process.env.SystemRoot, "System32/tar.exe"), ["-a", "-cf", archive, "-C", parent, name]);
  } else {
    const env = { ...process.env, COPYFILE_DISABLE: "1" };
    execFileSync("tar", ["-czf", archive, ...(NO_OWNER[process.platform] ?? []), "-C", parent, name], { env });
  }
}

export function pack({ root, exe, platform, licenses, out }) {
  if (!PLATFORMS.includes(platform)) throw new Error("--platform must be one of " + PLATFORMS.join(", "));
  const program = describeProgram(exe);
  const name = `minar-${program.version}-${platform}`;
  const dir = join(out, name);
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  stage({ root, exe, program, platform, licenses, dir });
  const archive = join(out, name + (platform.startsWith("windows") ? ".zip" : ".tar.gz"));
  compress(out, name, archive);
  rmSync(dir, { recursive: true });
  return archive;
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const text = { type: "string" };
  const { values } = parseArgs({ options: { exe: text, platform: text, licenses: text, out: text } });
  for (const name of ["exe", "platform", "licenses", "out"]) if (!values[name]) throw new Error("missing --" + name);
  const root = resolve(dirname(fileURLToPath(import.meta.url)), "../..");
  const { exe, licenses, out, platform } = values;
  console.log(pack({ root, exe: resolve(exe), platform, licenses: resolve(licenses), out: resolve(out) }));
}
