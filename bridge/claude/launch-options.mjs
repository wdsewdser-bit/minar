// What every Claude process of the Harness is started with: environment, SDK options and command line.

import { claudeChannel, claudeProcessEnv, INTERACTIVE } from "./channel.mjs";
import { BridgeError } from "./errors.mjs";

export const LEAN_ENV = Object.freeze({
  CLAUDE_CODE_DISABLE_CLAUDE_MDS: "1",
  CLAUDE_CODE_DISABLE_AUTO_MEMORY: "1",
  CLAUDE_CODE_DISABLE_ATTACHMENTS: "1",
  CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS: "1",
  // The sessions of the Harness have titles of their own. Claude Code would ask a model for one in every new session.
  CLAUDE_CODE_DISABLE_TERMINAL_TITLE: "1",
  // The SDK truncates MCP tool descriptions at 4096 chars by default; run_code's own description is longer.
  CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH: "16384",
  // Long calls such as subagents send no progress, so the CLI would abort after 30 silent minutes; Harness owns timeouts (0 disables).
  CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT: "0",
  // An inherited MCP_TOOL_TIMEOUT is a hard cap per call that progress never extends; pin it to the MCP adapter's backstop.
  MCP_TOOL_TIMEOUT: "86400000",
});

export const LEAN_SDK_BASELINE = Object.freeze({
  tools: Object.freeze([]),
  skills: Object.freeze([]),
  settingSources: Object.freeze(["project"]),
  // After a reply that the safeguards stopped, the CLI would go on with another model and stay with it. The host tries
  // again with the model that the user has chosen (crates/runtime/src/actor/safety.rs).
  settings: Object.freeze({ switchModelsOnFlag: false }),
  settingsDelivery: "argv", // the other way needs Claude Code 2.1.327
  strictMcpConfig: true,
  permissionMode: "dontAsk",
  allowedTools: Object.freeze(["mcp__harness__*"]),
  extraArgs: Object.freeze({
    "disable-slash-commands": null,
    "no-chrome": null,
  }),
});

export const LEAN_CLI_BASELINE = Object.freeze([
  "--tools",
  "",
  "--disable-slash-commands",
  "--no-chrome",
  "--setting-sources",
  "project",
  "--strict-mcp-config",
  "--permission-mode",
  "dontAsk",
  "--allowedTools",
  "mcp__harness__*",
]);

export const CLAUDE_FIXED_OVERHEAD = Object.freeze({
  firstTurnFixedPrefixTokens: 870,
  resumeFixedDeltaTokens: 620,
  cacheTtlSecs: 3600,
});

const SAFE_ID_RE = /^[a-zA-Z0-9._:-]+$/;
const SAFE_MODEL_RE = /^[a-zA-Z0-9._:/-]+$/;
const PROTECTED_CLI_FLAGS = new Set([
  "--permission-mode",
  "--dangerously-skip-permissions",
  "--allow-dangerously-skip-permissions",
  "--allowedtools",
  "--allowed-tools",
  "--setting-sources",
  "--strict-mcp-config",
  "--tools",
]);

function assertSafeCliToken(name, value, pattern = SAFE_ID_RE) {
  if (typeof value !== "string" || value.length === 0 || value.startsWith("-") || !pattern.test(value)) {
    throw new BridgeError("INVALID_ARGUMENT", `Unsafe CLI parameter for ${name}: ${String(value)}`, {
      parameter: name,
    });
  }
}

export function buildDefaultCapabilities(overrides = {}) {
  return {
    supports_vision: true,
    supports_explicit_cache_breakpoints: false,
    lossless_thinking_switch: false,
    squash_strategy: "ResumeSessionAt",
    can_strip_thinking_in_window: false,
    can_tail_strip_thinking: false,
    rewind_available: false,
    cache_ttl_secs: CLAUDE_FIXED_OVERHEAD.cacheTtlSecs,
    thinking_text_available: "Never",
    thinking_counts_in_later_input: true,
    reports_cache_write: true,
    min_cacheable_prefix_tokens: 1024,
    ...overrides,
  };
}

// Real turns and restored keepalive forks take their extra env only from here; one missing name breaks the prefix fingerprint.
export const queryEnv = (base, extra, windowControl) => ({
  ...base,
  ...extra,
  ...(windowControl && { DISABLE_AUTO_COMPACT: "1" }),
});

// These models send the summary of a thought only when it is over. Titles come while they think.
const THINKS_IN_SILENCE = /^(?:claude-(?:opus|sonnet)-5-6|(?:opus|sonnet)$)/;
const TITLES_BETA = "thinking-display-titles-2026-12-01";

