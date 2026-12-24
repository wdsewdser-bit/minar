// Everything that needs a real page. The modules share one browser and one server (browser.ts), so they run one
// after another in this process. One alone: node --test test/browser/<name>.ts
import "./browser/app.ts";
import "./browser/composer.ts";
import "./browser/dialogs.ts";
import "./browser/inspector-drawer.ts";
import "./browser/inspector-tabs.ts";
import "./browser/long-session.ts";
import "./browser/number-field.ts";
import "./browser/popovers.ts";
import "./browser/settings.ts";
import "./browser/thinking-scroll.ts";
