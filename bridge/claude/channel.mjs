export const SDK = "sdk";
export const SDK_HARNESS = "sdk_harness";
export const INTERACTIVE = "interactive_cli";

export function claudeChannel(env = process.env) {
  return [SDK_HARNESS, INTERACTIVE].includes(env.HARNESS_CLAUDE_CHANNEL) ? env.HARNESS_CLAUDE_CHANNEL : SDK;
}

// Windows environment keys are case-insensitive. Remove aliases before pinning.
export function claudeProcessEnv(env, channel) {
  if (channel !== SDK_HARNESS) return env;
  return {
    ...Object.fromEntries(Object.entries(env).filter(([key]) => key.toUpperCase() !== "CLAUDE_CODE_ENTRYPOINT")),
    CLAUDE_CODE_ENTRYPOINT: "harness",
  };
}
