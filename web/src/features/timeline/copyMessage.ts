import { t } from "../../i18n/translate.ts";
/**
 * Copy a message. A deferred body is loaded first; if the clipboard then refuses (the click is no longer a
 * user gesture after the round trip) ask for one more click, which copies synchronously.
 */
export async function copyMessageText(input: {
  deferred: () => boolean;
  text: () => string;
  loadFull: () => Promise<unknown> | void;
  write: (text: string) => Promise<boolean>;
}): Promise<string> {
  if (!input.deferred())
    return (await input.write(input.text()))
      ? t("Copied to the clipboard")
      : t("Not copied: the browser does not allow the clipboard");
  try {
    await input.loadFull();
  } catch {
    /* Treated as still deferred below. */
  }
  if (input.deferred()) return t("Not copied: the full text could not be read. Try again later");
  return (await input.write(input.text()))
    ? t("The full text is on the clipboard")
    : t("The full text is loaded. Press “Copy” once more");
}
