import { app } from "./zh/app.ts";
import { appearance } from "./zh/appearance.ts";
import { approvals } from "./zh/approvals.ts";
import { attachments } from "./zh/attachments.ts";
import { auth } from "./zh/auth.ts";
import { automations } from "./zh/automations.ts";
import { common } from "./zh/common.ts";
import { companion } from "./zh/companion.ts";
import { composer } from "./zh/composer.ts";
import { history } from "./zh/history.ts";
import { inspector } from "./zh/inspector.ts";
import { ledger } from "./zh/ledger.ts";
import { models } from "./zh/models.ts";
import { providers } from "./zh/providers.ts";
import { revert } from "./zh/revert.ts";
import { runs } from "./zh/runs.ts";
import { sessions } from "./zh/sessions.ts";
import { settings } from "./zh/settings.ts";
import { subagents } from "./zh/subagents.ts";
import { timeline } from "./zh/timeline.ts";
import { usage } from "./zh/usage.ts";

export { server } from "./zh/server.ts";

/** The Chinese texts, one file for each part of the page. A text of several parts is in common.ts. */
export const zh = {
  ...app,
  ...appearance,
  ...approvals,
  ...attachments,
  ...auth,
  ...automations,
  ...common,
  ...companion,
  ...composer,
  ...history,
  ...inspector,
  ...ledger,
  ...models,
  ...providers,
  ...revert,
  ...runs,
  ...sessions,
  ...settings,
  ...subagents,
  ...timeline,
  ...usage,
};
