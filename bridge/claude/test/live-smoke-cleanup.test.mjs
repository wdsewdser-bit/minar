import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { computeClaudeProjectSlug, createSmokeCleanup, withDefaultClaudeLogin } from "./live-smoke-helpers.mjs";

function fixture(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "bridge-cleanup-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const home = path.join(root, "home");
  const cwd = path.join(root, "project-a");
  const otherCwd = path.join(root, "project_a");
  const configDir = path.join(home, ".claude");
  const projectDir = path.join(configDir, "projects", computeClaudeProjectSlug(cwd));
  fs.mkdirSync(projectDir, { recursive: true });
  const transcript = (id, owner = cwd) => {
    const file = path.join(projectDir, id + ".jsonl");
    fs.writeFileSync(file, JSON.stringify({ cwd: owner, sessionId: id }) + "\n");
    return file;
  };
  const output = (cleanup, id) =>
    cleanup.recordOutput({ event: "stream_message", data: { type: "system", session_id: id } });
  return { home, cwd, otherCwd, configDir, projectDir, transcript, output };
}

test("live_smoke_login_removes_config_override_and_api_key_and_restores_even_on_error", async (t) => {
  const f = fixture(t);
  const env = { CLAUDE_CONFIG_DIR: "different-auth", ANTHROPIC_API_KEY: "secret", OTHER: "keep" };
  await assert.rejects(
    withDefaultClaudeLogin(
      async ({ configDir, env: childEnv }) => {
        assert.equal(configDir, f.configDir);
        for (const key of ["CLAUDE_CONFIG_DIR", "ANTHROPIC_API_KEY"]) {
          assert.equal(Object.hasOwn(childEnv, key), false);
          assert.equal(Object.hasOwn(env, key), false);
        }
        assert.equal(childEnv.OTHER, "keep");
        const cleanup = createSmokeCleanup({ cwd: f.cwd, configDir });
        assert.equal(cleanup.projectDir, f.projectDir);
        throw new Error("deliberate");
      },
      { env, home: f.home },
    ),
    /deliberate/,
  );
  assert.deepEqual(env, { CLAUDE_CONFIG_DIR: "different-auth", ANTHROPIC_API_KEY: "secret", OTHER: "keep" });
  const emptyEnv = {};
  await withDefaultClaudeLogin(async () => {}, { env: emptyEnv, home: f.home });
  assert.deepEqual(emptyEnv, {});
});

test("live_smoke_slug_collision_preserves_other_project_files_and_preexisting_artifacts", (t) => {
  const f = fixture(t);
  assert.equal(computeClaudeProjectSlug(f.cwd), computeClaudeProjectSlug(f.otherCwd));
  const old = f.transcript("old-session", f.otherCwd);
  const preexisting = f.transcript("preexisting-same-cwd");
  const oldContents = fs.readFileSync(old, "utf8");
  const keepDir = path.join(f.projectDir, "old-session");
  fs.mkdirSync(keepDir);
  fs.writeFileSync(path.join(keepDir, "subagent.jsonl"), "keep");
  const artifacts = createSmokeCleanup({ cwd: f.cwd, configDir: f.configDir });
  const own = f.transcript("new-session");
  const ownDir = path.join(f.projectDir, "new-session");
  fs.mkdirSync(ownDir);
  fs.writeFileSync(path.join(ownDir, "subagent.jsonl"), "owned");
  const collided = f.transcript("new-other-session", f.otherCwd);
  for (const id of ["new-session", "new-other-session", "old-session", "preexisting-same-cwd"]) f.output(artifacts, id);
  artifacts.cleanup();
  assert.equal(fs.existsSync(own), false);
  assert.equal(fs.existsSync(ownDir), false);
  for (const file of [old, preexisting, collided, path.join(keepDir, "subagent.jsonl")])
    assert.ok(fs.existsSync(file), file);
  assert.equal(fs.readFileSync(old, "utf8"), oldContents);
  assert.ok(fs.existsSync(f.projectDir));
});

test("live_smoke_cleanup_requires_output_id_exact_cwd_and_valid_owned_transcript", (t) => {
  const f = fixture(t);
  const artifacts = createSmokeCleanup({ cwd: f.cwd, configDir: f.configDir });
  const unknown = f.transcript("not-in-output");
  artifacts.recordOutput({ event: "warning", data: { session_id: "not-in-output" } });
  const noCwd = f.transcript("no-cwd");
  fs.writeFileSync(noCwd, "{}\n");
  const mixed = f.transcript("mixed");
  fs.appendFileSync(mixed, JSON.stringify({ cwd: f.otherCwd }) + "\n");
  const malformed = f.transcript("malformed");
  fs.appendFileSync(malformed, "{");
  const wrongId = f.transcript("wrong-id");
  fs.writeFileSync(wrongId, JSON.stringify({ cwd: f.cwd, sessionId: "somebody-else" }) + "\n");
  for (const id of ["no-cwd", "mixed", "malformed", "wrong-id", "../escape"]) f.output(artifacts, id);
  artifacts.cleanup();
  for (const file of [unknown, noCwd, mixed, malformed, wrongId]) assert.ok(fs.existsSync(file), file);
});

test("live_smoke_cleanup_removes_slug_only_when_own_artifacts_leave_it_empty", (t) => {
  const f = fixture(t);
  const artifacts = createSmokeCleanup({ cwd: f.cwd, configDir: f.configDir });
  f.transcript("only-session");
  f.output(artifacts, "only-session");
  artifacts.cleanup();
  artifacts.cleanup();
  assert.equal(fs.existsSync(f.projectDir), false);
  assert.ok(fs.existsSync(path.dirname(f.projectDir)));
});
