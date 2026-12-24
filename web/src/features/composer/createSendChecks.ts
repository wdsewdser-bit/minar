import { createEffect, createMemo } from "solid-js";
import type { ProviderStatus } from "../../rpc/wire.ts";
import type { AppState, SessionView, TierBindingTarget } from "../../types.ts";
import { visionNotice } from "../attachments/attachments.ts";
import { modelVisionSupport, providerAvailability } from "../providers/providerStatus.ts";
import type { SendState } from "./createSendState.ts";

export const ROUTE_CHECKING_HINT = "正在检查当前模型的登录状态，草稿会保留";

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
    if (reason === "sending") return "上一条消息仍在发送中，请等待服务端确认后再发";
    if (reason === "disconnected") {
      return state().connection.status === "connecting"
        ? "正在连接服务，当前消息未发出，请连接恢复后重试"
        : "连接已断开，当前消息未发出，请等待重连后重试";
    }
    return "当前服务不支持发送消息，未发出";
  };

  return { routeChecking, imageNotice, blockedSendMessage };
}

export type SendChecks = ReturnType<typeof createSendChecks>;
