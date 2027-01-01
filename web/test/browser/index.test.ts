// Everything that needs a real page. The modules share one browser and one server (browser.ts), so they run one
// after another in this process. One alone: node --test test/browser/<name>.ts
import "./app.ts";
import "./composer.ts";
import "./dialogs.ts";
import "./inspector-drawer.ts";
import "./inspector-tabs.ts";
import "./language.ts";
import "./long-session.ts";
import "./number-field.ts";
import "./open-session.ts";
import "./popovers.ts";
import "./revert.ts";
import "./sessions.ts";
import "./settings.ts";
import "./skins.ts";
import "./thinking-scroll.ts";
