import { createEffect, untrack } from "solid-js";
import { t } from "../../i18n/translate.ts";
import type { AuthSessionInfo } from "../../types.ts";
import type { ComposerDrafts } from "./composerDrafts.ts";

/** Whose drafts are open. They belong to one device on one server log: for another one, or after a logout, they are dropped. */
export function createDraftOwner(deps: {
  authSession: () => AuthSessionInfo | null;
  ready: () => boolean;
  composerDrafts: ComposerDrafts;
  draftSession: () => string | undefined;
  /** Forgets everything that was written and not confirmed. */
  dropDrafts: () => void;
  setActionFeedback: (message: string) => void;
}) {
  const { composerDrafts } = deps;
  let owner: string | undefined;
  const drop = () => {
    deps.dropDrafts();
    owner = undefined;
  };
  const open = (logEpoch: string, deviceId: string) => {
    const next = JSON.stringify([logEpoch, deviceId]);
    if (owner && owner !== next) drop();
    owner = next;
    let storage: Storage | undefined;
    try {
      storage = globalThis.localStorage;
    } catch {
      /* Disabled by the browser. */
    }
    composerDrafts.bind(storage, logEpoch, deviceId, deps.setActionFeedback);
  };

  createEffect(() => {
    if (!deps.authSession() && owner) untrack(drop);
  });
  createEffect(() => {
    const sid = deps.draftSession();
    if (deps.ready() && sid && composerDrafts.localEnabled() && untrack(() => composerDrafts.recoverLocal(sid))) {
      deps.setActionFeedback(t("Your draft is back. It was not sent."));
    }
  });

  return { owner: () => owner, open };
}
