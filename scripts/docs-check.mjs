// Checks the documentation: every English page has a Chinese page that is in step with it, and both name only what the
// repository has.
//
//   node scripts/docs-check.mjs                    lists what is wrong and ends with 1, or says how many pages are right
//   node scripts/docs-check.mjs --stamp <page>...  after a translation: notes in the Chinese page which text it translates

import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, posix, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { runInNewContext } from "node:vm";
import { cargoVersion, section } from "./release/notes.mjs";

const CHINESE_FOLDER = "docs/zh-CN/";
const ROOT_PAGES = ["README.md", "CONTRIBUTING.md", "SECURITY.md", "CHANGELOG.md"];
/** Pages with links that are checked too, but without a translation of their own. */
const SINGLE_PAGES = ["CODE_OF_CONDUCT.md", ".github/PULL_REQUEST_TEMPLATE.md"];
const REPOSITORY = "https://github.com/wdsewdser-bit/minar/";
const SETTINGS_PAGE = "docs/configuration.md";
/** The texts of the web interface: in every file one object, with the English text as the key of the Chinese one. */
const INTERFACE_TEXTS = "web/src/i18n/zh/";
/** Folders that a build makes. */
const BUILT = ["web/dist"];
/** Variables that Minar sets for its own processes. Nobody has to set them, so no page names them. */
const INTERNAL = new Set([
  "AGY_GW_UPSTREAM_PORT",
  "HARNESS_CLAUDE_API_KEY_MODE",
  "HARNESS_MCP_BUILTINS_ONLY",
  "HARNESS_MCP_CATALOG",
  "HARNESS_MCP_SERVER",
  "HARNESS_PTY_EVENTS",
  "HARNESS_PTY_EXPECTED",
]);

const CHINESE = /[\u3400-\u9fff]/;
const CODE_FILE = /\.(rs|mjs|cjs|js|tsx?|json|toml|ps1|sh|py|go|ya?ml|md)$/;
const TEST_FILE = /(^|\/)(tests?|fixtures|support|bench)\/|\.(test|integration)\.|_tests?[./]|\/tests\.rs$|(^|\/)test-/;
const VARIABLE = /\b(?:HARNESS|MINAR|AGY)_[A-Z0-9_]*[A-Z0-9]/g;
const VARIABLE_READ =
  /(?:\bvar(?:_os)?\(\s*"|env!\("|\benv\.|\$env:|getenv\(\s*["']|environ(?:\.get)?[[(]\s*["']|\$\{)((?:HARNESS|MINAR|AGY)_[A-Z0-9_]*[A-Z0-9])/gi;

/** The files of a repository, each read once. */
class Repository {
  #texts = new Map();

  constructor(root, files) {
    this.root = root;
    this.files = files.filter((file) => existsSync(join(root, file)));
    this.entries = new Set(this.files);
    for (const file of this.files) {
      for (let folder = posix.dirname(file); folder !== "."; folder = posix.dirname(folder)) this.entries.add(folder);
    }
  }

  read(file) {
    if (!this.#texts.has(file)) {
      this.#texts.set(file, readFileSync(join(this.root, file), "utf8").replaceAll("\r\n", "\n"));
    }
    return this.#texts.get(file);
  }

  page(file) {
    return parse(this.read(file));
  }

  /** The text of all files that fit, with every run of spaces and line ends as one space. */
  text(fits) {
    const files = this.files.filter((file) => CODE_FILE.test(file) && fits(file));
    return files
      .map((file) => this.read(file))
      .join("\n")
      .replace(/\s+/g, " ");
  }
}

const isEnglish = (file) =>
  ROOT_PAGES.includes(file) || (/^docs\/.*\.md$/.test(file) && !file.startsWith(CHINESE_FOLDER));
const isChinese = (file) => isEnglish(original(file)) && original(file) !== file;

/** The Chinese page of an English one. */
function twin(page) {
  return page.startsWith("docs/") ? page.replace("docs/", CHINESE_FOLDER) : page.replace(/\.md$/, ".zh-CN.md");
}

/** The English page of a Chinese one. */
function original(page) {
  return page.replace(CHINESE_FOLDER, "docs/").replace(/\.zh-CN\.md$/, ".md");
}

/** The first digits of the hash that git gives to a text. */
function gitHash(text) {
  const bytes = Buffer.from(text);
  return createHash("sha1")
    .update("blob " + bytes.length + "\0")
    .update(bytes)
    .digest("hex")
    .slice(0, 12);
}

/** What the rules look at: headings, code blocks, table rows, code spans and links, each with its line. In `prose` the
 *  code blocks are empty lines, in `plain` the code spans are spaces too. */
export function parse(text) {
  const [headings, blocks, rows] = [[], [], []];
  let block;
  const prose = text
    .split("\n")
    .map((line, index) => {
      const fence = line.match(/^\s*```(\w*)/);
      if (block && fence) block = undefined;
      else if (block) block.code.push(line);
      else if (fence) blocks.push((block = { line: index + 1, language: fence[1], code: [] }));
      else {
        const heading = line.match(/^(#+) +(.*\S)/);
        if (heading) headings.push({ line: index + 1, level: heading[1].length, text: heading[2] });
        if (/^\s*\|/.test(line) && !/^[\s|:-]+$/.test(line)) rows.push({ line: index + 1, text: line });
        return line;
      }
      return "";
    })
    .join("\n");
  const lineOf = (index) => prose.slice(0, index).split("\n").length;
  const spans = [...prose.matchAll(/(?<!`)(`+)(?!`)(.+?)(?<!`)\1(?!`)/g)].map((match) => ({
    line: lineOf(match.index),
    text: match[2].trim(),
    start: match.index,
    length: match[0].length,
  }));
  let plain = prose;
  for (const { start, length } of spans) {
    plain = plain.slice(0, start) + " ".repeat(length) + plain.slice(start + length);
  }
  const links = [...plain.matchAll(/\]\(([^)\s]+)\)|\b(?:href|src)="([^"]+)"/g)].map((match) => ({
    line: lineOf(match.index),
    target: match[1] ?? match[2],
  }));
  return { headings, blocks, rows, spans, links, prose, plain };
}

