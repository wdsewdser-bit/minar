// What a turn asks for, checked before it starts: a turn that is refused leaves the session as it was.

import { INTERACTIVE } from "./channel.mjs";
import { BridgeError } from "./errors.mjs";
import { preparePtyPrompt } from "./interactive-query.mjs";
import { LEAN_SDK_BASELINE } from "./launch-options.mjs";
import { hasRewindAnchor } from "./transcript.mjs";
import { validPrompt } from "./user-content.mjs";

/** The checked form of the parameters of `send_turn`. */
export function turnRequest(session, params) {
  const prompt = promptOf(session, params);
  const sessionId = params.session_id || session.sessionId;
  const resumeSessionAt = params.resume_session_at ?? null;
  if (resumeSessionAt) checkRewind(session, params, sessionId, resumeSessionAt);
  const transport = transportOf(session, params);
  checkTransport(session, params, transport, resumeSessionAt);
  const mcpServers = params.mcp_servers ?? session.mcpServers;
  return {
    transport,
    prompt,
    sessionId,
    resumeSessionAt,
    model: params.model ?? session.model,
    effort: params.effort,
    maxThinkingTokens: params.max_thinking_tokens,
    systemPrompt: params.system_prompt ?? session.systemPrompt,
    mcpServers,
    mcpConfigPath: params.mcp_config_path ?? session.mcpConfigPath,
    allowedTools: allowedToolsOf(mcpServers),
    streamingInput: Array.isArray(prompt) || (params.streaming_input ?? true),
    contextHandoff: params.context_handoff,
    inputBoundaryEndpoint: params.input_boundary_endpoint,
    teamUpdatesEndpoint: params.team_updates_endpoint,
    teamResume: params.team_resume === true,
    teamRoot: params.team_root === true,
    pollQuota: params.poll_quota !== false,
    quotaRunId: params.poll_quota === true && typeof params.quota_run_id === "string" ? params.quota_run_id : null,
    env: params.env,
  };
}

function promptOf(session, params) {
  let prompt = params.prompt;
  if (session.channel === INTERACTIVE) {
    checkInteractive(session, params);
    prompt = preparePtyPrompt(prompt);
  }
  if (!validPrompt(prompt)) {
    throw new BridgeError("INVALID_ARGUMENT", "sendTurn requires non-empty text or image content blocks");
  }
  return prompt;
}

function checkInteractive(session, params) {
  if (params.transport && params.transport !== "cli")
    throw new BridgeError(
      "PTY_NO_SDK_FALLBACK",
      "The interactive Claude channel does not allow SDK or print-mode fallback",
    );
  if (params.resume_session_at)
    throw new BridgeError("PTY_REWIND_UNAVAILABLE", "Interactive CLI has no verified rewind support");
  if (params.context_handoff)
    throw new BridgeError("PTY_HANDOFF_UNAVAILABLE", "Interactive CLI does not support in-turn context handoff");
  if (session.preferredTransport !== "cli")
    throw new BridgeError(
      session.selfcheck?.cli?.code ?? "PTY_CLI_MISSING",
      session.selfcheck?.cli?.error ?? "Interactive CLI unavailable",
    );
}

function checkRewind(session, params, sessionId, anchor) {
  if (!sessionId) throw new BridgeError("INVALID_ARGUMENT", "resume_session_at requires a non-empty session_id");
  if (!session.capabilities.rewind_available) {
    session.emitWarning(
      "REWIND_UNAVAILABLE_DEGRADED",
      "Requested resume_session_at while rewind_available=false; degrading to window-handoff compaction only.",
      { resume_session_at: anchor },
    );
    throw new BridgeError(
      "REWIND_UNAVAILABLE",
      "Rewind requested but rewind_available is false; use window handoff instead",
      { resume_session_at: anchor, rewind_available: false },
    );
  }
  // The server names a sealed anchor and the current transcript of Claude. The bridge may be a new process and the anchor
  // may be gone by now, so look again.
  const transcript =
    params.transcript_path ??
    session.transcriptResolver?.(sessionId, session.cwd) ??
    (sessionId === session.sessionId ? session.transcriptPath : null);
  const otherSession = session.sessionId && session.sessionId !== sessionId;
  if (otherSession || !hasRewindAnchor(transcript, sessionId, anchor)) {
    throw new BridgeError("UNSAFE_REWIND_ANCHOR", "Rewind checkpoint UUID is not in the current native transcript", {
      resume_session_at: anchor,
      session_id: sessionId,
    });
  }
}

function transportOf(session, params) {
  if (session.preferredTransport === "none") {
    throw new BridgeError("NO_TRANSPORT_AVAILABLE", "Neither Agent SDK nor Claude CLI is available");
  }
  const transport = params.transport || session.preferredTransport;
  if (process.env.HARNESS_CLAUDE_API_KEY_MODE === "1" && (transport !== "sdk" || session.channel === INTERACTIVE)) {
    throw new BridgeError("NO_TRANSPORT_AVAILABLE", "Claude API key mode requires the non-interactive Agent SDK");
  }
  return transport;
}

function checkTransport(session, params, transport, anchor) {
  if (params.context_handoff?.after_turn && transport !== "sdk") {
    throw new BridgeError(
      "AUTO_HANDOFF_UNAVAILABLE",
      "Automatic context handoff requires Claude SDK; the old window was not resumed.",
    );
  }
  if (params.context_handoff?.safety_switch && transport !== "sdk") {
    throw new BridgeError(
      "SAFETY_HANDOFF_UNAVAILABLE",
      "Safety context handoff requires Claude SDK; the old window was not resumed.",
    );
  }
  if (!anchor || !session.selfcheck) return;
  const { sdk, cli } = session.selfcheck;
  const cannotRewind = (found) => !(found?.available && found.resume_session_at_supported);
  if ((transport === "sdk" && cannotRewind(sdk)) || (transport === "cli" && cannotRewind(cli))) {
    throw new BridgeError(
      "REWIND_UNAVAILABLE",
      `Explicit transport "${transport}" does not support rewind per self-check`,
      {
        transport,
        resume_session_at: anchor,
      },
    );
  }
}

/** The tools of the servers that the Harness adapter serves need no permission of Claude: Harness asks for it. */
function allowedToolsOf(mcpServers) {
  const own = Object.entries(mcpServers)
    .filter(([name, config]) => config?.env?.HARNESS_MCP_SERVER === name)
    .map(([name]) => `mcp__${name}__*`);
  return own.length ? [...LEAN_SDK_BASELINE.allowedTools, ...own] : undefined;
}
