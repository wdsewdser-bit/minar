// Keeps the prompt cache of an idle conversation alive: the next turn then pays for a cache read, not for a new cache.

import {
  cacheOptionFingerprint,
  mcpScriptDigest,
  nativeCachePrefix,
  openCacheCatalog,
  recoverCatalog,
  recoverSystem,
  systemDigest,
} from "./cache-baseline.mjs";
import { INTERACTIVE } from "./channel.mjs";
import { BridgeError } from "./errors.mjs";
import { buildSdkOptions, LEAN_SDK_BASELINE, queryEnv } from "./launch-options.mjs";
import { SessionState } from "./states.mjs";

export class CacheKeepalive {
  #session;
  #quota;
  #loadQuery;
  #executable;
  #isReading;
  #options = null; // of the last turn, exactly as the SDK got them
  #restored = null; // tools and servers of the last turn of an earlier bridge
  #cost = 0;
  #modelUsage = {};
  #probe = null;

  constructor(session, { quota, loadQuery, executable, isReading }) {
    this.#session = session;
    this.#quota = quota;
    this.#loadQuery = loadQuery;
    this.#executable = executable;
    this.#isReading = isReading;
  }

  get running() {
    return Boolean(this.#probe);
  }

  get hasOptions() {
    return Boolean(this.#options);
  }

  /** A real turn waits for the fork to end completely. */
  async settled() {
    await this.#probe?.catch(() => {});
  }

  forget() {
    this.#options = null;
    this.#restored = null;
  }

  remember(options) {
    this.#options = options;
  }

  recordResult(result) {
    this.#cost = result.total_cost_usd ?? 0;
    this.#modelUsage = result.modelUsage ?? {};
  }

  /** What a later bridge needs to send the same request prefix again. Null unless the last turn completed. */
  async baseline({ transcript_path } = {}) {
    const options = this.#options;
    if (
      this.#session.channel === INTERACTIVE ||
      !options ||
      this.#session.state !== SessionState.IDLE ||
      !this.#session.lastTurnSummary?.cache_baseline_available ||
      !this.#session.sessionId
    )
      return null;
    const { shape, fingerprint } = await nativeCachePrefix(transcript_path, this.#session.sessionId, options.model);
    const system_digest = systemDigest(options.systemPrompt);
    recoverSystem(shape, system_digest);
    const servers = Object.entries(options.mcpServers).map(([name, cfg]) => ({
      name,
      always_load: cfg.alwaysLoad === true,
    }));
    recoverCatalog(shape, servers);
    const scripts = Object.values(options.mcpServers).map((cfg) => cfg.args?.length === 1 && cfg.args[0]);
    if (scripts.some((script) => !script || script !== scripts[0]))
      throw new BridgeError("KEEPALIVE_PREFIX_CHANGED", "Unknown MCP shim configuration");
    const mcp_digest = scripts.length ? mcpScriptDigest(scripts[0]) : null;
    const ttl = options.env.CLAUDE_CODE_PROMPT_CACHE_TTL;
    return {
      model: options.model,
      effort: options.effort,
      max_thinking_tokens: options.maxThinkingTokens,
      ttl: ttl === "1h" || ttl === "5m" ? ttl : null,
      servers,
      mcp_digest,
      system_digest,
      transcript_digest: fingerprint,
      options_digest: cacheOptionFingerprint(options, this.#session.channel, this.#session.selfcheck),
    };
  }

  /** Rebuilds the options of the last turn of an earlier bridge, or refuses when anything differs. */
  async restore({ transcript_path, recipe, mcp_script }) {
    if (
      this.#session.channel === INTERACTIVE ||
      this.#session.state !== SessionState.IDLE ||
      !this.#session.sessionId ||
      this.#session.lastTurnSummary
    ) {
      throw new BridgeError("KEEPALIVE_PREFIX_CHANGED", "Cannot restore a cache baseline into an active bridge");
    }
    const { shape, fingerprint } = await nativeCachePrefix(transcript_path, this.#session.sessionId, recipe.model);
    const systemPrompt = recoverSystem(shape, recipe.system_digest);
    const tools = recoverCatalog(shape, recipe.servers);
    const allowedTools = [
      ...LEAN_SDK_BASELINE.allowedTools,
      ...recipe.servers.filter((s) => s.name !== "harness").map((s) => "mcp__" + s.name + "__*"),
    ];
    // The stored recipe does not say whether the turn had a window controller, so try both real-turn forms.
    const candidates = [true, false].map((windowControl) =>
      buildSdkOptions({
        cwd: this.#session.cwd,
        model: recipe.model,
        systemPrompt,
        allowedTools,
        effort: recipe.effort,
        maxThinkingTokens: recipe.max_thinking_tokens,
        channel: this.#session.channel,
        pathToClaudeCodeExecutable: this.#executable(),
        env: queryEnv(this.#session.env, recipe.ttl && { CLAUDE_CODE_PROMPT_CACHE_TTL: recipe.ttl }, windowControl),
      }),
    );
    if (fingerprint !== recipe.transcript_digest) {
      throw new BridgeError("KEEPALIVE_PREFIX_CHANGED", "Claude native transcript changed");
    }
    if (recipe.servers.length && mcpScriptDigest(mcp_script) !== recipe.mcp_digest) {
      throw new BridgeError("KEEPALIVE_PREFIX_CHANGED", "Claude MCP shim changed");
    }
    const options = candidates.find(
      (o) => cacheOptionFingerprint(o, this.#session.channel, this.#session.selfcheck) === recipe.options_digest,
    );
    if (!options) throw new BridgeError("KEEPALIVE_PREFIX_CHANGED", "Claude SDK configuration changed");
    this.#options = options;
    this.#restored = { tools, servers: recipe.servers, script: mcp_script };
    return { restored: true };
  }

  /** Sends the same prefix once more in a fork that leaves no trace, so that the cache of the provider lives on. */
  async keepalive({ timeout_ms = 60000 } = {}) {
    if (this.#session.channel === INTERACTIVE)
      throw new BridgeError(
        "PTY_KEEPALIVE_UNAVAILABLE",
        "Interactive Claude CLI has no verified ephemeral fork; keepalive is unavailable",
      );
    if (this.#probe) throw new BridgeError("KEEPALIVE_BUSY", "A keepalive is already running");
    if (this.#quota.draining) await this.#quota.settle(Math.min(2500, Math.max(0, Number(timeout_ms) || 60000)));
    if (this.#probe) throw new BridgeError("KEEPALIVE_BUSY", "A keepalive is already running");
    if (
      this.#session.state !== SessionState.IDLE ||
      this.#isReading() ||
      this.#quota.draining ||
      !this.#options ||
      !this.#session.sessionId ||
      (!this.#restored && !this.#session.lastTurnSummary?.cache_baseline_available)
    ) {
      throw new BridgeError("KEEPALIVE_NO_BASELINE", "An idle completed SDK turn is required");
    }
    const run = async () => {
      const queryFn = await this.#loadQuery();
      const abortController = new AbortController();
      // No new configuration path: same real-turn options; only isolation and lifecycle differ.
      const catalog =
        this.#restored && (await openCacheCatalog(this.#restored.tools, this.#restored.servers, this.#restored.script));
      const options = {
        ...this.#options,
        resume: this.#session.sessionId,
        resumeSessionAt: undefined,
        ...(catalog && { mcpServers: catalog.mcpServers }),
        forkSession: true,
        persistSession: false,
        abortController,
        env: {
          ...this.#options.env,
          CLAUDE_CODE_MAX_OUTPUT_TOKENS: String(Math.max(4, (this.#options.maxThinkingTokens ?? 0) + 1)),
        },
      };
      const timer = setTimeout(() => abortController.abort(), Math.min(120000, Math.max(1000, timeout_ms)));
      let q;
      try {
        q = queryFn({ prompt: "Reply with OK only.", options });
        let usage = null,
          cost = null,
          result = null;
        let truncated = false;
        try {
          for await (const msg of q) {
            if (msg?.type === "assistant" && msg.message?.usage) usage = msg.message.usage;
            if (msg?.type === "result") {
              result = msg;
              cost =
                !this.#restored && typeof msg.total_cost_usd === "number"
                  ? Math.max(0, msg.total_cost_usd - this.#cost)
                  : null;
              usage = msg.usage ?? usage;
            }
          }
        } catch (err) {
          // SDK turns max_tokens termination into an exception at a one-token cap.
          // A reported assistant usage proves the request completed; never retry it.
          if (usage && /response exceeded the \d+ output token maximum/.test(err.message)) truncated = true;
          else throw err;
        }
        if ((!result || result.is_error) && !truncated)
          throw new BridgeError("KEEPALIVE_FAILED", "Ephemeral query failed or ended without result");
        // These messages never go to the session: they change no session ID, no anchor and no history of the page.
        const modelUsage = {};
        for (const [model, current] of Object.entries(result?.modelUsage ?? {})) {
          const previous = this.#modelUsage[model] ?? {};
          modelUsage[model] = Object.fromEntries(
            Object.entries(current).map(([k, v]) => [
              k,
              typeof v === "number" &&
              /^(inputTokens|outputTokens|thinkingTokens|cacheReadInputTokens|cacheCreationInputTokens|cacheCreationEphemeral5mInputTokens|cacheCreationEphemeral1hInputTokens|costUSD|webSearchRequests)$/.test(
                k,
              )
                ? Math.max(0, v - (previous[k] ?? 0))
                : v,
            ]),
          );
        }
        return {
          usage,
          cost_usd: cost,
          model_usage: modelUsage,
          output_truncated: truncated,
          max_output_tokens: Number(options.env.CLAUDE_CODE_MAX_OUTPUT_TOKENS),
        };
      } finally {
        clearTimeout(timer);
        try {
          q?.close?.();
        } finally {
          catalog?.close();
        }
      }
    };
    this.#probe = run();
    try {
      return await this.#probe;
    } finally {
      this.#probe = null;
    }
  }
}