/** The anchors that GitHub gives to headings. */
export function anchors(headings) {
  const used = new Map();
  return headings.map(({ text }) => {
    const name = text
      .replace(/\[([^\]]*)\]\([^)]*\)/g, "$1")
      .toLowerCase()
      .replace(/[^\p{L}\p{M}\p{N}_ -]/gu, "")
      .replaceAll(" ", "-");
    const before = used.get(name) ?? 0;
    used.set(name, before + 1);
    return before ? name + "-" + before : name;
  });
}

/** Both pages exist, start with a link to each other, and the Chinese one belongs to this English text. */
function checkPairs(repository, report) {
  for (const page of repository.files) {
    if (isChinese(page) && !repository.entries.has(original(page)))
      report(page, 1, "the English page " + original(page) + " is missing");
    if (!isEnglish(page)) continue;
    const chinese = twin(page);
    if (!repository.entries.has(chinese)) {
      report(page, 1, "the Chinese page " + chinese + " is missing");
      continue;
    }
    const link = (from, to) => posix.relative(posix.dirname(from), to);
    const start = "[简体中文](" + link(page, chinese) + ")\n\n# ";
    if (!repository.read(page).startsWith(start)) report(page, 1, "the page has to start with: " + show(start));
    const stamp = repository.read(chinese).match(/^<!-- source: (\S+) ([0-9a-f]{12}) -->\n/);
    const next = "\n[English](" + link(chinese, page) + ")\n\n# ";
    if (stamp?.[1] !== page || !repository.read(chinese).slice(stamp[0].length).startsWith(next)) {
      report(chinese, 1, "the page has to start with: " + show("<!-- source: " + page + " (hash) -->\n" + next));
    } else if (stamp[2] !== gitHash(repository.read(page))) {
      report(
        chinese,
        1,
        page + " has changed. Translate the change, then: node scripts/docs-check.mjs --stamp " + page,
      );
    }
  }
}

const show = (text) => text.replaceAll("\n", "\\n");

