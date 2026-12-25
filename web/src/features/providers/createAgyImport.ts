import { createSignal } from "solid-js";
import { count, t } from "../../i18n/translate.ts";
import { errorText } from "../../lib/errors.ts";
import type { createAccountPool } from "./AccountPool.tsx";

/** Adds accounts from saved credentials instead of a login: from files, or from text that was pasted. */
export function createAgyImport(pool: Pick<ReturnType<typeof createAccountPool>, "run">) {
  const [pasting, setPasting] = createSignal(false);
  // Kept while the field is folded away.
  const [text, setText] = createSignal("");

  const importText = () =>
    pool.run(async (call) => {
      await call("import", { json: text().trim() });
      setText("");
      setPasting(false);
      return t("The AGY account was imported, its credentials are valid.");
    });

  /** One file after the other: a bad one does not stop the rest. */
  const importFiles = (files: File[]) =>
    pool.run(async (call) => {
      const failed: string[] = [];
      for (const file of files) {
        try {
          await call("import", { json: await file.text() });
        } catch (reason) {
          failed.push(`${file.name}: ${errorText(reason)}`);
        }
      }
      const done = files.length - failed.length;
      if (!done) throw new Error(t("The import failed: {errors}", { errors: failed.join(t("; ")) }));
      return failed.length
        ? count(
            done,
            "{n} account was imported, some failed: {errors}",
            "{n} accounts were imported, some failed: {errors}",
            { errors: failed.join(t("; ")) },
          )
        : count(
            done,
            "{n} AGY account was imported, its credentials are valid.",
            "{n} AGY accounts were imported, their credentials are valid.",
          );
    });

  return { pasting, setPasting, text, setText, importText, importFiles };
}

export type AgyImport = ReturnType<typeof createAgyImport>;
