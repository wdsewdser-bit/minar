#!/bin/bash
# Only the Rust bridge launcher reads the mounted credential; shell and Docker env contain no key.
set +x
unset CLAUDE_CODE_OAUTH_TOKEN CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR HARNESS_CLAUDE_OAUTH_TOKEN_FILE
unset ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN ANTHROPIC_BASE_URL
export HARNESS_CLAUDE_API_KEY_FILE=/run/secrets/minar_test_api_key
if [[ $1 == start ]]; then
  # The base runner uses /tmp/claude-cfg. Refuse any preexisting profile rather than reusing a login.
  (umask 077; mkdir -- /tmp/claude-cfg) || { echo 'API mode requires a fresh Claude profile' >&2; exit 2; }
  [[ -f "$HARNESS_CLAUDE_API_KEY_FILE" && -r "$HARNESS_CLAUDE_API_KEY_FILE" && -s "$HARNESS_CLAUDE_API_KEY_FILE" ]] || {
    echo 'Mounted Claude API key file is unavailable' >&2; exit 2;
  }
fi
exec bash /tmp/minar_run_base.sh "$@"
