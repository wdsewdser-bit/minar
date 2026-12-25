import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { anchors, check, filesOf, parse, stamp } from "./docs-check.mjs";

const ENGLISH_GUIDE = [
  "# Guide",
  "",
  "Read [the settings](configuration.md#variables), then press ~保存~.",
  "",
  "## Start",
  "",
  "~~~bash",
  "harness serve --port 8790   # the server",
  "~~~",
  "",
  "| Time | File |",
  "|---|---|",
  "| 10 s | ~scripts/run.mjs~ |",
  "",
];
const CHINESE_GUIDE = [
  "# 指南",
  "",
  "先读[设置](configuration.md#变量)，再点 ~保存~。",
  "",
  "## 启动",
  "",
  "~~~bash",
  "harness serve --port 8790   # 服务",
  "~~~",
  "",
  "| 时间 | 文件 |",
  "|---|---|",
  "| 10 秒 | ~scripts/run.mjs~ |",
  "",
];

/** A repository in a temporary folder with two pages in two languages. Every change replaces or adds a file. */
function pages(t, changes = {}) {
  const english = (twin, lines) => "[简体中文](" + twin + ")\n\n" + lines.join("\n");
  const chinese = (page, lines) =>
    "<!-- source: " + page + " 000000000000 -->\n\n[English](../" + page.slice(5) + ")\n\n" + lines.join("\n");
  const files = {
    "Cargo.toml": 'version = "1.0.0"\n',
    "crates/cli/Cargo.toml": 'name = "harness-cli"\n',
    "crates/cli/src/main.rs": 'match word { "serve" => serve(), "--port" => port(), _ => env::var("HARNESS_PORT") }\n',
    "crates/cli/tests/it/main.rs": "",
    "scripts/run.mjs": "",
    "web/package.json": '{ "scripts": { "test": "node --test" } }',
    "web/src/Save.tsx": "<button>保存</button>",
    "docs/guide.md": english("zh-CN/guide.md", ENGLISH_GUIDE),
    "docs/zh-CN/guide.md": chinese("docs/guide.md", CHINESE_GUIDE),
    "docs/configuration.md": english("zh-CN/configuration.md", [
      "# Settings",
      "",
      "## Variables",
      "",
      "~HARNESS_PORT~",
      "",
    ]),
    "docs/zh-CN/configuration.md": chinese("docs/configuration.md", [
      "# 设置",
      "",
      "## 变量",
      "",
      "~HARNESS_PORT~",
      "",
    ]),
    ...changes,
  };
  const root = mkdtempSync(join(tmpdir(), "minar-docs-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  for (const [path, text] of Object.entries(files)) {
    if (text === undefined) continue;
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), text.replaceAll("~", "`"));
  }
  for (const page of ["docs/guide.md", "docs/configuration.md"])
    if (files[page] && files[page.replace("docs/", "docs/zh-CN/")]) stamp(root, page);
  const list = Object.keys(files);
  return { root, files: list, findings: () => check(root, list) };
}

/** The findings after a line of the guide is replaced in one or both languages. */
function changed(t, english, chinese, files) {
  const guide = pages(t, files);
  const change = (file, [from, to]) => {
    const text = readFileSync(join(guide.root, file), "utf8");
    assert.ok(text.includes(from), file + " has no " + from);
    writeFileSync(
      join(guide.root, file),
      text.replace(from, () => to),
    );
  };
  if (chinese) change("docs/zh-CN/guide.md", chinese);
  if (english) change("docs/guide.md", english);
  stamp(guide.root, "docs/guide.md");
  return guide.findings();
}

test("two pages that fit each other have no findings", (t) => {
  assert.deepEqual(pages(t).findings(), []);
});

test("a page in one language only is a finding", (t) => {
  assert.deepEqual(pages(t, { "docs/zh-CN/guide.md": undefined }).findings(), [
    "docs/guide.md:1: the Chinese page docs/zh-CN/guide.md is missing",
    "docs/guide.md:1: the link zh-CN/guide.md leads to nothing",
  ]);
  assert.ok(
    pages(t, { "docs/guide.md": undefined })
      .findings()
      .includes("docs/zh-CN/guide.md:1: the English page docs/guide.md is missing"),
  );
});

test("both pages start with a link to the other language", (t) => {
  const [english] = changed(t, ["[简体中文](zh-CN/guide.md)\n\n", ""]);
  assert.equal(english, "docs/guide.md:1: the page has to start with: [简体中文](zh-CN/guide.md)\\n\\n# ");
  const [chinese] = changed(t, undefined, ["[English](../guide.md)", "[English](guide.md)"]);
  assert.match(
    chinese,
    /^docs\/zh-CN\/guide\.md:1: the page has to start with: <!-- source: docs\/guide\.md \(hash\) -->/,
  );
});

