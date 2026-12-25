// The settings that every turn starts with, and the self-check: which of the SDK and the CLI this computer has.

import assert from "node:assert/strict";
import test from "node:test";
import { DEFAULT_CALL_TIMEOUT_MS } from "../../mcp/harness-tools.mjs";
import {
  buildCliArgs,
  buildDefaultCapabilities,
  buildSdkOptions,
  CLAUDE_FIXED_OVERHEAD,
  LEAN_CLI_BASELINE,
  LEAN_ENV,
  LEAN_SDK_BASELINE,
} from "../launch-options.mjs";
import {
  assertDirectExecutable,
  checkCliAvailability,
  checkSdkAvailability,
  resolveClaudeExecutable,
  runSelfCheck,
} from "../selfcheck.mjs";
import { ClaudeBridgeSession } from "../session.mjs";
import { SessionState } from "../states.mjs";

test("an inherited MCP_TOOL_TIMEOUT cannot cut a Harness tool call short", (t) => {
  const inherited = process.env.MCP_TOOL_TIMEOUT;
  t.after(() => {
    if (inherited === undefined) delete process.env.MCP_TOOL_TIMEOUT;
    else process.env.MCP_TOOL_TIMEOUT = inherited;
  });
  process.env.MCP_TOOL_TIMEOUT = "60000";
  // The CLI treats it as a hard cap per call that progress does not extend.
  assert.ok(Number(buildSdkOptions({ cwd: "/tmp/fake-work" }).env.MCP_TOOL_TIMEOUT) >= DEFAULT_CALL_TIMEOUT_MS);
});

test("baseline_constants_match_spec_6_1_for_sdk_and_cli", () => {
  assert.equal(LEAN_ENV.CLAUDE_CODE_DISABLE_CLAUDE_MDS, "1");
  assert.equal(LEAN_ENV.CLAUDE_CODE_DISABLE_AUTO_MEMORY, "1");
  assert.equal(LEAN_ENV.CLAUDE_CODE_DISABLE_ATTACHMENTS, "1");
  assert.equal(LEAN_ENV.CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS, "1");
  // The description of run_code is longer than the limit of the SDK (4096), which would cut its rules and examples.
  assert.ok(Number(LEAN_ENV.CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH) >= 8192);
  assert.equal(LEAN_ENV.CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT, "0");

  assert.equal(CLAUDE_FIXED_OVERHEAD.firstTurnFixedPrefixTokens, 870);
  assert.equal(CLAUDE_FIXED_OVERHEAD.resumeFixedDeltaTokens, 620);
  assert.equal(CLAUDE_FIXED_OVERHEAD.cacheTtlSecs, 3600);

  assert.deepEqual(LEAN_SDK_BASELINE.tools, []);
  assert.deepEqual(LEAN_SDK_BASELINE.skills, []);
  assert.deepEqual(LEAN_SDK_BASELINE.settingSources, ["project"]);
  assert.equal(LEAN_SDK_BASELINE.strictMcpConfig, true);
  assert.equal(LEAN_SDK_BASELINE.permissionMode, "dontAsk");
  assert.deepEqual(LEAN_SDK_BASELINE.allowedTools, ["mcp__harness__*"]);

  const sdkOpts = buildSdkOptions({
    cwd: "/tmp/fake-work",
    model: "haiku",
    resume: "sid-1",
    resumeSessionAt: "uuid-1",
    pathToClaudeCodeExecutable: "/path/to/claude.exe",
  });
  assert.deepEqual(sdkOpts.tools, []);
  assert.deepEqual(sdkOpts.skills, []);
  assert.deepEqual(sdkOpts.settingSources, ["project"]);
  assert.equal(sdkOpts.strictMcpConfig, true);
  assert.equal(sdkOpts.permissionMode, "dontAsk");
  assert.deepEqual(sdkOpts.allowedTools, ["mcp__harness__*"]);
  assert.equal(sdkOpts.pathToClaudeCodeExecutable, "/path/to/claude.exe");

  const cliArgs = buildCliArgs({
    model: "haiku",
    mcpConfigPath: "/tmp/empty-mcp.json",
    resume: "sid-1",
    resumeSessionAt: "uuid-1",
  });
  assert.ok(LEAN_CLI_BASELINE.includes("--strict-mcp-config"));
  assert.ok(cliArgs.includes("--tools") && cliArgs[cliArgs.indexOf("--tools") + 1] === "");
  assert.equal(cliArgs[cliArgs.indexOf("--setting-sources") + 1], "project");
  assert.equal(cliArgs[cliArgs.indexOf("--permission-mode") + 1], "dontAsk");
  assert.equal(cliArgs[cliArgs.indexOf("--allowedTools") + 1], "mcp__harness__*");
  assert.equal(cliArgs[cliArgs.indexOf("--resume") + 1], "sid-1");
  assert.equal(cliArgs[cliArgs.indexOf("--resume-session-at") + 1], "uuid-1");

  // Off until the host turns it on
  const caps = buildDefaultCapabilities();
  assert.equal(caps.can_strip_thinking_in_window, false);
  assert.equal(caps.can_tail_strip_thinking, false);
  assert.equal(caps.thinking_counts_in_later_input, true);
  assert.equal(caps.rewind_available, false);
  assert.equal(caps.cache_ttl_secs, 3600);
});

