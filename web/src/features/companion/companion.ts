export type CompanionRunState =
  "starting" | "running" | "stopping" | "completed" | "interrupted" | "failed" | "unknown";
export interface CompanionRun {
  id: string;
  status: CompanionRunState;
  thread_id: string | null;
  turn_id: string | null;
  text: string;
  truncated: boolean;
}
export interface CompanionSnapshot {
  instance_id: string;
  configured: boolean;
  check: "disabled" | "unchecked" | "checking" | "ready" | "unavailable";
  capability: { model: string; effort: string; transport: string; auth: string } | null;
  run: CompanionRun | null;
}

export function exposesNativePersistent(snapshot: CompanionSnapshot | undefined): boolean {
  const c = snapshot?.capability;
  return (
    snapshot?.configured === true &&
    snapshot.check === "ready" &&
    c?.model === "gpt-6.3-astra" &&
    c.effort === "persistent" &&
    c.transport === "codex-app-server" &&
    c.auth === "chatgpt"
  );
}

export function activeCompanionRun(run: CompanionRun | null | undefined): boolean {
  return run?.status === "starting" || run?.status === "running" || run?.status === "stopping";
}

export function lostCompanionRun(previous: CompanionSnapshot | undefined, next: CompanionSnapshot): boolean {
  return (
    activeCompanionRun(previous?.run) &&
    (previous?.instance_id !== next.instance_id || previous?.run?.id !== next.run?.id)
  );
}