test("a change of the English page is a finding until the Chinese page has a new stamp", (t) => {
  const guide = pages(t);
  const page = join(guide.root, "docs/guide.md");
  writeFileSync(page, readFileSync(page, "utf8").replaceAll("\n", "\r\n"));
  assert.deepEqual(guide.findings(), [], "the line ends of a checkout are no change");
  writeFileSync(page, readFileSync(page, "utf8") + "One more sentence.\n");
  assert.match(
    guide.findings().join(),
    /^docs\/zh-CN\/guide\.md:1: docs\/guide\.md has changed\. .* --stamp docs\/guide\.md$/,
  );
  stamp(guide.root, "docs\\zh-CN\\guide.md");
  assert.deepEqual(guide.findings(), []);
});

test("headings, code, tables and code spans are the same in both languages", (t) => {
  const finding = (chinese) => changed(t, undefined, chinese);
  assert.deepEqual(finding(["## 启动", "### 启动"]), ["docs/zh-CN/guide.md:9: heading 2 does not fit docs/guide.md:7"]);
  assert.deepEqual(finding(["--port 8790", "--port 8791"]), [
    "docs/zh-CN/guide.md:11: code block 1 does not fit docs/guide.md:9",
  ]);
  assert.deepEqual(finding(["| 10 秒", "| 20 秒"]), [
    "docs/zh-CN/guide.md:17: table row 2 does not fit docs/guide.md:15",
  ]);
  assert.deepEqual(finding(["| 10 秒", "| 10 秒 | 慢"]), [
    "docs/zh-CN/guide.md:17: table row 2 does not fit docs/guide.md:15",
  ]);
  assert.deepEqual(finding(["`保存`", "保存"]), ["docs/zh-CN/guide.md:1: `保存` of docs/guide.md:5 is missing"]);
  assert.deepEqual(finding(["# 指南", "# 指南 `main`"]), ["docs/zh-CN/guide.md:5: `main` is not in docs/guide.md"]);
});

test("each page has the labels of the web interface in its own language", (t) => {
  const texts =
    '// {name} stands for a name.\nexport const common = {\n  Save: "保存",\n  "Save as {name}": "存为 {name}",\n};\n';
  const finding = (english, chinese) =>
    changed(t, ["`保存`", english], ["`保存`", chinese], { "web/src/i18n/zh/common.ts": texts });
  assert.deepEqual(finding("`Save`", "`保存`"), []);
  assert.deepEqual(finding("`Save as …`", "`存为…`"), [], "the beginning of a label");
  assert.deepEqual(finding("`Save`", "`存为…`"), [
    "docs/zh-CN/guide.md:1: `Save` of docs/guide.md:5 is missing",
    "docs/zh-CN/guide.md:7: `存为…` is not in docs/guide.md",
  ]);
});

test("the texts of a diagram and the words of a formula may be translated, the signs may not differ", (t) => {
  const block = (language, code) => ["`保存`", "`保存`\n\n```" + language + "\n" + code + "\n```\n"];
  const finding = (language, english, chinese) => changed(t, block(language, english), block(language, chinese));
  assert.deepEqual(finding("mermaid", 'A["Page"] -->|asks| B', 'A["网页"] -->|询问| B'), []);
  assert.match(finding("mermaid", 'A["Page"] --> B', 'B["网页"] --> A').join(), /code block 1 does not fit/);
  assert.deepEqual(finding("text", "cost = 2 × (price of one + N)", "费用 = 2 × (单价 + N)"), []);
  assert.match(finding("text", "cost = 2 × N", "费用 = 3 × N").join(), /code block 1 does not fit/);
  assert.match(finding("text", "cost = 2 × N", "费用 = 2 × M").join(), /code block 1 does not fit/);
});

test("a page has one language", (t) => {
  assert.deepEqual(changed(t, ["Read ", "Read 先读 "]), ["docs/guide.md:5: Chinese text in an English page"]);
  assert.deepEqual(changed(t, undefined, ["先读", "This is a sentence that nobody has translated. 先读"]), [
    "docs/zh-CN/guide.md:7: a sentence is not translated",
  ]);
});

test("bold text that would show its stars is a finding", (t) => {
  const finding = (text) => changed(t, undefined, ["先读", text + "先读"]);
  assert.deepEqual(finding("**注意。**"), ["docs/zh-CN/guide.md:7: bold does not work here: 。**先"]);
  assert.deepEqual(finding("再**“注意”** "), ["docs/zh-CN/guide.md:7: bold does not work here: 再**“"]);
  assert.deepEqual(finding("**注意**：**“注意”**，"), []);
  assert.deepEqual(finding("**注意\n再读**。"), [], "bold text may go over the end of a line");
});

test("a link leads to a page and a heading that exist, in the same language", (t) => {
  const finding = (target) => changed(t, ["configuration.md#variables", target]);
  assert.deepEqual(finding("gone.md"), ["docs/guide.md:5: the link gone.md leads to nothing"]);
  assert.deepEqual(finding("configuration.md#gone"), [
    "docs/guide.md:5: no heading in docs/configuration.md has the anchor #gone",
  ]);
  assert.deepEqual(finding("zh-CN/configuration.md"), [
    "docs/guide.md:5: link to docs/configuration.md instead of the Chinese page",
  ]);
  assert.deepEqual(changed(t, undefined, ["(configuration.md#变量)", "(../configuration.md)"]), [
    "docs/zh-CN/guide.md:7: link to docs/zh-CN/configuration.md instead of the English page",
  ]);
  const own = "https://github.com/wdsewdser-bit/minar/blob/main/docs/";
  assert.deepEqual(finding(own + "configuration.md#variables"), []);
  assert.deepEqual(finding(own + "gone.md"), ["docs/guide.md:5: the link " + own + "gone.md leads to nothing"]);
  assert.deepEqual(finding("https://example.com/docs/gone.md"), []);
});

