import { createSignal } from "solid-js";
import { t } from "../../i18n/translate.ts";
import type { SessionView } from "../../types.ts";
import type { UpdateSession } from "./sessionUpdate.ts";

/** Giving a session another title, in a dialog. */
export function createSessionRename(deps: {
  updateSession: UpdateSession;
  refreshSessionDirectory: () => Promise<boolean>;
  setActionFeedback: (message: string) => void;
}) {
  const [target, setTarget] = createSignal<Pick<SessionView, "session_id" | "title" | "lastSeq"> | null>(null);
  const [text, setText] = createSignal("");
  const [saving, setSaving] = createSignal(false);
  const close = () => setTarget(null);

  const open = ({ session_id, title, lastSeq }: SessionView) => {
    setTarget({ session_id, title, lastSeq });
    setText(title);
  };

  const submit = async (e: Event) => {
    e.preventDefault();
    const session = target();
    const title = text().trim();
    if (!session || saving() || !title) return;
    if (title === session.title) return close();
    setSaving(true);
    try {
      const res = await deps.updateSession(session, { title });
      if (!res.ok) return;
      close();
      deps.setActionFeedback(t("The session has a new name"));
      void deps.refreshSessionDirectory();
    } finally {
      setSaving(false);
    }
  };

  return { target, open, close, text, setText, saving, submit };
}
