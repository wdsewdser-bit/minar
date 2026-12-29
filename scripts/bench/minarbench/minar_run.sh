#!/bin/bash
# minar_run.sh <start|run|finish> ; env: MINAR_WORKDIR MINAR_FEATURES_JSON MINAR_PORT MINAR_LOGS
# Never echoes secrets. CLAUDE_CODE_OAUTH_TOKEN is only inherited through the environment.
if [ -n "$MINAR_KEEP_NODE" ]; then export PATH=$PATH:/opt/minar/cli/bin:/opt/minar/bin:/opt/minar/node/bin; else export PATH=/opt/minar/node/bin:/opt/minar/cli/bin:/opt/minar/bin:$PATH; fi
unset LD_LIBRARY_PATH ANTHROPIC_API_KEY ANTHROPIC_BASE_URL ANTHROPIC_AUTH_TOKEN
# Since 1.0 the program looks for bridge/ and runners/ beside itself only; the pack has it in bin/.
export HARNESS_HOME=/tmp/hh HARNESS_PORT=${MINAR_PORT:-18787} HARNESS_RESOURCE_DIR=/opt/minar
export CLAUDE_CODE_ENTRYPOINT=minar-bench CLAUDE_CONFIG_DIR=/tmp/claude-cfg
export CLAUDE_EXE=/opt/minar/cli/bin/claude
CW=${MINAR_CONTEXT_WINDOW:-256000}
LOGS=${MINAR_LOGS:-/logs/agent}; URL=http://127.0.0.1:$HARNESS_PORT; PIDF=/tmp/minar-serve.pid
mkdir -p "$LOGS" /tmp/claude-cfg
case "$1" in
start)
  rm -rf /tmp/hh; mkdir -p /tmp/hh; cp /tmp/minar-config.json /tmp/hh/config.json
  cd /opt/minar
  nohup harness serve --no-open --port $HARNESS_PORT --config /tmp/hh/config.json >"$LOGS/serve.log.raw" 2>&1 &
  echo $! > $PIDF
  for i in $(seq 1 120); do
    if node -e "fetch('$URL/healthz').then(r=>process.exit(r.ok?0:1)).catch(()=>process.exit(1))"; then ok=1; break; fi
    sleep 0.5
  done
  [ -n "$ok" ] || { echo "healthz timeout" >&2; exit 11; }
  cd "$MINAR_WORKDIR" || exit 12
  harness sessions --url $URL >/dev/null 2>&1   # triggers local login -> $HARNESS_HOME/cli-token
  harness session create --cwd "$MINAR_WORKDIR" --title minar-bench --tier high --effort "${MINAR_EFFORT:-medium}" --no-auto-tier --policy auto_approve \
    --features-json "$MINAR_FEATURES_JSON" --json --url $URL >"$LOGS/session.json" || exit 13
  node -e "console.log(JSON.parse(require('fs').readFileSync('$LOGS/session.json','utf8')).session_id)" >"$LOGS/session.id" || exit 14
  getcw() { node /tmp/minar_rpc.mjs $HARNESS_PORT session.get "{\"session_id\":\"$(cat $LOGS/session.id)\"}" | node -e "const d=JSON.parse(require('fs').readFileSync(0,'utf8'));console.log(JSON.stringify(d.context_usage))"; }
  getcw >"$LOGS/context_window.default.json" || exit 16
  EFF=$(node -e "console.log(JSON.parse(require('fs').readFileSync('$LOGS/context_window.default.json','utf8')).context_window)")
  if [ "$EFF" != "$CW" ]; then
    RPC_MUTATE=1 node /tmp/minar_rpc.mjs $HARNESS_PORT provider.set_context_window "{\"provider_id\":\"claude-bridge\",\"context_window\":$CW}" >"$LOGS/context_window.set.json" || exit 15
  fi
  getcw >"$LOGS/context_window.get.json" || exit 16
  # Benchmarks must not be auto-paused by the account-level quota wrap-up.
  RPC_MUTATE=1 node /tmp/minar_rpc.mjs $HARNESS_PORT quota.automation.set '{"config":{"enabled":false}}' >"$LOGS/quota_automation.set.json" || exit 17
  grep -q '"enabled": *false' "$LOGS/quota_automation.set.json" || exit 17
  echo "session $(cat $LOGS/session.id)"
  ;;
run)
  cd "$MINAR_WORKDIR" || exit 12
  SID=$(cat "$LOGS/session.id")
  harness run "$(cat /tmp/minar-instruction.txt)" --session "$SID" --json --url $URL >"$LOGS/run.jsonl" 2>"$LOGS/run.stderr.raw"
  rc=$?; echo "$rc" >"$LOGS/run.exit"; exit $rc
  ;;
finish)
  if [ -f $PIDF ]; then
    PID=$(cat $PIDF)
    kill -INT $PID 2>/dev/null
    for i in $(seq 1 60); do kill -0 $PID 2>/dev/null || break; sleep 0.5; done
    if kill -0 $PID 2>/dev/null; then echo "serve did not exit on SIGINT; killing" >>"$LOGS/serve.log.raw"; kill -KILL $PID; echo forced >"$LOGS/serve.exit"; else echo graceful >"$LOGS/serve.exit"; fi
    rm -f $PIDF
  fi
  for f in database.sqlite database.sqlite-wal database.sqlite-shm; do [ -f /tmp/hh/data/$f ] && cp /tmp/hh/data/$f "$LOGS/$f"; done
  pkill -f "bridge/claude/main.mjs" 2>/dev/null
  exit 0
  ;;
esac
