import { createSignal } from "solid-js";
import { AuthGeneration, requireCookie } from "../interactionCore.ts";
import { errorText } from "../lib/errors.ts";
import { type DeviceRow, isLanEntry, normalizePairCode, type PairInfo, PHONE_PAIR_SCOPES } from "../pairingCore.ts";
import { createPoll } from "../poll.ts";
import { fetchAuthSession, type HarnessRpcClient, logoutSession, pairConsume } from "../rpc.tsx";
import type { SettingsSection } from "../settings/SettingsNav.tsx";
import type { AuthSessionInfo } from "../types.ts";

const RESTORE_RETRY_MS = 5000;

export function useAuth(opts: {
  client: HarnessRpcClient;
  connectAndBootstrap: () => Promise<void>;
  resetBootstrap: () => void;
  openSettings: (section?: SettingsSection) => void;
  settingsDirty: () => boolean;
  setSettingsDirty: (dirty: boolean) => void;
  setActionFeedback: (msg: string) => void;
}) {
  const [authSession, setAuthSession] = createSignal<AuthSessionInfo | null>(null);
  const [pairCode, setPairCode] = createSignal("");
  const [pairError, setPairError] = createSignal("");
  const [pairBusy, setPairBusy] = createSignal(false);
  const authGeneration = new AuthGeneration();

  const restoreCookie = async (): Promise<boolean> => {
    const version = authGeneration.current();
    let session = await fetchAuthSession();
    if (!session && !isLanEntry(window.location.hostname)) {
      const response = await fetch("/auth/local/browser", { method: "POST", credentials: "same-origin" });
      if (!response.ok) throw new Error("本机登录失败");
      session = await fetchAuthSession();
    }
    if (!authGeneration.isCurrent(version)) return !!authSession();
    setAuthSession(session);
    if (session && !opts.client.isConnected) await opts.connectAndBootstrap();
    return !!session;
  };

  const restore = createPoll({ load: restoreCookie, apply: () => null });
  /** Restores the login from the cookie. While the server cannot be reached, asks again until it answers. */
  const restoreLogin = () => restore.refresh(RESTORE_RETRY_MS);

  const refreshAuth = async () => {
    try {
      const hadSession = !!authSession();
      const version = authGeneration.current();
      let session = await fetchAuthSession();
      if (!session && !isLanEntry(window.location.hostname)) {
        const response = await fetch("/auth/local/browser", { method: "POST", credentials: "same-origin" });
        if (!response.ok) throw new Error("本机登录失败");
        session = await fetchAuthSession();
      }
      if (!authGeneration.isCurrent(version)) return;
      setAuthSession(session);
      if (!session) opts.client.disconnect();
      else if (!hadSession) await opts.connectAndBootstrap();
    } catch {
      /* 离线保留重连机会 / Keep reconnect possible while offline. */
    }
  };

  const pairWith = async (raw: string, local = false): Promise<boolean> => {
    if (pairBusy()) return false;
    const version = authGeneration.begin();
    setPairBusy(true);
    opts.setActionFeedback("正在配对并连接…");
    setPairError("");
    const normalized = normalizePairCode(raw);
    const codeOrKey = normalized ?? raw.trim();
    if (!codeOrKey) {
      setPairError("请输入配对码");
      setPairBusy(false);
      return false;
    }
    try {
      const label = isLanEntry(window.location.hostname) ? "phone" : "web-client";
      await pairConsume(codeOrKey, label, "", local);
      opts.resetBootstrap();
      opts.client.disconnect();
      if (local) opts.openSettings("devices");
      setPairCode("");
      if (window.location.hash.startsWith("#p=")) {
        window.history.replaceState(null, "", window.location.pathname);
      }
      const session = requireCookie(await fetchAuthSession());
      if (!authGeneration.isCurrent(version)) return false;
      authGeneration.begin();
      setAuthSession(session);
      await opts.connectAndBootstrap();
      if (!opts.client.isConnected) throw new Error("已配对，但连接未就绪，请检查连接提示后重试");
      opts.setActionFeedback("配对成功，已连接");
      return true;
    } catch (err) {
      setPairError(errorText(err));
      opts.setActionFeedback("配对失败，请查看原因后重试");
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
    opts.client.mutate<PairInfo>("device.pair.create", {
      label: isLanEntry(window.location.hostname) ? "phone" : "desktop",
      scopes: [...PHONE_PAIR_SCOPES],
      ttl_seconds: 120,
    });

  const listDevices = async (): Promise<DeviceRow[]> => {
    const res = await opts.client.call<{ items?: DeviceRow[] }>("device.list", {});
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
    if (opts.settingsDirty() && !window.confirm("设置里有未保存的改动，注销会丢弃这些草稿。确定注销？")) return;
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
    restoreCookie,
    restoreLogin,
    retryRestore: restore.wake,
    refreshAuth,
    pairWith,
    handlePair,
    createPair,
    listDevices,
    revokeDevice,
    handleLogout,
    logoutFromSettings,
  };
}
