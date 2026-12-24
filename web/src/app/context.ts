import { createContext, useContext } from "solid-js";
import type { createApp } from "./createApp.ts";

/** The store, the connection and the controllers that createApp makes once for the whole page. */
export type AppModel = ReturnType<typeof createApp>;

const AppContext = createContext<AppModel>();
export const AppProvider = AppContext.Provider;

export function useApp(): AppModel {
  const app = useContext(AppContext);
  if (!app) throw new Error("useApp needs an AppProvider");
  return app;
}
