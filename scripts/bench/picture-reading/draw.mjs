// Draws the pictures of this folder again, with the code that Minar uses: node scripts/bench/picture-reading/draw.mjs

import { execFileSync } from "node:child_process";
import { copyFileSync, mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { QUESTIONS } from "./run.mjs";

const dir = import.meta.dirname;
for (const file of readdirSync(dir)) if (/\.page\d+\.png$|\.legend\.txt$/.test(file)) rmSync(join(dir, file));
for (const name of Object.keys(QUESTIONS)) {
  const out = mkdtempSync(join(tmpdir(), "picture-reading-"));
  const args = ["test", "-p", "harness-server", "--lib", "text_picture::tests::pictures_of_a_file", "--", "--ignored"];
  const env = {
    ...process.env,
    TEXT_PICTURE_IN: join(dir, name + ".txt"),
    TEXT_PICTURE_OUT: out,
    TEXT_PICTURE_MODEL: "claude",
  };
  execFileSync("cargo", args, { env, cwd: dir, stdio: ["ignore", "ignore", "inherit"] });
  for (const file of readdirSync(out)) copyFileSync(join(out, file), join(dir, name + "." + file));
  rmSync(out, { recursive: true });
}
