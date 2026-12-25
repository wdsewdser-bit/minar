// A turn of the Claude CLI in print mode, for hosts where the Agent SDK does not work.

import { claudeProcessEnv } from "./channel.mjs";
import { spawnHidden } from "./child-process.mjs";
import { BridgeError } from "./errors.mjs";
import { buildCliArgs, LEAN_ENV } from "./launch-options.mjs";
import { lineReader } from "./lines.mjs";
import { assertDirectExecutable } from "./selfcheck.mjs";
import { SessionState } from "./states.mjs";

const STDERR_KEPT = 400;

export function spawnCli(executable, args, options = {}) {
  assertDirectExecutable(executable);
  return spawnHidden(executable, args, { ...options, shell: false });
}

/**
 * Runs the CLI until it exits. `run` holds the child in the meantime, so that a steer, an interrupt and a stop find it.
 * Every message goes to `onMessage`; what that throws ends the turn.
 */
export async function runCliTurn(session, p, { run, isCurrent, spawn, onMessage }) {
  const args = buildCliArgs({
    model: p.model,
    systemPrompt: p.systemPrompt,
    mcpConfigPath: p.mcpConfigPath,
    effort: p.effort,
    maxThinkingTokens: p.maxThinkingTokens,
    resume: p.sessionId || undefined,
    resumeSessionAt: p.resumeSessionAt || undefined,
    allowedTools: p.allowedTools,
    streamingInput: p.streamingInput,
    prompt: p.prompt,
  });
  const child = spawn(session.cliExecutable, args, {
    cwd: session.cwd,
    env: claudeProcessEnv({ ...process.env, ...LEAN_ENV, ...session.env, ...(p.env || {}) }, session.channel),
  });
  if (!isCurrent()) {
    try {
      child.kill?.();
    } catch {
      /* ignore */
    }
    return;
  }
  child._bridgeExited = false;
  run.child = child;
  child.stdout?.setEncoding?.("utf8");
  child.stderr?.setEncoding?.("utf8");

  await new Promise((resolve, reject) => {
    let stderr = "";
    let settled = false;
    const settle = (error) => {
      if (settled) return;
      settled = true;
      if (error) reject(error);
      else resolve();
    };
    const lines = lineReader((line) => {
      if (!isCurrent()) return;
      let msg;
      try {
        msg = JSON.parse(line);
      } catch (error) {
        session.emitWarning("CLI_NON_JSON_STDOUT", `Ignored non-JSON stdout line: ${error.message}`, {
          line: line.slice(0, 200),
        });
        return;
      }
      onMessage(msg);
      if (msg?.type === "result" && child.stdin && !child.stdin.writableEnded) child.stdin.end();
    });

    child.stdout?.on("data", (chunk) => {
      if (settled) return;
      try {
        lines.push(chunk);
      } catch (error) {
        settle(error);
      }
    });
    child.stderr?.on("data", (chunk) => {
      stderr = (stderr + chunk).slice(-STDERR_KEPT);
    });
    if (p.streamingInput && child.stdin) {
      const message = {
        type: "user",
        message: { role: "user", content: p.prompt },
        parent_tool_use_id: null,
        session_id: p.sessionId || "",
      };
      child.stdin.write(JSON.stringify(message) + "\n");
    } else if (child.stdin && !child.stdin.writableEnded) {
      child.stdin.end();
    }
    child.on("error", settle);
    child.on("close", (code, signal) => {
      child._bridgeExited = true;
      if (settled) return;
      if (!isCurrent()) return settle();
      try {
        lines.end();
      } catch (error) {
        return settle(error);
      }
      settle(exitError(session, code, signal, stderr));
    });
  });
}

/** Undefined when the CLI ended as it should. */
function exitError(session, code, signal, stderr) {
  const turn = session.activeTurn;
  if (session.state === SessionState.STOPPING || turn?.interrupted || turn?.resultEvent) return undefined;
  if (code === 0) return new BridgeError("CLI_EOF_WITHOUT_RESULT", "Claude CLI exited without a result event");
  return new BridgeError(
    "CLI_EXITED_NONZERO",
    `Claude CLI exited with code=${code} signal=${signal}: ${stderr.slice(-300)}`,
    { code, signal, stderr },
  );
}
