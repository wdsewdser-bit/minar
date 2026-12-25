import { createMemo, createSignal } from "solid-js";
import { t } from "../../../i18n/translate.ts";
import { type TokenInput, tokenInput } from "../../../lib/format/tokens.ts";

/** The text field of a limit that counts for all models, such as "256k". */
export function createTokenLimitDraft(options: {
  key: string;
  label: string;
  parse: (text: string) => TokenInput;
  saved: () => number | null | undefined;
  /** What an empty field means, unless the server decides it. */
  standard?: number;
  save: () => ((tokens: number | null) => Promise<void>) | undefined;
}) {
  const [text, setText] = createSignal<string>();
  const saved = () => options.saved() ?? options.standard ?? null;
  const typed = createMemo(() => {
    const now = text();
    return now === undefined ? undefined : options.parse(now);
  });
  const error = () => {
    const input = typed();
    return input?.ok === false ? input.error : "";
  };
  const dirty = () => {
    const input = typed();
    return !!input && !(input.ok && (input.value ?? options.standard ?? null) === saved());
  };
  const saveItems = () => {
    const [input, submitted] = [typed(), text()];
    if (!input || !dirty()) return [];
    const run = async () => {
      if (!input.ok) throw new Error(input.error);
      const save = options.save();
      if (!save) throw new Error(t("This connection cannot save: {name}", { name: options.label }));
      await save(input.value);
      // Keep what was typed while the request was on its way.
      setText((current) => (current === submitted ? undefined : current));
    };
    return [{ key: options.key, label: options.label, run }];
  };
  return {
    label: options.label,
    text: () => text() ?? tokenInput(saved() || null),
    setText,
    error,
    /** Whether the server can keep this limit. */
    available: () => !!options.save(),
    dirtyLabels: () => (dirty() ? [options.label] : []),
    saveItems,
    discard: () => setText(undefined),
  };
}

export type TokenLimitDraft = ReturnType<typeof createTokenLimitDraft>;
