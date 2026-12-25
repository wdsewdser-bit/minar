import { For, onMount, Show } from "solid-js";
import { LoadError } from "../../../components/LoadError.tsx";
import { SettingsRow } from "../../../components/SettingsCard.tsx";
import { t } from "../../../i18n/translate.ts";
import type { ClaudeChannel } from "../../../types.ts";
import type { createChannelDraft } from "../drafts/createChannelDraft.ts";

const channels: { id: ClaudeChannel; label: string; detail: string }[] = [
  { id: "sdk", label: t("SDK (default)"), detail: t("The SDK channel as it was until now.") },
  {
    id: "sdk_harness",
    label: t("SDK with its own name"),
    detail: t("Still the SDK, but requests carry the name harness and do not pose as the official interactive CLI."),
  },
  {
    id: "interactive_cli",
    label: t("Interactive CLI (experiment)"),
    detail: t(
      "Windows, Python and the official Claude CLI. You log in and trust the working directory yourself, in a profile of its own. Tools go through Harness as on the SDK channel, and nothing falls back to the SDK.",
    ),
  },
];

export function ClaudeChannelCard(props: {
  state: ReturnType<typeof createChannelDraft>;
  canManage: boolean;
  saving: boolean;
}) {
  const { draft, edit, error } = props.state;
  onMount(() => void props.state.load());
  return (
    <section>
      <h3 class="group-h">{t("Claude channel")}</h3>
      <div class="settings-group">
        <For each={channels}>
          {(channel) => (
            <SettingsRow
              title={channel.label}
              desc={channel.detail}
              field={(id) => (
                <input
                  id={id}
                  type="radio"
                  name="claude-channel"
                  value={channel.id}
                  checked={draft()?.channel === channel.id}
                  disabled={!props.canManage || !draft() || props.saving}
                  onChange={() => edit({ channel: channel.id })}
                />
              )}
            />
          )}
        </For>
        <div class="row">
          <div class="row-l">
            <div class="row-d">
              <a href="https://github.com/pingdotgg/t3code/issues/28410" target="_blank" rel="noopener noreferrer">
                {t("Tests by others")}
              </a>
              {t(
                " say that the 5-hour quota with its own name is close to that of the interactive CLI. This was not checked with this account. ",
              )}
              <a
                href="https://github.com/anthropics/claude-code/issues/107106"
                target="_blank"
                rel="noopener noreferrer"
              >
                {t("Anthropic has not commented")}
              </a>
              {t(
                ". There is a risk with the terms of service, and the quota can behave differently at any time. Counts from the next turn after saving.",
              )}
            </div>
          </div>
        </div>
        <div class="row">
          <div class="row-l">
            <div class="row-d">
              {t(
                "The interactive CLI offers only the tools of Harness, which still checks the rights. The tools of the CLI itself are off. It has no pictures, no messages into a running turn, no going back, no forks, no keeping warm, no cutting of the end and no new window inside a turn. Text appears once the transcript is written, the quota comes from the status line, and the list of models is fixed. The CLI may wrap long input in pasted_content, and input that starts with / ! # or @ is refused. An old session cannot move into or out of the separate folder of this CLI. Automatic use may be limited by the terms of service, and nobody can promise that it saves quota or stays available.",
              )}
            </div>
          </div>
        </div>
      </div>
      <Show when={error()}>
        <Show
          when={draft()}
          fallback={
            <LoadError
              message={t("Could not be read: {error}", { error: error() })}
              onRetry={() => void props.state.load()}
            />
          }
        >
          <p class="inline-alert" role="alert">
            {error()}
          </p>
        </Show>
      </Show>
    </section>
  );
}
