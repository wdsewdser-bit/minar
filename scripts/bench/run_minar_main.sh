#!/bin/bash
# Usage: run_minar_main.sh <task_dir> <allow|deny> [extra harbor args...]
set +x
set -euo pipefail
umask 077
unset LD_LIBRARY_PATH
BENCH_HOME=${MINAR_BENCH_HOME:-${HOME:-~}}
export PATH="/usr/local/bin:/usr/bin:/bin:$BENCH_HOME/.local/bin:$BENCH_HOME/.cargo/bin"
HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# The folder made by minarbench/build_pack.sh.
STAGE=${MINAR_PACK:-$BENCH_HOME/minar-pack-batch-main/stage/opt/minar}
AUTH=${MINAR_AUTH:-oauth}
case "$AUTH" in
  oauth)
    FILE=${MINAR_AUTH_FILE:-$BENCH_HOME/.secrets/minar_oauth}
    TARGET=/run/secrets/minar_oauth
    AGENT=MinarOAuthFileAgent ;;
  apikey)
    FILE=${MINAR_AUTH_FILE:-$BENCH_HOME/.secrets/minar_test_api_key}
    TARGET=/run/secrets/minar_test_api_key
    AGENT=MinarApiKeyAgent ;;
  *) echo 'MINAR_AUTH must be oauth or apikey' >&2; exit 2 ;;
esac
if [[ ${1:-} == --dry-run ]]; then
  printf 'auth=%s mount=%s(read-only) credential=[REDACTED]\n' "$AUTH" "$TARGET"
  exit 0
fi
[[ $# -ge 2 && ( $2 == allow || $2 == deny ) ]] || exit 2
TASK=$1; SUB=$2; shift 2
for arg in "$@"; do
  case "$arg" in
    --ae|--ae=*|--agent-env*|--env*|--mounts*|--agent-import-path*|*TOKEN=*|*KEY=*)
      echo 'Do not override benchmark credentials, agent or mounts' >&2; exit 2 ;;
  esac
done
[[ -x "$STAGE/bin/harness" && -x "$STAGE/node/bin/node" ]] || { echo 'Minar stage not ready' >&2; exit 2; }
# One protected file convention for OAuth and API. Do not pass its contents to
# Harbor: options and environment metadata can be stored in job artifacts.
[[ $FILE == /* && ! -L "$FILE" && -f "$FILE" && -s "$FILE" && -r "$FILE" && $(stat -c '%a:%u' "$FILE") == 600:$(id -u) ]] || {
  echo 'A nonempty credential file of your own with mode 600 is required' >&2; exit 2;
}
unset CLAUDE_CODE_OAUTH_TOKEN CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR ANTHROPIC_AUTH_TOKEN ANTHROPIC_API_KEY
export PYTHONPATH="$HERE${TLG_RUNNER_DIR:+:$TLG_RUNNER_DIR}${PYTHONPATH:+:$PYTHONPATH}"
MOUNTS=$(python3 -I -c 'import json,sys; print(json.dumps([dict(type="bind",source=sys.argv[i],target=sys.argv[i+1],read_only=True) for i in (1,3)]))' "$STAGE" /opt/minar "$FILE" "$TARGET")
exec harbor run -p "$TASK" -o "${JOBS_DIR:-$BENCH_HOME/minar-jobs}" \
  --agent-import-path "minar_apikey_agent:$AGENT" --ak "subagents=$SUB" \
  --mounts-json "$MOUNTS" "$@"