/**
 * Asks for titles in the place of summaries. Claude Code has no option for them yet; it documents these two variables
 * for a beta that it does not know. What the user has set in them stays, and his own way of thinking wins.
 */
function askForTitles(env) {
  let body;
  try {
    body = JSON.parse(env.CLAUDE_CODE_EXTRA_BODY || "{}");
  } catch {
    return;
  }
  if (body?.thinking || /^(?:1|true|yes|on)$/i.test(env.CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS ?? "")) return;
  env.ANTHROPIC_BETAS = [env.ANTHROPIC_BETAS, TITLES_BETA].filter(Boolean).join(",");
  env.CLAUDE_CODE_EXTRA_BODY = JSON.stringify({ ...body, thinking: { type: "adaptive", display: "titles" } });
}

export const asksForTitles = ({ env }) => Boolean(env.ANTHROPIC_BETAS?.includes(TITLES_BETA));

export function buildSdkOptions(overrides = {}) {
  const {
    cwd,
    model,
    systemPrompt,
    mcpServers = {},
    effort,
    maxThinkingTokens,
    resume,
    resumeSessionAt,
    pathToClaudeCodeExecutable,
    abortController,
    stderr,
    env = {},
    channel = claudeChannel(),
    allowedTools,
    extraArgs,
    titles = true, // false once the provider has refused them
    ...rest
  } = overrides;

  const mergedAllowedTools = allowedTools ? [...allowedTools] : [...LEAN_SDK_BASELINE.allowedTools];
  const opts = {
    cwd,
    tools: [...LEAN_SDK_BASELINE.tools],
    skills: [...LEAN_SDK_BASELINE.skills],
    settingSources: [...LEAN_SDK_BASELINE.settingSources],
    settings: { ...LEAN_SDK_BASELINE.settings },
    settingsDelivery: LEAN_SDK_BASELINE.settingsDelivery,
    strictMcpConfig: LEAN_SDK_BASELINE.strictMcpConfig,
    permissionMode: LEAN_SDK_BASELINE.permissionMode,
    allowedTools: mergedAllowedTools,
    mcpServers: { ...mcpServers },
    includePartialMessages: true,
    extraArgs: { ...LEAN_SDK_BASELINE.extraArgs, ...(extraArgs || {}) },
    env: claudeProcessEnv({ ...process.env, ...LEAN_ENV, ...env }, channel),
    ...rest,
  };

  // Harness explicitly pins TTL; a parent Code process may force 5m for its own requests.
  // Keep the real turn and ephemeral fork on the same requested cache tier.
  if (process.env.HARNESS_CLAUDE_API_KEY_MODE === "1") {
    if (!opts.env.ANTHROPIC_API_KEY) throw new Error("Claude API key mode requires a key");
    for (const name of [
      "CLAUDE_CODE_OAUTH_TOKEN",
      "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
      "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
      "ANTHROPIC_AUTH_TOKEN",
      "ANTHROPIC_BASE_URL",
      "CLAUDE_CODE_USE_BEDROCK",
      "CLAUDE_CODE_USE_VERTEX",
      "CLAUDE_CODE_USE_FOUNDRY",
      "ENABLE_PROMPT_CACHING_1H",
      "ENABLE_PROMPT_CACHING_1H_BEDROCK",
      "DISABLE_PROMPT_CACHING",
      "DISABLE_PROMPT_CACHING_OPUS",
      "DISABLE_PROMPT_CACHING_SONNET",
      "DISABLE_PROMPT_CACHING_HAIKU",
      "DISABLE_PROMPT_CACHING_FABLE",
      "CLAUDE_CODE_EXTRA_BODY",
    ])
      delete opts.env[name];
    Object.assign(opts.env, {
      CLAUDE_CODE_PROMPT_CACHE_TTL: "5m",
      CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL: "5m",
      CLAUDE_CODE_MESSAGES_PROMPT_CACHE_TTL: "5m",
      FORCE_PROMPT_CACHING_5M: "1",
    });
    // Let the Agent SDK select its supported entrypoint for API billing.
    delete opts.env.CLAUDE_CODE_ENTRYPOINT;
    // Do not load project credential helpers in this mode.
    opts.settingSources = [];
  } else if (opts.env.CLAUDE_CODE_PROMPT_CACHE_TTL === "1h") opts.env.FORCE_PROMPT_CACHING_5M = "0";
  if (model !== undefined && model !== null) opts.model = model;
  if (systemPrompt !== undefined && systemPrompt !== null) opts.systemPrompt = systemPrompt;
  if (effort !== undefined && effort !== null) opts.effort = effort;
  if (maxThinkingTokens !== undefined && maxThinkingTokens !== null) opts.maxThinkingTokens = maxThinkingTokens;
  // Non-interactive CC defaults to omitted: request public summaries, not hidden reasoning. The API refuses its
  // "highlights" outside of sessions that Anthropic hosts, which would leave no thinking at all.
  // extraArgs preserves the existing adaptive/budget semantics of maxThinkingTokens.
  const thinks = maxThinkingTokens !== 0;
  if (thinks) opts.extraArgs["thinking-display"] = "summarized";
  // The Harness gives a budget with every level. For these models Claude Code turns any budget into adaptive thinking.
  if (titles && thinks && channel !== INTERACTIVE && THINKS_IN_SILENCE.test(model)) askForTitles(opts.env);
  if (resume) opts.resume = resume;
  if (resumeSessionAt) opts.resumeSessionAt = resumeSessionAt;
  if (pathToClaudeCodeExecutable) opts.pathToClaudeCodeExecutable = pathToClaudeCodeExecutable;
  if (abortController) opts.abortController = abortController;
  if (stderr) opts.stderr = stderr;

  return opts;
}

