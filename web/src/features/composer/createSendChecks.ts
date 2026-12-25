import { createEffect, createMemo } from "solid-js";
import { t } from "../../i18n/translate.ts";
import type { ProviderStatus } from "../../rpc/wire.ts";
import type { AppState, SessionView, TierBindingTarget } from "../../types.ts";
import { visionNotice } from "../attachments/attachments.ts";
import { modelVisionSupport, providerAvailability } from "../providers/providerStatus.ts";
import type { SendState } from "./createSendState.ts";

export const ROUTE_CHECKING_HINT = t("Checking whether the model is signed in. The draft stays");

export interface SendCheckDeps {
  state: () => AppState;
  ready: () => boolean;
  activeSession: () => SessionView | null;
  providers: () => ProviderStatus[];
  catalogState: () => "pending" | "loaded" | "unknown";
  checkWaitExpired: () => boolean;
  providerStatus: (id: string) => ProviderStatus | undefined;
  currentTarget: () => TierBindingTarget;
  setActionFeedback: (message: (now: string) => string) => void;
}

/** What the model and the connection say to a message, in the words for the user. */
export function createSendChecks(deps: SendCheckDeps & Pick<SendState, "currentUnconfirmedSend">) {
  const { state } = deps;
  const routeChecking = createMemo(
    () =>
      deps.ready() &&
      !deps.activeSession()?.archived &&
      !deps.currentUnconfirmedSend() &&
      (deps.catalogState() === "pending" ||
        (deps.catalogState() === "loaded" &&
          !deps.checkWaitExpired() &&
          providerAvailability(deps.providerStatus(deps.currentTarget().provider_id)) === "checking")),
  );
  createEffect(() => {
    if (!routeChecking()) deps.setActionFeedback((now) => (now === ROUTE_CHECKING_HINT ? "" : now));
  });

  const imageNotice = () => {
    const { provider_id, model_id } = deps.currentTarget();
    const provider = deps.providers().find((p) => p.provider_id === provider_id);
    return visionNotice(
      provider?.kind ?? "",
      model_id,
      modelVisionSupport(provider, model_id, state().availableModels),
      state().features?.agy_gateway,
    );
  };

  const blockedSendMessage = (reason: "sending" | "disconnected" | "unsupported" | "route"): string => {
    if (reason === "route") return ROUTE_CHECKING_HINT;
    if (reason === "sending")
      return t("The last message is still on its way. Send again when the server has confirmed it");
    if (reason === "disconnected") {
      return state().connection.status === "connecting"
        ? t("Not sent: there is no connection yet. Try again when it is there")
        : t("Not sent: the connection is lost. Try again when it is back");
    }
    return t("Not sent: this server cannot send messages");
  };

  return { routeChecking, imageNotice, blockedSendMessage };
}

export type SendChecks = ReturnType<typeof createSendChecks>;
