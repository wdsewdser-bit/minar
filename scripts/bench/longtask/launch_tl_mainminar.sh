#!/bin/bash
# usage: launch_tl_mainminar.sh RUNTAG [v2|v3|v4|v5|v6|v6s] [native|strict] [256k|128k] [MODEL] [EFFORT]
# TLG selects groups; fh-fixed is a separate v4/v5/v6 group. TLG_DRY_RUN=1 only prints the plan.
set -euo pipefail
umask 077
BENCH_HOME=${MINAR_BENCH_HOME:-${HOME:-~}}
export PATH="/usr/local/bin:/usr/bin:/bin:$BENCH_HOME/.local/bin:$BENCH_HOME/.cargo/bin"
unset LD_LIBRARY_PATH
MAIN_RUNNER=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)/run_minar_main.sh
S=${TLG_RUNNER_DIR:-$(dirname -- "$MAIN_RUNNER")}
RUN=${1:-}
VERSION=${2:-v2}
VARIANT=${3:-native}
WIN=${4:-256k}
if [[ $# -gt 6 || ! "$RUN" =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ ]]; then
  echo "usage: $0 RUNTAG [v2|v3|v4|v5|v6|v6s] [native|strict] [256k|128k] [MODEL] [EFFORT]" >&2; exit 2
fi
case "$VERSION" in
  v2) PACK=tinyledger ;;
  v3) PACK=tinyledger_v3 ;;
  v4) PACK=tinyledger_v4 ;;
  v5) PACK=tinyledger_v5 ;;
  v6) PACK=tinyledger_v6 ;;
  v6s) PACK=tinyledger_v6s ;;
  *) echo "unknown task version: $VERSION" >&2; exit 2 ;;
esac
case "$VARIANT" in native|strict) ;; *) echo "unknown task variant: $VARIANT" >&2; exit 2 ;; esac
case "$WIN" in
  256k) CW=256000; RESERVE=36384 ;;
  128k) CW=128000; RESERVE=18192 ;;
  100k) CW=100000; RESERVE=14212 ;;
  *) echo "unknown window: $WIN" >&2; exit 2 ;;
esac
MODEL=${5:-${TLG_MODEL:-claude-sonnet-5-5}}
EFFORT=${6:-${TLG_EFFORT:-high}}
if [[ $VERSION == v4 || $VERSION == v5 || $VERSION == v6 || $VERSION == v6s ]]; then
  MODEL=${5:-${TLG_MODEL:-claude-opus-5-5}}
  EFFORT=${6:-${TLG_EFFORT:-medium}}
fi
[[ $MODEL =~ ^claude-[a-z0-9-]+$ ]] || { echo 'invalid model' >&2; exit 2; }
case "$EFFORT" in low|medium|high) ;; *) echo 'invalid effort' >&2; exit 2 ;; esac
T=$BENCH_HOME/longtask/$PACK/$VARIANT
read -r -a groups <<< "${TLG:-minar}"
(( ${#groups[@]} )) || exit 2
seen=' '
for g in "${groups[@]}"; do
  [[ $seen != *" $g "* ]] || { echo "duplicate group: $g" >&2; exit 2; }
  seen+="$g "
  case "$g" in
    cc|minar|fh|pi) ;;
    fh-fixed) [[ $VERSION == v4 || $VERSION == v5 || $VERSION == v6 ]] || { echo 'fh-fixed requires v4, v5, or v6' >&2; exit 2; } ;;
    *) echo "unknown group: $g" >&2; exit 2 ;;
  esac
done
if [[ ${MINAR_AUTH:-oauth} == apikey && $seen != ' minar ' ]]; then
  echo 'MINAR_AUTH=apikey requires TLG=minar' >&2; exit 2
fi
printf 'task=%s window=%s model=%s effort=%s groups=%s
' "$T" "$CW" "$MODEL" "$EFFORT" "${groups[*]}"
echo 'schedule=serial (one shared benchmark lock, no overlapping groups)'
if [[ ${TLG_DRY_RUN:-0} == 1 ]]; then
  if [[ $seen == *" minar "* ]]; then bash "$MAIN_RUNNER" --dry-run; fi
  exit 0
fi
[[ -f "$T/task.toml" ]] || { echo "task not synced: $T" >&2; exit 2; }
export TLG_MODEL=$MODEL TLG_EFFORT=$EFFORT CC_WINDOW=$CW
mkdir -p "$BENCH_HOME/bench-state/tl"
# Detach the queue, not each job. Keep one process holding the lock from
# route validation through final grading, including separately-launched groups.
if [[ ${TLG_SERIAL_WORKER:-0} != 1 ]]; then
  worker=$(realpath -- "${BASH_SOURCE[0]}")
  TLG_SERIAL_WORKER=1 setsid -f nohup bash "$worker" "$@" >> "$BENCH_HOME/bench-state/tl/queue-$RUN.log" 2>&1 < /dev/null
  exit 0