const numbers = (text) => (text.match(/\d+(?:[.,:]\d+)*/g) ?? []).sort().join(" ");
/** A line of code without its comment, which may be translated. */
const withoutComment = (line) => line.replace(/(^|\s)(#|\/\/)\s.*$/, "").trim();

const TRANSLATED = {
  mermaid: (line) => line.replace(/"[^"]*"|\|[^|]*\|/g, "").trim(),
  text: (line) => line.replace(/\p{L}{2,}|\s/gu, ""),
};
/** The code of a block without what may be translated: comments, the texts of a diagram, the words of a formula. */
const untranslated = ({ language, code }) =>
  code
    .map(TRANSLATED[language] ?? withoutComment)
    .filter(Boolean)
    .join("\n");

/** Every text of the web interface: [English, Chinese]. */
function interfaceTexts(repository) {
  return repository.files
    .filter((file) => file.startsWith(INTERFACE_TEXTS))
    .flatMap((file) => {
      const source = repository.read(file);
      const table = source.slice(source.search(/^export const /m)).replace(/^[^{]*|;\s*$/g, "");
      return Object.entries(runInNewContext("(" + table + ")"));
    });
}

/** A label on a page is a text of the web interface. With "…" at its end it may also be the beginning of one. */
const isLabelOf = (span, text) => span === text || (span.endsWith("…") && text.startsWith(span.slice(0, -1).trimEnd()));

/** Both pages have the same headings, code, tables and code spans, with the labels of the web interface in their language. */
function checkShape(repository, report) {
  const texts = interfaceTexts(repository);
  for (const page of repository.files.filter(isEnglish)) {
    const chinese = twin(page);
    if (!repository.entries.has(chinese)) continue;
    const [left, right] = [repository.page(page), repository.page(chinese)];
    const compare = (what, name, value) => {
      const at = Array.from({ length: Math.max(left[what].length, right[what].length) }).findIndex((_, index) => {
        const [one, other] = [left[what][index], right[what][index]];
        return !one || !other || value(one) !== value(other);
      });
      if (at < 0) return;
      const place = left[what][at] ? page + ":" + left[what][at].line : "nothing in " + page;
      report(chinese, right[what][at]?.line ?? 1, name + " " + (at + 1) + " does not fit " + place);
    };
    compare("headings", "heading", (heading) => heading.level);
    compare("blocks", "code block", untranslated);
    compare("rows", "table row", (row) => numbers(row.text) + "|" + row.text.replaceAll("\\|", "").split("|").length);
    const found = new Set();
    for (const { text, line } of left.spans) {
      const names = [
        text,
        ...texts.filter(([english]) => isLabelOf(text, english)).map(([, translation]) => translation),
      ];
      const same = right.spans.filter((span) => names.some((name) => isLabelOf(span.text, name)));
      if (!same.length) report(chinese, 1, "`" + text + "` of " + page + ":" + line + " is missing");
      for (const span of same) found.add(span);
    }
    for (const span of right.spans.filter((span) => !found.has(span)))
      report(chinese, span.line, "`" + span.text + "` is not in " + page);
  }
}

/** English pages are in English, except for code spans. Chinese pages have no English sentences. */
function checkLanguage(repository, report) {
  for (const page of repository.files) {
    if (!isEnglish(page) && !isChinese(page)) continue;
    const lines = repository.page(page).plain.split("\n");
    for (const [index, line] of lines.entries()) {
      if (isEnglish(page) && index > 0 && CHINESE.test(line))
        report(page, index + 1, "Chinese text in an English page");
      if (isChinese(page) && /(?:\b[A-Za-z][A-Za-z'-]*[,;:]? +){7}[A-Za-z]/.test(line.replace(/\]\([^)]*\)/g, "]"))) {
        report(page, index + 1, "a sentence is not translated");
      }
    }
  }
}

/** Bold text looks bold. Between a letter and a punctuation mark the stars would stay: "**Note.**Text". */
function checkBold(repository, report) {
  for (const page of repository.files) {
    if (!isEnglish(page) && !isChinese(page)) continue;
    const { prose } = repository.page(page);
    let open = false;
    for (const { 0: mark, index } of prose.matchAll(/\*\*|\n\s*\n/g)) {
      open = mark === "**" && !open;
      if (mark !== "**") continue;
      const [before, after] = [prose[index - 1] ?? " ", prose[index + 2] ?? " "];
      const [outer, inner] = open ? [before, after] : [after, before];
      if (/[\p{P}\p{S}]/u.test(inner) && /[\p{L}\p{N}]/u.test(outer)) {
        report(page, prose.slice(0, index).split("\n").length, "bold does not work here: " + before + "**" + after);
      }
    }
  }
}

/** Links lead to a file and a heading that exist, and stay in the language of the page. */
function checkLinks(repository, report) {
  const pages = repository.files.filter((file) => isEnglish(file) || isChinese(file) || SINGLE_PAGES.includes(file));
  for (const page of pages) {
    const languageLink = isEnglish(page) ? 1 : 3;
    for (const { line, target } of repository.page(page).links) {
      const own =
        target.startsWith(REPOSITORY) && target.slice(REPOSITORY.length).match(/^(?:blob|tree)\/[^/]+\/(.+)$/)?.[1];
      if (!own && /^[a-z]+:/i.test(target)) continue;
      const [path, anchor] = (own || target).split("#");
      const file = own ? posix.normalize(path) : path ? posix.join(posix.dirname(page), path) : page;
      const goal = file.replace(/\/$/, "");
      if (!repository.entries.has(goal)) report(page, line, "the link " + target + " leads to nothing");
      else if (anchor && !anchors(repository.page(goal).headings).includes(decodeURIComponent(anchor))) {
        report(page, line, "no heading in " + goal + " has the anchor #" + anchor);
      } else if (line !== languageLink && isChinese(page) && isEnglish(goal)) {
        report(page, line, "link to " + twin(goal) + " instead of the English page");
      } else if (line !== languageLink && isEnglish(page) && isChinese(goal)) {
        report(page, line, "link to " + original(goal) + " instead of the Chinese page");
      }
    }
  }
}

/** The program and the scripts name only pages that exist. */
function checkMentions(repository, report) {
  for (const file of repository.files) {
    if (!CODE_FILE.test(file) || TEST_FILE.test(file) || file.endsWith(".md")) continue;
    for (const [index, line] of repository.read(file).split("\n").entries()) {
      for (const [, page, anchor] of line.matchAll(
        /(?<![\w/.-])(?:https:\/\/github\.com\/wdsewdser-bit\/minar\/blob\/\w+\/)?(docs\/[\w/-]+\.md)(?:#([\p{L}\w-]+))?/gu,
      )) {
        if (!repository.entries.has(page)) report(file, index + 1, page + " does not exist");
        else if (anchor && !anchors(repository.page(page).headings).includes(anchor)) {
          report(file, index + 1, "no heading in " + page + " has the anchor #" + anchor);
        }
      }
    }
  }
}

/** The variables on the pages exist, and the page about settings names every variable that the program reads. */
function checkVariables(repository, report) {
  const code = repository.text((file) => !file.endsWith(".md"));
  for (const page of repository.files.filter(isEnglish)) {
    for (const [index, line] of repository.read(page).split("\n").entries()) {
      for (const [name] of line.matchAll(VARIABLE))
        if (!code.includes(name)) report(page, index + 1, "nothing reads " + name);
    }
  }
  if (!repository.entries.has(SETTINGS_PAGE)) return;
  const named = new Set(repository.read(SETTINGS_PAGE).match(VARIABLE));
  for (const file of repository.files) {
    if (!CODE_FILE.test(file) || TEST_FILE.test(file) || !/^(crates|bridge|runners|scripts|sidecars)\//.test(file))
      continue;
    const shipped = repository.read(file).split(/#\[cfg\(test\)\]\s*mod \w+ \{/)[0];
    for (const [index, line] of shipped.split("\n").entries()) {
      for (const [, name] of line.matchAll(VARIABLE_READ)) {
        if (!named.has(name) && !INTERNAL.has(name)) report(file, index + 1, SETTINGS_PAGE + " does not name " + name);
      }
    }
  }
}

/** Every piece of code on a page with its line. */
function codeOf({ blocks, spans }) {
  const lines = blocks.flatMap((block) =>
    block.code.map((text, index) => ({ line: block.line + 1 + index, text: withoutComment(text) })),
  );
  return lines.concat(spans);
}

/** Files, commands and labels in code exist. The Chinese page has the same code. */
function checkCode(repository, report) {
  const folders = [...repository.entries].filter((entry) => !entry.includes("/") && !repository.files.includes(entry));
  const path = new RegExp(
    "(?<![\\w/~.-])(?:\\./)?((?:" + folders.join("|").replaceAll(".", "\\.") + ")/[\\w./*-]*)",
    "g",
  );
  const commandLine = repository.text((file) => file.startsWith("crates/cli/src/"));
  const packages = repository.files.filter((file) => file.endsWith("package.json"));
  const tasks = new Set(packages.flatMap((file) => Object.keys(JSON.parse(repository.read(file)).scripts ?? {})));
  const crates = repository.text((file) => /^crates\/[^/]+\/Cargo\.toml$/.test(file));
  const labels = repository.text(
    (file) => !TEST_FILE.test(file) && !file.endsWith(".md") && !file.startsWith(".github/"),
  );
  for (const page of repository.files.filter(isEnglish)) {
    for (const { line, text } of codeOf(repository.page(page))) {
      for (const [, name] of text.replaceAll("\\", "/").matchAll(path)) {
        if (!exists(repository, name.replace(/[/.]+$/, ""))) report(page, line, name + " does not exist");
      }
      for (const word of harnessWords(text)) {
        if (!commandLine.includes('"' + word + '"')) report(page, line, "harness does not know " + word);
      }
      for (const [, task] of text.matchAll(/\bnpm (?:--prefix \S+ )?(?:run )?(test\b[:\w-]*|(?<=run )[\w:-]+)/g)) {
        if (!tasks.has(task)) report(page, line, "no package.json has the script " + task);
      }
      for (const [, option, name] of text.matchAll(/(?<=^cargo .*) (-p|--test) ([\w-]+)/g)) {
        const known = option === "-p" ? crates.includes('name = "' + name + '"') : testProgram(repository, name);
        if (!known) report(page, line, "cargo does not know " + option + " " + name);
      }
      if (CHINESE.test(text) && !text.split(/\s*…\s*/).every((part) => labels.includes(part))) {
        report(page, line, "nothing in the program is called `" + text + "`");
      }
    }
  }
}

/** Whether a crate has a test program with this name. */
function testProgram(repository, name) {
  return (
    exists(repository, "crates/*/tests/" + name + ".rs") || exists(repository, "crates/*/tests/" + name + "/main.rs")
  );
}

/** Whether a path or a pattern with * fits something in the repository. */
function exists(repository, name) {
  if (BUILT.some((folder) => name === folder || name.startsWith(folder + "/"))) return true;
  if (!name.includes("*")) return repository.entries.has(name);
  const pattern = new RegExp(
    "^" + name.replaceAll(".", "\\.").replace(/\*+/g, (stars) => (stars.length > 1 ? ".*" : "[^/]*")) + "$",
  );
  return [...repository.entries].some((entry) => pattern.test(entry));
}

/** The subcommands and options in a call of harness. */
function harnessWords(text) {
  const words = text.match(/^(?:[A-Z_]+=\S+ +)*(?:\S*[\\/])?harness(?:\.exe)? +(.+)$/)?.[1].split(/\s+/) ?? [];
  const end = words.findIndex((word) => !/^[a-z][a-z-]*$/.test(word));
  const commands = end < 0 ? words : words.slice(0, end);
  return commands.concat(words.filter((word) => /^--[a-z-]+/.test(word)).map((word) => word.match(/^--[a-z-]+/)[0]));
}

/** The release needs a text about the version of the program in both languages. */
function checkChangeLog(repository, report) {
  for (const file of ["CHANGELOG.md", "CHANGELOG.zh-CN.md"]) {
    if (!repository.entries.has(file)) continue;
    const version = cargoVersion(repository.root);
    if (!section(repository.read(file), version)) report(file, 1, "there is no text below ## " + version);
  }
}

/** Everything that is wrong, as "file:line: text". */
export function check(root, files) {
  const repository = new Repository(root, files);
  const findings = [];
  const report = (file, line, text) => findings.push({ file, line, text });
  for (const rule of [
    checkPairs,
    checkShape,
    checkLanguage,
    checkBold,
    checkLinks,
    checkMentions,
    checkVariables,
    checkCode,
    checkChangeLog,
  ]) {
    rule(repository, report);
  }
  return findings
    .sort((one, other) => one.file.localeCompare(other.file) || one.line - other.line)
    .map(({ file, line, text }) => file + ":" + line + ": " + text);
}

/** Notes in the Chinese page which English text it translates. The page may be named in either language. */
export function stamp(root, page) {
  const english = original(posix.normalize(page.replaceAll("\\", "/")));
  const chinese = join(root, twin(english));
  const text = readFileSync(join(root, english), "utf8").replaceAll("\r\n", "\n");
  const line = "<!-- source: " + english + " " + gitHash(text) + " -->";
  writeFileSync(chinese, readFileSync(chinese, "utf8").replace(/^(<!-- source: .* -->)?/, line));
  return twin(english) + ": " + line;
}

/** The files that git knows, and new ones that it does not ignore. */
export function filesOf(root) {
  const list = execFileSync("git", ["ls-files", "-z", "--cached", "--others", "--exclude-standard"], {
    cwd: root,
    encoding: "utf8",
    maxBuffer: 2 ** 26,
  });
  return list.split("\0").filter(Boolean);
}

function main(root, [option, ...pages]) {
  if (option === "--stamp" && pages.length) {
    for (const page of pages) console.log(stamp(root, page));
    return;
  }
  if (option) {
    console.error("Usage: node scripts/docs-check.mjs [--stamp <page>...]");
    process.exitCode = 2;
    return;
  }
  const files = filesOf(root);
  const findings = check(root, files);
  for (const finding of findings) console.log(finding);
  console.log(
    findings.length
      ? findings.length + " findings"
      : files.filter(isEnglish).length + " pages in two languages, no findings",
  );
  if (findings.length) process.exitCode = 1;
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  main(resolve(dirname(fileURLToPath(import.meta.url)), ".."), process.argv.slice(2));
}
