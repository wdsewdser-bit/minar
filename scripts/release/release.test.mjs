import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { isAllowed, render, shippedCrates } from "./licenses.mjs";
import { cargoVersion, notes, section } from "./notes.mjs";
import { withImports } from "./pack.mjs";

const repository = resolve(dirname(fileURLToPath(import.meta.url)), "../..");

function directory(t, files) {
  const root = mkdtempSync(join(tmpdir(), "minar-release-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  for (const [path, text] of Object.entries(files)) {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), text);
  }
  return root;
}

test("an archive has what the bridge loads, and no tests", () => {
  const files = withImports(repository, ["bridge/claude/main.mjs", "runners/run-code/runner.mjs"]);
  for (const file of [
    "bridge/claude/session.mjs",
    "bridge/claude/protocol.json",
    "runners/run-code/sandbox_worker.mjs",
    "runners/run-code/guest/tools.js",
  ]) {
    assert.ok(files.includes(file), file);
  }
  assert.deepEqual(
    files.filter((file) => /test|probe|fixture/.test(file)),
    [],
  );
});

test("every way to load a file is followed, and a missing file stops the packing", (t) => {
  const root = directory(t, {
    "a/main.mjs":
      'import { x } from "./x.mjs";\nimport "../b/side.mjs";\nawait import("./late.mjs");\nnew URL("./data.json", import.meta.url);\nnew URL("./parts/", import.meta.url);',
    "a/x.mjs": 'export * from "./main.mjs";\nimport "node:fs";\nnew URL("../deploy-release.json", import.meta.url);',
    "a/late.mjs": "",
    "a/data.json": "{}",
    "a/parts/one.js": "",
    "a/parts/two.js": "",
    "b/side.mjs": "",
    "b/broken.mjs": 'import "./gone.mjs";',
    // biome-ignore lint/suspicious/noTemplateCurlyInString: the source of a module
    "b/computed.mjs": "new URL(`./${name}.js`, import.meta.url);",
  });
  assert.deepEqual(withImports(root, ["a/main.mjs"]), [
    "a/data.json",
    "a/late.mjs",
    "a/main.mjs",
    "a/parts/one.js",
    "a/parts/two.js",
    "a/x.mjs",
    "b/side.mjs",
  ]);
  assert.throws(() => withImports(root, ["b/broken.mjs"]), { code: "ENOENT" });
  assert.throws(() => withImports(root, ["b/computed.mjs"]), /b\/computed\.mjs: .* computed URL/);
});

test("a licence passes when the choice it gives can be met", () => {
  for (const good of ["MIT", "MIT/Apache-2.0", "GPL-3.0 OR MIT", "(MIT OR GPL-2.0) AND ISC", "X WITH y OR MIT"]) {
    assert.ok(isAllowed(good), good);
  }
  for (const bad of ["GPL-3.0", "MIT AND GPL-3.0", "MIT WITH y", "(GPL-2.0 OR X) AND MIT", "MIT GPL-3.0", ""]) {
    assert.ok(!isAllowed(bad), bad);
  }
});

test("the notice has every package, and a text that packages share only once", (t) => {
  const root = directory(t, { "a/LICENSE": "Same  text\r\n", "b/LICENSE-MIT": "Same text", "b/NOTICE": "Thanks" });
  const item = (name, license = "MIT") => ({ name, version: "1.0.0", license, source: "home", dir: join(root, name) });
  const notice = render([item("a"), item("b")]);
  assert.match(notice, /^a 1\.0\.0: MIT, home\nb 1\.0\.0: MIT, home$/m);
  assert.match(notice, /\na 1\.0\.0, b 1\.0\.0\n=+\n\nSame {2}text\n/);
  assert.equal(notice.match(/Same/g).length, 1);
  assert.match(notice, /Thanks/);
  assert.throws(() => render([item("a"), item("b", "GPL-3.0")]), /b 1\.0\.0: GPL-3\.0/);
});

test("only crates that are part of the program count", () => {
  const item = (name, source = "registry") => ({
    id: name,
    name,
    source,
    version: "1",
    license: "MIT",
    manifest_path: name,
  });
  const dep = (pkg, kind) => ({ pkg, dep_kinds: [{ kind }] });
  const metadata = {
    packages: [item("harness-cli", null), item("used"), item("deep"), item("builder"), item("tester")],
    resolve: {
      nodes: [
        { id: "harness-cli", deps: [dep("used", null), dep("builder", "build"), dep("tester", "dev")] },
        { id: "used", deps: [dep("deep", null), dep("used", null)] },
        ...["deep", "builder", "tester"].map((id) => ({ id, deps: [] })),
      ],
    },
  };
  assert.deepEqual(
    shippedCrates(metadata).map((crate) => crate.name),
    ["used", "deep"],
  );
});

test("the program and all packages have the same version", () => {
  const version = cargoVersion(repository);
  for (const file of ["package.json", "web/package.json", "bridge/claude/package.json"]) {
    for (const path of [file, file.replace("package.json", "package-lock.json")]) {
      assert.equal(JSON.parse(readFileSync(join(repository, path), "utf8")).version, version, path);
    }
  }
});

test("the text of a release is the part of its version in both change logs", (t) => {
  const log = (text) =>
    `# Changes\n\n## Unreleased\n\n- later\n\n## [1.2.0] - 2027-01-01\n\n### Added\n\n- ${text}\n\n## 1.1.0\n\n- old\n`;
  const files = {
    "Cargo.toml": '[workspace.package]\nversion = "1.2.0"\n',
    "CHANGELOG.md": log("new"),
    "CHANGELOG.zh-CN.md": log("新"),
  };
  assert.equal(notes(directory(t, files), "v1.2.0"), "### Added\n\n- new\n\n---\n\n### Added\n\n- 新");
  assert.equal(section(log("new"), "1.1.0"), "- old");
  assert.throws(() => notes(directory(t, files), "v1.1.0"), /the tag is v1\.1\.0/);
  assert.throws(
    () => notes(directory(t, { ...files, "CHANGELOG.zh-CN.md": "## 1.2.0\n\n## 1.1.0\n\n- 旧\n" }), "v1.2.0"),
    /CHANGELOG\.zh-CN\.md says nothing/,
  );
});