export function buildCliArgs(overrides = {}) {
  const {
    model,
    systemPrompt,
    mcpConfigPath,
    effort,
    maxThinkingTokens,
    resume,
    resumeSessionAt,
    allowedTools,
    streamingInput = true,
    interactive = false,
    prompt = null,
    extraArgs = [],
  } = overrides;

  if (model !== undefined && model !== null) assertSafeCliToken("model", String(model), SAFE_MODEL_RE);
  if (resume !== undefined && resume !== null) assertSafeCliToken("resume", String(resume));
  if (resumeSessionAt !== undefined && resumeSessionAt !== null) {
    assertSafeCliToken("resumeSessionAt", String(resumeSessionAt));
  }
  if (mcpConfigPath !== undefined && mcpConfigPath !== null) {
    if (typeof mcpConfigPath !== "string" || mcpConfigPath.length === 0 || mcpConfigPath.startsWith("-")) {
      throw new BridgeError("INVALID_ARGUMENT", "Unsafe CLI parameter for mcpConfigPath");
    }
  }
  if (effort !== undefined && effort !== null) {
    const validEfforts = new Set(["low", "medium", "high", "xhigh", "max"]);
    const s = String(effort);
    if (!validEfforts.has(s) && !/^\d+$/.test(s)) {
      throw new BridgeError("INVALID_ARGUMENT", `Invalid effort level: ${s}`);
    }
  }

  const args = interactive ? [] : ["-p", "--output-format", "stream-json", "--verbose", "--include-partial-messages"];
  if (streamingInput && !interactive) {
    args.push("--input-format", "stream-json");
  }

  for (let i = 0; i < LEAN_CLI_BASELINE.length; i++) {
    const token = LEAN_CLI_BASELINE[i];
    if (interactive && token === "--setting-sources") {
      args.push(token, "");
      i++;
      continue;
    }
    if (token === "--allowedTools" && allowedTools) {
      args.push("--allowedTools", allowedTools.join(","));
      i++;
      continue;
    }
    args.push(token);
  }

  // The interactive channel writes a settings file of its own.
  if (!interactive) args.push("--settings", JSON.stringify(LEAN_SDK_BASELINE.settings));
  if (mcpConfigPath) args.push("--mcp-config", mcpConfigPath);
  if (model) args.push("--model", model);
  if (systemPrompt) args.push("--system-prompt", systemPrompt);
  if (effort !== undefined && effort !== null) args.push("--effort", String(effort));
  if (!interactive && maxThinkingTokens !== 0) args.push("--thinking-display", "summarized");
  if (maxThinkingTokens !== undefined && maxThinkingTokens !== null) {
    const num = Number(maxThinkingTokens);
    if (!Number.isInteger(num) || num < 0) {
      throw new BridgeError("INVALID_ARGUMENT", `Invalid maxThinkingTokens: ${maxThinkingTokens}`);
    }
    args.push("--max-thinking-tokens", String(num));
  }
  if (resume) args.push("--resume", resume);
  if (resumeSessionAt) args.push("--resume-session-at", resumeSessionAt);
  if (Array.isArray(extraArgs) && extraArgs.length > 0) {
    for (const item of extraArgs) {
      const s = String(item);
      const flagName = s.split("=")[0].toLowerCase();
      if (PROTECTED_CLI_FLAGS.has(flagName)) {
        throw new BridgeError("INVALID_ARGUMENT", `extraArgs cannot override baseline flag: ${flagName}`);
      }
      args.push(s);
    }
  }
  if (!interactive && !streamingInput && typeof prompt === "string") {
    args.push(prompt);
  }
  return args;
}
