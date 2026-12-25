import { app } from "./zh/app.ts";
import { appearance } from "./zh/appearance.ts";
import { auth } from "./zh/auth.ts";
import { common } from "./zh/common.ts";
import { companion } from "./zh/companion.ts";
import { composer } from "./zh/composer.ts";
import { history } from "./zh/history.ts";
import { inspector } from "./zh/inspector.ts";
import { models } from "./zh/models.ts";
import { providers } from "./zh/providers.ts";
import { runs } from "./zh/runs.ts";
import { sessions } from "./zh/sessions.ts";
import { subagents } from "./zh/subagents.ts";
import { timeline } from "./zh/timeline.ts";

/** The Chinese texts, one file for each part of the page. A text of several parts is in common.ts. */
export const zh = {
  ...app,
  ...appearance,
  ...auth,
  ...common,
  ...companion,
  ...composer,
  ...history,
  ...inspector,
  ...models,
  ...providers,
  ...runs,
  ...sessions,
  ...subagents,
  ...timeline,
};