test("headings with the same name have numbered anchors, as on GitHub", () => {
  const page = parse("# One: `two` & three\n\n## Again\n\n## Again\n\n```bash\n# no heading\n```\n\n## 变量（全部）\n");
  assert.deepEqual(anchors(page.headings), ["one-two--three", "again", "again-1", "变量全部"]);
});

test("the program names only pages that exist", (t) => {
  assert.deepEqual(
    pages(t, { "scripts/run.mjs": '// docs/guide.md#start\nconsole.log("see docs/gone.md");\n' }).findings(),
    ["scripts/run.mjs:2: docs/gone.md does not exist"],
  );
  assert.deepEqual(pages(t, { "scripts/run.mjs": "// docs/guide.md#end\n" }).findings(), [
    "scripts/run.mjs:1: no heading in docs/guide.md has the anchor #end",
  ]);
});

test("variables on the pages exist, and the page about settings has all of them", (t) => {
  assert.deepEqual(changed(t, ["# the server", "# HARNESS_GONE"]), ["docs/guide.md:10: nothing reads HARNESS_GONE"]);
  const sources = {
    "bridge/main.mjs": "process.env.HARNESS_HIDDEN;\nprocess.env.HARNESS_MCP_SERVER;\n",
    "bridge/test/main.test.mjs": "process.env.HARNESS_IN_A_TEST;\n",
    "crates/cli/src/lib.rs":
      'env::var_os("HARNESS_DEEP")\n#[cfg(test)]\nmod tests {\n env::var("HARNESS_IN_A_TEST")\n}\n',
    "scripts/run.ps1": "$env:MINAR_FOLDER\n",
  };
  assert.deepEqual(pages(t, sources).findings(), [
    "bridge/main.mjs:1: docs/configuration.md does not name HARNESS_HIDDEN",
    "crates/cli/src/lib.rs:1: docs/configuration.md does not name HARNESS_DEEP",
    "scripts/run.ps1:1: docs/configuration.md does not name MINAR_FOLDER",
  ]);
});

test("files, commands and labels on a page exist", (t) => {
  const both = (from, to) => changed(t, [from, to], [from, to]);
  assert.deepEqual(both("scripts/run.mjs", "scripts/gone.mjs"), ["docs/guide.md:15: scripts/gone.mjs does not exist"]);
  assert.deepEqual(both("scripts/run.mjs", ".\\scripts\\*.mjs"), []);
  assert.deepEqual(both("scripts/run.mjs", "scripts/*.ps1"), ["docs/guide.md:15: scripts/*.ps1 does not exist"]);
  assert.deepEqual(both("harness serve", "harness server"), ["docs/guide.md:10: harness does not know server"]);
  assert.deepEqual(both("harness serve --port", "HARNESS_PORT=1 target/debug/harness serve --gate"), [
    "docs/guide.md:10: harness does not know --gate",
  ]);
  assert.deepEqual(both("harness serve --port 8790", "npm test --prefix web"), []);
  assert.deepEqual(both("harness serve --port 8790", "npm run gone"), [
    "docs/guide.md:10: no package.json has the script gone",
  ]);
  assert.deepEqual(both("harness serve --port 8790", "cargo test -p harness-cli --test it"), []);
  assert.deepEqual(both("harness serve --port 8790", "cargo test -p harness-cli --test gone"), [
    "docs/guide.md:10: cargo does not know --test gone",
  ]);
  assert.deepEqual(both("harness serve --port 8790", "cargo test -p gone"), [
    "docs/guide.md:10: cargo does not know -p gone",
  ]);
  assert.deepEqual(both("`保存`", "`删除`"), ["docs/guide.md:5: nothing in the program is called `删除`"]);
});

test("the change logs say something about the version of the program", (t) => {
  const log = (first, version) => first + "\n\n# Changelog\n\n## " + version + "\n\nText.\n";
  const findings = pages(t, {
    "CHANGELOG.md": log("[简体中文](CHANGELOG.zh-CN.md)", "1.0.0"),
    "CHANGELOG.zh-CN.md": log("[English](CHANGELOG.md)", "0.9.0"),
  }).findings();
  assert.ok(findings.includes("CHANGELOG.zh-CN.md:1: there is no text below ## 1.0.0"));
  assert.ok(!findings.some((finding) => finding.startsWith("CHANGELOG.md")));
});

test("the documentation of this repository is right", () => {
  const repository = resolve(dirname(fileURLToPath(import.meta.url)), "..");
  assert.deepEqual(check(repository, filesOf(repository)), []);
});
