// Which Claude CLI the bridge starts, and how often its self-check does so.
import assert from "node:assert/strict";
import fs from "node:fs";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { resolveClaudeExecutable, runSelfCheck } from "../selfcheck.mjs";

const require = createRequire(import.meta.url);
const windows = process.platform === "win32";
const posixOnly = { skip: windows && "uses a shell script as the claude command" };
const windowsOnly = { skip: !windows && "npm wrappers and .exe names exist on Windows only" };

// Gives the test empty directories and an environment in which no Claude CLI is installed.
function isolate(t, ...names) {
  const root = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), "claude-executable-")));
  const dirs = names.map((name) => path.join(root, name));
  for (const dir of dirs) fs.mkdirSync(dir);
  const changes = {
    PATH: "",
    APPDATA: path.join(root, "appdata"),
    HARNESS_HOME: path.join(root, "home"),
    HOME: path.join(root, "home"),
    USERPROFILE: path.join(root, "home"),
    CLAUDE_EXE: undefined,
    HARNESS_CLAUDE_CHANNEL: undefined,
  };
  const set = (values) => {
    for (const [key, value] of Object.entries(values)) {
      if (value === undefined) delete process.env[key];
      else process.env[key] = value;
    }
  };
  const saved = Object.fromEntries(Object.keys(changes).map((key) => [key, process.env[key]]));
  t.after(() => {
    set(saved);
    fs.rmSync(root, { recursive: true });
  });
  set(changes);
  return dirs;
}

test("a program in the workspace is never started as the Claude CLI", async (t) => {
  const [workspace] = isolate(t, "workspace");
  const program = path.join(workspace, windows ? "claude.exe" : "claude");
  fs.writeFileSync(program, "", { mode: 0o700 });
  process.env.PATH = [".", "", "relative"].join(path.delimiter);
  const started = [];

  await runSelfCheck({
    cwd: workspace,
    cliRunner: async (executable) => {
      started.push(executable);
      return { code: 0, stdout: "2.1.0", stderr: "" };
    },
  });

  for (const executable of started) {
    assert.ok(path.isAbsolute(executable), `${executable} would be searched in the workspace`);
    assert.notEqual(executable, program);
  }
  assert.equal(resolveClaudeExecutable("no-such-command"), null);
});

const bundled =
  path.dirname(require.resolve("@anthropic-ai/claude-agent-sdk")) + `-${process.platform}-${process.arch}`;
const program = path.join(bundled, windows ? "claude.exe" : "claude");
const installed = !windows && ["/opt/homebrew/bin/claude", "/usr/local/bin/claude"].find((file) => fs.existsSync(file));

test("without an installed CLI the one of the Agent SDK is used, but not for the interactive channel", {
  skip: installed ? `${installed} exists` : !fs.existsSync(program) && "the SDK is installed without its CLI",
}, (t) => {
  isolate(t);
  assert.equal(resolveClaudeExecutable(), program);
  assert.equal(resolveClaudeExecutable(null, true), null);
});

test("claude is found where its installer puts it, also when PATH does not name that directory", (t) => {
  isolate(t, "home");
  const file = path.join(process.env.HOME, ".local", "bin", windows ? "claude.exe" : "claude");
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, "", { mode: 0o700 });
  assert.equal(resolveClaudeExecutable(), file);
});

test("the claude command is the first one on PATH that can be run", posixOnly, (t) => {
  const [first, second] = isolate(t, "first", "second");
  fs.writeFileSync(path.join(first, "claude"), "not a program", { mode: 0o600 });
  fs.writeFileSync(path.join(second, "claude"), "#!/bin/sh\n", { mode: 0o700 });
  process.env.PATH = [first, second].join(path.delimiter);

  assert.equal(resolveClaudeExecutable(), path.join(second, "claude"));
  assert.equal(resolveClaudeExecutable("./claude"), "./claude", "a path is used as given");
});

test("npm's claude package is started instead of its wrapper script", windowsOnly, (t) => {
  const [bin] = isolate(t, "bin");
  const packaged = path.join(bin, "node_modules", "@anthropic-ai", "claude-code", "bin", "claude.exe");
  fs.mkdirSync(path.dirname(packaged), { recursive: true });
  for (const file of [packaged, path.join(bin, "claude.cmd"), path.join(bin, "claude-beta.exe")])
    fs.writeFileSync(file, "");
  process.env.PATH = bin;

  assert.equal(resolveClaudeExecutable(), packaged);
  assert.equal(resolveClaudeExecutable("claude.cmd"), packaged);
  assert.equal(resolveClaudeExecutable(path.join(bin, "claude.cmd")), packaged);
  assert.equal(resolveClaudeExecutable("claude-beta"), path.join(bin, "claude-beta.exe"));
});

test("a second self-check answers from its cache until the CLI changes", posixOnly, async (t) => {
  const [bin] = isolate(t, "bin");
  const command = path.join(bin, "claude");
  const log = path.join(bin, "calls.log");
  fs.writeFileSync(
    command,
    `#!/bin/sh
echo "$1" >> "${log}"
if [ "$1" = "--version" ]; then echo "2.1.0 (Claude Code)"; exit 0; fi
echo "Error: --resume-session-at requires --resume" >&2
exit 1
`,
    { mode: 0o700 },
  );
  process.env.PATH = bin;
  const calls = () => fs.readFileSync(log, "utf8").trim().split("\n");

  const first = await runSelfCheck();
  assert.deepEqual(first.warnings, []);
  assert.deepEqual(calls(), ["--version", "-p"]);

  assert.deepEqual(await runSelfCheck(), first);
  assert.deepEqual(calls(), ["--version", "-p"], "the CLI was not started again");

  fs.appendFileSync(command, "# updated\n");
  await runSelfCheck();
  assert.equal(calls().length, 4, "a changed CLI is checked again");
});
