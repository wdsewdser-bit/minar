#!/bin/bash
# usage: run_minar_main.sh <task_dir> <allow|deny> [extra harbor args...]   (single task path; add -n for concurrency)
unset LD_LIBRARY_PATH; export PATH=/usr/local/bin:/usr/bin:/bin:/root/.local/bin:/root/.cargo/bin
STAGE=/root/minar-pack-batch-main/stage/opt/minar
AUTH=${MINAR_AUTH:-oauth}
KEY_FILE=/root/.secrets/minar_test_api_key
KEY_TARGET=/run/secrets/minar_test_api_key
case "$AUTH" in
  oauth|apikey) ;;
  *) echo 'MINAR_AUTH must be oauth or apikey' >&2; exit 2 ;;
esac
if [[ $AUTH == apikey ]]; then
  [[ ! -L "$KEY_FILE" && -f "$KEY_FILE" && -s "$KEY_FILE" && -r "$KEY_FILE" && $(stat -c '%a:%u' "$KEY_FILE") == 600:0 ]] || {
    echo 'API mode requires the nonempty root-owned key file with mode 600' >&2; exit 2;
  }
fi
if [[ ${1:-} == --dry-run ]]; then
  printf 'runner=%s stage=%s auth=%s\n' "$0" "$STAGE" "$AUTH"
  if [[ $AUTH == apikey ]]; then
    printf 'mount=%s(read-only) key=[REDACTED] oauth=off cache_ttl=300 subscription_quota=off\n' "$KEY_TARGET"
  fi
  exit 0
fi
[[ -x "$STAGE/bin/harness" && -x "$STAGE/node/bin/node" ]] || { echo "main stage not ready: $STAGE" >&2; exit 2; }
export PYTHONPATH=/mnt/d/minar/scratch/bench${PYTHONPATH:+:$PYTHONPATH}
TASK=$1; SUB=$2; shift 2
if [[ $AUTH == apikey ]]; then
  for arg in "$@"; do
    case "$arg" in
      --ae|--ae=*|--agent-env*|--env*|--mounts*) echo 'Do not override API-mode environment or mounts' >&2; exit 2 ;;
    esac
  done
  unset CLAUDE_CODE_OAUTH_TOKEN CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR ANTHROPIC_AUTH_TOKEN ANTHROPIC_API_KEY
  export PYTHONPATH="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd):$PYTHONPATH"
  exec harbor run -p "$TASK" -o "${JOBS_DIR:-/root/minar-jobs}" \
    --agent-import-path minar_apikey_agent:MinarApiKeyAgent --ak subagents="$SUB" \
    --mounts-json "[{\"type\":\"bind\",\"source\":\"$STAGE\",\"target\":\"/opt/minar\",\"read_only\":true},{\"type\":\"bind\",\"source\":\"$KEY_FILE\",\"target\":\"$KEY_TARGET\",\"read_only\":true}]" "$@"
fi
TOKEN=$(cat /mnt/d/minar/scratch/bench/.oauth-token | tr -d '\r\n')
exec harbor run -p "$TASK" -o ${JOBS_DIR:-/root/minar-jobs} \
  --agent-import-path minarbench.minar_agent:MinarAgent --ak subagents=$SUB \
  --ae CLAUDE_CODE_OAUTH_TOKEN="$TOKEN" \
  --mounts-json "[{\"type\":\"bind\",\"source\":\"$STAGE\",\"target\":\"/opt/minar\",\"read_only\":true}]" "$@"
