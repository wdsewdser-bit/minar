// Draws the pictures of this folder again in every style, with the code that Minar uses:
//   node scripts/bench/picture-reading/draw.mjs

import { execFileSync } from "node:child_process";
import { mkdirSync, rmSync } from "node:fs";
import { join } from "node:path";
import { QUESTIONS, STYLES } from "./run.mjs";

const dir = import.meta.dirname;
const args = ["test", "-p", "harness-server", "--lib", "text_picture::tests::pictures_of_a_file", "--", "--ignored"];
for (const [style, model] of Object.entries(STYLES)) {
  const out = join(dir, style);
  rmSync(out, { recursive: true, force: true });
  mkdirSync(out);
  for (const name of Object.keys(QUESTIONS)) {
    const env = {
      ...process.env,
      TEXT_PICTURE_IN: join(dir, name + ".txt"),
      TEXT_PICTURE_OUT: join(out, name),
      TEXT_PICTURE_MODEL: model,
      TEXT_PICTURE_STYLE: style,
    };
    execFileSync("cargo", args, { env, cwd: dir, stdio: ["ignore", "ignore", "inherit"] });
  }
}
