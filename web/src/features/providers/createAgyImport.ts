import { createSignal } from "solid-js";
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
      return "已成功导入 AGY 账号并完成凭证校验。";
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
      if (!done) throw new Error(`导入失败：${failed.join("；")}`);
      return failed.length
        ? `成功导入 ${done} 个账号；部分失败：${failed.join("；")}`
        : `已成功导入 ${done} 个 AGY 账号并完成凭证校验。`;
    });

  return { pasting, setPasting, text, setText, importText, importFiles };
}

export type AgyImport = ReturnType<typeof createAgyImport>;
