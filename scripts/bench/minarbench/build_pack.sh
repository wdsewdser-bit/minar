#!/bin/bash
# Make the folder that is mounted at /opt/minar in the task containers, from a published release (Linux x64).
# Usage: build_pack.sh <empty target folder> [version of Minar] [version of the Claude Code CLI]
set -euo pipefail
OUT=${1:?usage: build_pack.sh <empty target folder> [version of Minar] [version of the Claude Code CLI]}
VERSION=${2:-1.0.1}; CLAUDE=${3:-2.1.357}; NODE=v22.23.2
NAME=minar-$VERSION-linux-x64
mkdir -p "$OUT"; OUT=$(cd -- "$OUT" && pwd)
[[ -z $(ls -A "$OUT") ]] || { echo "$OUT is not empty" >&2; exit 2; }
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
get() { curl -fsSL --retry 3 -o "$TMP/${1##*/}" "$1"; }
check() { (cd "$TMP" && grep -F " $1" "$2" | sha256sum -c -); }
RELEASE=https://github.com/wdsewdser-bit/minar/releases/download/v$VERSION
get "$RELEASE/$NAME.tar.gz"; get "$RELEASE/SHA256SUMS"; check "$NAME.tar.gz" SHA256SUMS
get "https://nodejs.org/dist/$NODE/node-$NODE-linux-x64.tar.xz"; get "https://nodejs.org/dist/$NODE/SHASUMS256.txt"
check "node-$NODE-linux-x64.tar.xz" SHASUMS256.txt
mkdir -p "$OUT/bin" "$OUT/node" "$OUT/rpc"
tar xzf "$TMP/$NAME.tar.gz" -C "$TMP"; tar xJf "$TMP/node-$NODE-linux-x64.tar.xz" -C "$OUT/node" --strip-components=1
mv "$TMP/$NAME/harness" "$OUT/bin/"; mv "$TMP/$NAME/bridge" "$TMP/$NAME/runners" "$OUT/"
export PATH="$OUT/node/bin:$PATH"
(cd "$OUT/bridge/claude" && npm ci --omit=dev --no-audit --no-fund --loglevel=error)
npm install -g --prefix "$OUT/cli" "@anthropic-ai/claude-code@$CLAUDE" --no-audit --no-fund --loglevel=error
npm install --prefix "$OUT/rpc" ws --no-audit --no-fund --loglevel=error
"$OUT/bin/harness" --version; "$OUT/cli/bin/claude" --version
echo "Pack ready: export MINAR_PACK=$OUT"
