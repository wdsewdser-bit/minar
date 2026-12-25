import { createSignal } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { errorText } from "../../lib/errors.ts";
import { createPoll } from "../../lib/poll.ts";
import { fetchAuthSession, logoutSession, pairConsume } from "../../rpc/auth.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { DeviceRow, PairInfo } from "../../rpc/wire.ts";
import type { AuthSessionInfo } from "../../types.ts";
import { AuthGeneration, requireCookie } from "./authGeneration.ts";
import { isLanEntry, normalizePairCode, PHONE_PAIR_SCOPES } from "./pairing.ts";

const LOGIN_RETRY_MS = 5000;

export function createAuth(opts: {
  client: HarnessRpcClient;
  connectAndBootstrap: () => Promise<void>;
  resetBootstrap: () => void;
  openDevices: () => void;
  setSettingsDirty: (dirty: boolean) => void;
  setActionFeedback: (msg: string) => void;
}) {
  const [authSession, setAuthSession] = createSignal<AuthSessionInfo | null>(null);
  const [pairCode, setPairCode] = createSignal("");
  const [pairError, setPairError] = createSignal("");
  const [pairBusy, setPairBusy] = createSignal(false);
  const authGeneration = new AuthGeneration();

  /** Takes over the login of this browser. On this computer it needs no pairing, so a missing one is created. */
  const readLogin = async (): Promise<boolean> => {
    const version = authGeneration.current();
    let session = await fetchAuthSession();
    if (!session && !isLanEntry(window.location.hostname)) {
      const response = await fetch("/auth/local/browser", { method: "POST", credentials: "same-origin" });
      if (!response.ok) throw new Error(t("The login on this computer failed"));
      session = await fetchAuthSession();
    }
    // A pairing or a logout in the meantime decides.
    if (!authGeneration.isCurrent(version)) return !!authSession();
    const isNew = !authSession();
    setAuthSession(session);
    if (!session) opts.client.disconnect();
    else if (isNew && !opts.client.isConnected) await opts.connectAndBootstrap();
    return !!session;
  };

  const login = createPoll({ load: readLogin, apply: () => null });
  /** Reads the login now. While the server cannot be reached, asks again until it answers. */
  const refreshLogin = () => login.refresh(LOGIN_RETRY_MS);

  const pairWith = async (raw: string, local = false): Promise<boolean> => {
    if (pairBusy()) return false;
    const version = authGeneration.begin();
    setPairBusy(true);
    opts.setActionFeedback(t("Pairing and connecting…"));
    setPairError("");
    const normalized = normalizePairCode(raw);
    const codeOrKey = normalized ?? raw.trim();
    if (!codeOrKey) {
      setPairError(t("Enter the pairing code"));
      setPairBusy(false);
      return false;
    }
    try {
      const label = isLanEntry(window.location.hostname) ? "phone" : "web-client";
      await pairConsume(codeOrKey, label, "", local);
      opts.resetBootstrap();
      opts.client.disconnect();
      if (local) opts.openDevices();
      setPairCode("");
      if (window.location.hash.startsWith("#p=")) {
        window.history.replaceState(null, "", window.location.pathname);
      }
      const session = requireCookie(await fetchAuthSession());
      if (!authGeneration.isCurrent(version)) return false;
      authGeneration.begin();
      setAuthSession(session);
      await opts.connectAndBootstrap();
      if (!opts.client.isConnected)
        throw new Error(
          t("Paired, but there is no connection yet. Look at the notice about the connection, then try again"),
        );
      opts.setActionFeedback(t("Paired and connected"));
      return true;
    } catch (err) {
      setPairError(errorText(err));
      opts.setActionFeedback(t("Pairing failed. Look at the reason, then try again"));
      return false;
    } finally {
      setPairBusy(false);
    }
  };

  const handlePair = async (e: Event) => {
    e.preventDefault();
    await pairWith(pairCode());
  };

  const createPair = async (): Promise<PairInfo> =>
    opts.client.mutate("device.pair.create", {
      label: isLanEntry(window.location.hostname) ? "phone" : "desktop",
      scopes: [...PHONE_PAIR_SCOPES],
      ttl_seconds: 120,
    });

  const listDevices = async (): Promise<DeviceRow[]> => {
    const res = await opts.client.call("device.list");
    return Array.isArray(res?.items) ? res.items : [];
  };

  const revokeDevice = async (deviceId: string): Promise<void> => {
    await opts.client.mutate("device.revoke", { device_id: deviceId });
  };

  const handleLogout = async () => {
    const s = authSession();
    if (!s) return;
    await logoutSession(s.csrf_token);
    opts.resetBootstrap();
    opts.client.disconnect();
    setAuthSession(null);
  };

  const logoutFromSettings = async () => {
    await handleLogout();
    opts.setSettingsDirty(false);
  };

  return {
    authSession,
    setAuthSession,
    pairCode,
    setPairCode,
    pairError,
    setPairError,
    pairBusy,
    readLogin,
    refreshLogin,
    retryLogin: login.wake,
    pairWith,
    handlePair,
    createPair,
    listDevices,
    revokeDevice,
    handleLogout,
    logoutFromSettings,
  };
}
