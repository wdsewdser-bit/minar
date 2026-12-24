import { createMemo, getOwner, runWithOwner } from "solid-js";
import { explainError } from "../lib/errors.ts";
import { RpcError } from "./codec.ts";
import type { RpcMethod } from "./methods.ts";

/** What the server offers and what this device may do. */
export interface Offer {
  advertisedMethods: readonly string[];
  /** Methods that the server refused although it announced them. */
  unsupportedMethods: Readonly<Record<string, boolean>>;
}

/** Whether the server offers a method and this device has every scope that is named after it. */
export type Can = (method: RpcMethod, ...scopes: string[]) => boolean;

/** Why a read failed. A method that the server does not have is no failure: `can` answers false from then on. */
export const readError = (err: unknown): string =>
  err instanceof RpcError && err.isCapabilityUnsupported ? "" : explainError(err);

/** Whoever asks hears about a change of the answer, not about every change of the connection. */
export function createCan(offer: () => Offer, scopes: () => readonly string[]): Can {
  const owner = getOwner();
  const answers = new Map<string, () => boolean>();
  return (method, ...needed) => {
    const key = [method, ...needed].join(" ");
    let answer = answers.get(key);
    if (!answer) {
      // The first one to ask may be gone long before the page is.
      answer = runWithOwner(owner, () =>
        createMemo(
          () =>
            offer().advertisedMethods.includes(method) &&
            !offer().unsupportedMethods[method] &&
            needed.every((scope) => scopes().includes(scope)),
        ),
      )!;
      answers.set(key, answer);
    }
    return answer();
  };
}
