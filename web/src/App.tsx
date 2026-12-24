import { Show } from "solid-js";
import { AppHeader } from "./app/AppHeader.tsx";
import { AppSidebar } from "./app/AppSidebar.tsx";
import { Banners } from "./app/Banners.tsx";
import { BottomNav } from "./app/BottomNav.tsx";
import { ComposerDock } from "./app/ComposerDock.tsx";
import { AppProvider } from "./app/context.ts";
import { createApp } from "./app/createApp.ts";
import { InspectorDock } from "./app/InspectorDock.tsx";
import { LoginPage } from "./app/LoginPage.tsx";
import { Overlays } from "./app/Overlays.tsx";
import { Sheets } from "./app/Sheets.tsx";
import { TimelineView } from "./app/TimelineView.tsx";
import { createLazyPage, LazyPage } from "./LazyPage.tsx";
import { inspectorOpenPref, sidebarCollapsed } from "./prefs.ts";

const settingsPage = createLazyPage(() => import("./app/SettingsView.tsx"));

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
                <LazyPage name="设置" page={settingsPage}>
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