test("selfcheck_real_sdk_resolves_without_package_exports_error", async () => {
  const sdkRes = await checkSdkAvailability();
  assert.equal(sdkRes.available, true);
  assert.ok(sdkRes.version, `expected real SDK version, got ${sdkRes.version}`);
  assert.equal(sdkRes.resume_session_at_supported, true);
  assert.equal(sdkRes.error, null);
});

test("selfcheck_both_sdk_and_cli_pass", async () => {
  const res = await runSelfCheck({
    sdkModuleLoader: async () => ({ query: () => {} }),
    sdkInspector: async () => ({ available: true, version: "0.3.325", resume_session_at_supported: true }),
    cliExecutable: "C:/fake/claude.exe",
    cliRunner: async (_exe, args) => {
      if (args.includes("--version")) return { code: 0, stdout: "2.1.319 (Claude Code)\n", stderr: "" };
      if (args.includes("--resume-session-at"))
        return { code: 1, stdout: "", stderr: "Error: --resume-session-at requires --resume\n" };
      return { code: 1, stdout: "", stderr: "unexpected" };
    },
  });

  assert.equal(res.sdk.available, true);
  assert.equal(res.sdk.resume_session_at_supported, true);
  assert.equal(res.cli.version, "2.1.319");
  assert.equal(res.cli.resume_session_at_supported, true);
  assert.equal(res.rewind_available, true);
  assert.equal(res.preferred_transport, "sdk");
  assert.equal(res.warnings.length, 0);
});

test("selfcheck_sdk_missing_falls_back_to_cli_with_warning", async () => {
  const res = await runSelfCheck({
    sdkModuleLoader: async () => {
      throw new Error("Cannot find package @anthropic-ai/claude-agent-sdk");
    },
    cliExecutable: "C:/fake/claude.exe",
    cliRunner: async (_exe, args) => {
      if (args.includes("--version")) return { code: 0, stdout: "2.1.319 (Claude Code)", stderr: "" };
      if (args.includes("--resume-session-at"))
        return { code: 1, stdout: "", stderr: "Error: --resume-session-at requires --resume" };
      return { code: 1, stdout: "", stderr: "" };
    },
  });

  assert.equal(res.sdk.available, false);
  assert.equal(res.cli.resume_session_at_supported, true);
  assert.equal(res.rewind_available, true);
  assert.equal(res.preferred_transport, "cli");
  assert.ok(res.warnings.some((w) => w.code === "SDK_UNAVAILABLE_OR_NO_REWIND"));
});

test("a Node.js that is too old is named instead of failing in the first turn", async () => {
  const report = await runSelfCheck({
    nodeVersion: "20.19.5",
    sdkModuleLoader: () => assert.fail("the SDK is not loaded"),
    cliRunner: () => assert.fail("no CLI is started"),
  });

  assert.equal(report.preferred_transport, "none");
  assert.deepEqual([report.sdk.available, report.cli.available, report.rewind_available], [false, false, false]);
  assert.match(report.sdk.error, /needs Node\.js 22\.18 or later, this is 20\.19\.5/);
});

test("selfcheck_both_fail_sets_rewind_unavailable_and_warns", async () => {
  const res = await runSelfCheck({
    sdkModuleLoader: async () => ({ query: () => {} }),
    sdkInspector: async () => ({
      available: true,
      version: "0.1.0",
      resume_session_at_supported: false,
      error: "no resumeSessionAt",
    }),
    cliExecutable: "C:/fake/claude.exe",
    cliRunner: async (_exe, args) => {
      if (args.includes("--version")) return { code: 0, stdout: "1.0.0", stderr: "" };
      return { code: 1, stdout: "", stderr: "error: unknown option '--resume-session-at'" };
    },
  });

  assert.equal(res.rewind_available, false);
  assert.ok(res.warnings.some((w) => w.code === "REWIND_UNAVAILABLE_DEGRADED"));
});

