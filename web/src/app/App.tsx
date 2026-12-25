import { Show } from "solid-js";
import { createLazyPage, LazyPage } from "../components/LazyPage.tsx";
import { t } from "../i18n/translate.ts";
import { inspectorOpenPref, sidebarCollapsed } from "../lib/prefs.ts";
import { AppHeader } from "./AppHeader.tsx";
import { AppSidebar } from "./AppSidebar.tsx";
import { Banners } from "./Banners.tsx";
import { BottomNav } from "./BottomNav.tsx";
import { ComposerDock } from "./ComposerDock.tsx";
import { AppProvider } from "./context.ts";
import { createApp } from "./createApp.ts";
import { InspectorDock } from "./InspectorDock.tsx";
import { LoginPage } from "./LoginPage.tsx";
import { Overlays } from "./Overlays.tsx";
import { Sheets } from "./Sheets.tsx";
import { TimelineView } from "./TimelineView.tsx";

const settingsPage = createLazyPage(() => import("./SettingsView.tsx"));

export function App() {
  const app = createApp();
  const { view, activeSession, composerFocused, showLogin } = app;
  const layout = () => {
    const chat = view() === "chat";
    const classes = ["app", "view-" + view()];
    if (chat && inspectorOpenPref()) classes.push("panel-open");
    if (chat && sidebarCollapsed()) classes.push("side-collapsed");
    if (composerFocused()) classes.push("is-typing");
    return classes.join(" ");
  };
  return (
    <AppProvider value={app}>
      <Show when={!showLogin()} fallback={<LoginPage />}>
        <div class={layout()}>
          <AppSidebar />
          <fieldset class="auth-controls" data-region="main">
            <AppHeader />
            <Banners />
            <Show
              when={view() === "chat"}
              fallback={
                <LazyPage name={t("Settings")} page={settingsPage}>
                  {({ SettingsView }) => <SettingsView />}
                </LazyPage>
              }
            >
              <div class="chat-area">
                <div class={activeSession() ? "chat-col" : "chat-col is-home"}>
                  <TimelineView />
                  <ComposerDock />
                </div>
                <InspectorDock />
              </div>
            </Show>
            <BottomNav />
            <Sheets />
          </fieldset>
          <Overlays />
        </div>
      </Show>
    </AppProvider>
  );
}

export default App;
