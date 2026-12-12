#!/bin/bash
# A read-only mount; only the native Claude bridge launcher resolves this path.
set +x
unset ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN HARNESS_CLAUDE_API_KEY_FILE HARNESS_CLAUDE_API_KEY_MODE
unset CLAUDE_CODE_OAUTH_TOKEN CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR
export HARNESS_CLAUDE_OAUTH_TOKEN_FILE=/run/secrets/minar_oauth
[[ -s "$HARNESS_CLAUDE_OAUTH_TOKEN_FILE" && -r "$HARNESS_CLAUDE_OAUTH_TOKEN_FILE" ]] || {
  echo 'Mounted Claude OAuth file is unavailable' >&2; exit 2;
}
exec bash /tmp/minar_run_base.sh "$@"