test("selfcheck_cli_probe_injects_lean_env_and_isolation_flags", async () => {
  const seenCalls = [];
  const res = await checkCliAvailability({
    cliExecutable: "C:/fake/claude.exe",
    cliRunner: async (exe, args, opts) => {
      seenCalls.push({ exe, args, opts });
      if (args.includes("--version")) return { code: 0, stdout: "2.1.319", stderr: "" };
      // Exit code 0 without the text about --resume: the CLI may have run the prompt.
      return { code: 0, stdout: "", stderr: "" };
    },
  });

  assert.equal(seenCalls.length, 2);
  const probeCall = seenCalls[1];
  assert.ok(probeCall.args.includes("--strict-mcp-config"));
  assert.ok(probeCall.args.includes("--disable-slash-commands"));
  assert.ok(probeCall.args.includes("--no-chrome"));
  assert.equal(probeCall.args[probeCall.args.indexOf("--setting-sources") + 1], "project");
  assert.equal(probeCall.opts.env.CLAUDE_CODE_DISABLE_AUTO_MEMORY, LEAN_ENV.CLAUDE_CODE_DISABLE_AUTO_MEMORY);
  // That does not count as support.
  assert.equal(res.resume_session_at_supported, false);
});

test("selfcheck_rejects_cmd_wrapper_and_cli_args_rejects_flag_injection", () => {
  if (process.platform === "win32") {
    assert.throws(
      () => resolveClaudeExecutable("Z:/nonexistent-dir/claude.cmd"),
      (err) => err.code === "UNSAFE_EXECUTABLE",
    );
    assert.throws(
      () => assertDirectExecutable("Z:/nonexistent-dir/claude.bat"),
      (err) => err.code === "UNSAFE_EXECUTABLE",
    );
  }
  assert.throws(
    () => buildCliArgs({ resume: "--dangerously-skip-permissions" }),
    (err) => err.code === "INVALID_ARGUMENT",
  );
  assert.throws(
    () => buildCliArgs({ resumeSessionAt: "bad uuid & calc" }),
    (err) => err.code === "INVALID_ARGUMENT",
  );
  assert.throws(
    () => buildCliArgs({ extraArgs: ["--permission-mode", "bypassPermissions"] }),
    (err) => err.code === "INVALID_ARGUMENT",
  );
});

test("selfcheck_windows_shim_without_exe_keeps_sdk_working_without_constructor_throw", async () => {
  if (process.platform !== "win32") return;
  const sdkCalls = [];
  const warnings = [];

  // A .cmd shim without its claude.exe must not stop the session from being created.
  const s = new ClaudeBridgeSession({
    cliExecutable: "Z:/nonexistent-dir/claude.cmd",
    emitEvent: (ev) => {
      if (ev.event === "warning") warnings.push(ev);
    },
    sdkModuleLoader: async () => ({ query: () => {} }),
    sdkInspector: async () => ({ available: true, version: "0.3.325", resume_session_at_supported: true }),
    sdkQuery: ({ prompt, options }) => {
      sdkCalls.push({ prompt, options });
      return (async function* () {
        yield { type: "system", subtype: "init", session_id: "s-shim-sdk" };
        yield { type: "result", subtype: "success", session_id: "s-shim-sdk", result: "ok", is_error: false };
      })();
    },
  });

  const initRes = await s.initialize();
  assert.equal(initRes.state, SessionState.IDLE);
  assert.equal(initRes.selfcheck.cli.available, false);
  assert.equal(initRes.selfcheck.sdk.available, true);
  assert.equal(initRes.preferred_transport, "sdk");
  assert.equal(initRes.capabilities.rewind_available, true);
  assert.ok(warnings.some((w) => w.data.code === "CLI_UNAVAILABLE_OR_NO_REWIND"));

  // The SDK uses its own executable; it does not get the path of the shim.
  const t = await s.sendTurn({ prompt: "hi via sdk" });
  await t.completion;
  assert.equal(sdkCalls.length, 1);
  assert.equal(sdkCalls[0].options.pathToClaudeCodeExecutable, undefined);
  await s.stop();
});