fi
exec 9>"$BENCH_HOME/bench-state/tl/serial.lock"
flock 9
CAPTURE=$(dirname -- "$MAIN_RUNNER")/eval-launch.mjs
STAGE=$BENCH_HOME/minar-pack-batch-main/stage/opt/minar
# Node 24 is the host-side offline collector; never execute staged Linux binaries on the host.
node -e 'process.exit(Number(process.versions.node.split(".")[0])>=24?0:1)' || { echo 'Node 24 required for benchmark capture' >&2; exit 2; }
cd "$S"
fh_port=${FHGW_PORT:-18900}; pi_port=${PIGW_PORT:-18902}; fixed_port=${TLG_FH_FIXED_PORT:-18907}
fh_log=${TLG_FH_LOG:-}; pi_log=${TLG_PI_LOG:-}; fixed_log=${TLG_FH_FIXED_LOG:-}
if [[ $VERSION == v4 ]]; then
  fh_port=${FHGW_PORT:-18905}; pi_port=${PIGW_PORT:-18906}
  fh_log=${TLG_FH_LOG:-$BENCH_HOME/bench-state/tl/v4-gw/fh/requests.jsonl}
  pi_log=${TLG_PI_LOG:-$BENCH_HOME/bench-state/tl/v4-gw/pi/requests.jsonl}
  fixed_log=${TLG_FH_FIXED_LOG:-$BENCH_HOME/bench-state/tl/v4-gw/fh-fixed/requests.jsonl}
fi
if [[ $VERSION == v5 ]]; then
  fh_port=${FHGW_PORT:-18915}; pi_port=${PIGW_PORT:-18916}; fixed_port=${TLG_FH_FIXED_PORT:-18917}
  fh_log=${TLG_FH_LOG:-$BENCH_HOME/bench-state/tl/v5-gw/fh/requests.jsonl}
  pi_log=${TLG_PI_LOG:-$BENCH_HOME/bench-state/tl/v5-gw/pi/requests.jsonl}
  fixed_log=${TLG_FH_FIXED_LOG:-$BENCH_HOME/bench-state/tl/v5-gw/fh-fixed/requests.jsonl}
fi
if [[ $VERSION == v6 ]]; then
  fh_port=${FHGW_PORT:-18925}; pi_port=${PIGW_PORT:-18926}; fixed_port=${TLG_FH_FIXED_PORT:-18927}
  fh_log=${TLG_FH_LOG:-$BENCH_HOME/bench-state/tl/v6-gw/fh/requests.jsonl}
  pi_log=${TLG_PI_LOG:-$BENCH_HOME/bench-state/tl/v6-gw/pi/requests.jsonl}
  fixed_log=${TLG_FH_FIXED_LOG:-$BENCH_HOME/bench-state/tl/v6-gw/fh-fixed/requests.jsonl}
fi
if [[ $VERSION == v4 || $VERSION == v5 || $VERSION == v6 || $MODEL != claude-sonnet-5-5 || $EFFORT != high ]]; then
  for g in "${groups[@]}"; do
    case "$g" in fh) port=$fh_port; log=$fh_log ;; pi) port=$pi_port; log=$pi_log ;; fh-fixed) port=$fixed_port; log=$fixed_log ;; *) continue ;; esac
    [[ $port =~ ^[0-9]{1,5}$ && -r $log ]] || { echo "$g requires a readable route log and valid gateway port" >&2; exit 2; }
    curl -fsS -m 5 "http://127.0.0.1:$port/routez" | python3 -I -c 'import json,sys; r=json.load(sys.stdin); sys.exit(0 if r==dict(model=sys.argv[1],effort=sys.argv[2],replay=True) else 2)' "$MODEL" "$EFFORT" || { echo "$g gateway route mismatch on $port" >&2; exit 2; }
  done
fi
for g in "${groups[@]}"; do
  route=(--ak "route_model=$MODEL" --ak "route_effort=$EFFORT")
  opts=(); script=$S/run_$g.sh; [[ $g == minar ]] && script=$MAIN_RUNNER
  case "$g" in
    cc) ;;
    minar) opts=("${route[@]}" --ak "context_window=$CW") ;;
    fh|fh-fixed)
      script=$S/run_freehand.sh; port=$fh_port; log=$fh_log
      if [[ $g == fh-fixed ]]; then port=$fixed_port; log=$fixed_log; opts+=(--ak "compaction_threshold=$((CW-RESERVE))"); fi
      opts+=("${route[@]}" --ak "gateway_port=$port" --ak "context_window=$CW")
      [[ -z $log ]] || opts+=(--ak "gateway_log=$log")
      export FHGW_PORT=$port ;;
    pi)
      opts=("${route[@]}" --ak "gateway_port=$pi_port" --ak "context_window=$CW" --ak "reserve_tokens=$RESERVE")
      [[ -z $pi_log ]] || opts+=(--ak "gateway_log=$pi_log")
      export PIGW_PORT=$pi_port ;;
  esac
  jobs=$BENCH_HOME/tl-jobs/$g/$RUN
  record=$BENCH_HOME/bench-state/tl/$g-$RUN.manifest
  [[ ! -e $jobs && ! -e $record ]] || { echo 'Use a fresh run tag' >&2; exit 2; }
  node "$CAPTURE" start --out "$record" --group "$g" --model "$MODEL" --effort "$EFFORT" \
    --window "$CW" --task "$T" --binary "$STAGE/bin/harness"
  rc=0
  JOBS_DIR="$jobs" bash "$script" "$T" deny "${opts[@]}" > "$BENCH_HOME/bench-state/tl/$g-$RUN.log" 2>&1 < /dev/null 9>&- || rc=$?
  node "$CAPTURE" finish --out "$record" --jobs "$jobs" --status "$rc"
  if (( rc != 0 )); then echo "$g failed; remaining groups not started" >&2; exit "$rc"; fi
done
