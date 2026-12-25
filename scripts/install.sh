#!/bin/sh
# Installs Minar for the current user on Linux or macOS, or updates it.
#
#   curl -fsSL https://github.com/wdsewdser-bit/minar/releases/latest/download/install.sh | sh
#
# With options: curl ... | sh -s -- --service

set -eu

REPOSITORY=https://github.com/wdsewdser-bit/minar
ROOT=${MINAR_INSTALL_DIR:-$HOME/.local/share/minar}
BIN=${MINAR_BIN_DIR:-$HOME/.local/bin}
UNIT=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/minar.service
AGENT=$HOME/Library/LaunchAgents/dev.minar.server.plist
NODE_NEEDED=22.18

usage() {
  cat <<EOF
Usage: install.sh [--version X.Y.Z | --archive FILE] [--service]
       install.sh --uninstall

  --version X.Y.Z  install this version instead of the newest one
  --archive FILE   install an archive that is already here
  --service        start Minar at sign-in, and again after an update
  --uninstall      remove Minar; settings and sessions in ~/.harness stay

The versions are in $ROOT (MINAR_INSTALL_DIR),
the commands harness and minar in $BIN (MINAR_BIN_DIR).
EOF
}

fail() {
  echo "install.sh: $*" >&2
  exit 1
}

platform() {
  case $(uname -s) in
    Linux) os=linux ;;
    Darwin) os=macos ;;
    *) fail "there is no archive for $(uname -s)" ;;
  esac
  case $(uname -m) in
    x86_64 | amd64) arch=x64 ;;
    aarch64 | arm64) arch=arm64 ;;
    *) fail "there is no archive for $(uname -m)" ;;
  esac
  if [ "$os" = linux ] && ldd --version 2>&1 | grep -qi musl; then
    fail "the program needs glibc, and this system has musl: build it from source"
  fi
  # A shell that runs under Rosetta calls Apple silicon x86_64.
  if [ "$os" = macos ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null)" = 1 ]; then arch=arm64; fi
  echo "$os-$arch"
}

# Fails before anything is changed.
check_service() {
  if [ "$(uname -s)" = Linux ] && ! systemctl --user show-environment >/dev/null 2>&1; then
    fail "--service needs systemd, and this session has none"
  fi
}

check_node() {
  command -v node >/dev/null || fail "Minar needs Node.js $NODE_NEEDED or later: https://nodejs.org"
  # shellcheck disable=SC2016
  node -e '
    const [have, need] = [process.versions.node, process.argv[1]].map((text) => text.split(".").map(Number));
    process.exit(have[0] > need[0] || (have[0] === need[0] && have[1] >= need[1]) ? 0 : 1);
  ' "$NODE_NEEDED" || fail "Minar needs Node.js $NODE_NEEDED or later, this is $(node --version): https://nodejs.org"
}

checksum() {
  if command -v sha256sum >/dev/null; then sha256sum <"$1"; else shasum -a 256 <"$1"; fi | cut -d ' ' -f 1
}

# Sets archive to a downloaded and checked file.
download() {
  command -v curl >/dev/null || fail "curl is missing"
  if [ -z "$version" ]; then
    # The page of the newest release forwards to .../releases/tag/v<version>.
    latest=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$REPOSITORY/releases/latest") || fail "cannot reach GitHub"
    version=${latest##*/v}
  fi
  name=minar-$version-$(platform).tar.gz
  from=$REPOSITORY/releases/download/v$version
  echo "Downloading $name"
  curl -fsSL --retry 3 -o "$temporary/$name" "$from/$name" || fail "cannot download $from/$name"
  curl -fsSL --retry 3 -o "$temporary/SHA256SUMS" "$from/SHA256SUMS" || fail "cannot download $from/SHA256SUMS"
  archive=$temporary/$name
  wanted=$(awk -v name="$name" '$2 == name { print $1 }' "$temporary/SHA256SUMS")
  [ "$wanted" = "$(checksum "$archive")" ] || fail "the checksum of $name is wrong"
}

# Puts the archive into its own directory and sets version and directory.
unpack() {
  mkdir -p "$ROOT/versions"
  new=$ROOT/versions/.new
  rm -rf "$new"
  mkdir "$new"
  tar -xzf "$archive" -C "$new" --strip-components=1 || fail "cannot unpack $archive"
  version=$("$new/harness" --version | cut -d ' ' -f 2)
  [ -n "$version" ] || fail "the program does not run on this system"
  directory=$ROOT/versions/$version
  rm -rf "$directory"
  mv "$new" "$directory"
}

# The packages that the Claude bridge needs. Versions with the same lock file share them: they take 350 MB.
install_packages() {
  bridge=$directory/bridge/claude
  packages=$ROOT/packages/$(checksum "$bridge/package-lock.json" | cut -c 1-16)
  if [ ! -d "$packages" ]; then
    echo "Installing the packages for Claude"
    rm -rf "$packages.new"
    mkdir -p "$packages.new"
    cp "$bridge/package.json" "$bridge/package-lock.json" "$packages.new"
    if ! (cd "$packages.new" && npm ci --omit=dev --no-audit --no-fund --loglevel=error); then
      rm -rf "$packages.new"
      echo "Claude cannot be used yet. Repair npm and run this script again; everything else works." >&2
      return
    fi
    mv "$packages.new" "$packages"
  fi
  ln -s "$packages/node_modules" "$bridge/node_modules"
}

# Makes the new version the current one, in one step.
switch() {
  node -e '
    const { renameSync, rmSync, symlinkSync } = require("node:fs");
    const [target, link] = process.argv.slice(1);
    rmSync(link + ".new", { force: true });
    symlinkSync(target, link + ".new");
    renameSync(link + ".new", link);
  ' "versions/$version" "$ROOT/current"
}

# The processes that run from a directory.
users_of() {
  if [ -d /proc/self ]; then
    find /proc/[0-9]*/exe -maxdepth 0 -lname "$1/*" 2>/dev/null | cut -d / -f 3
  else
    lsof -t "$1/harness" 2>/dev/null || true
  fi | xargs
}

# Removes other versions and the packages that none needs. A server that still runs needs its files.
remove_unused() {
  for old in "$ROOT"/versions/*; do
    if [ "$old" = "$directory" ]; then continue; fi
    users=$(users_of "$old")
    if [ -z "$users" ]; then
      rm -rf "$old"
    else
      echo "Minar ${old##*/} still runs (process $users). Stop it and start Minar again to use $version."
    fi
  done
  for old in "$ROOT"/packages/*; do
    used=
    for link in "$ROOT"/versions/*/bridge/claude/node_modules; do
      if [ "$(readlink "$link")" = "$old/node_modules" ]; then used=1; fi
    done
    if [ -z "$used" ]; then rm -rf "$old"; fi
  done
}

ours() {
  [ "$(readlink "$1" 2>/dev/null)" = "$ROOT/current/harness" ]
}

link_commands() {
  mkdir -p "$BIN"
  for name in harness minar; do
    if ours "$BIN/$name" || [ ! -e "$BIN/$name" ]; then
      ln -sf "$ROOT/current/harness" "$BIN/$name"
    else
      echo "$BIN/$name belongs to another program and stays as it is." >&2
    fi
  done
}

# Services do not read the files of a shell, so they get the PATH of this one: node, claude and git are on it.
systemd_unit() {
  mkdir -p "$(dirname "$UNIT")"
  cat >"$UNIT" <<EOF
[Unit]
Description=Minar

[Service]
ExecStart="$ROOT/current/harness" serve --no-open
WorkingDirectory=%h
Environment="PATH=$(printf %s "$PATH" | sed 's/%/%%/g')"
EnvironmentFile=-%h/.config/minar.env
Restart=on-failure
KillMode=mixed
TimeoutStopSec=30

[Install]
WantedBy=default.target
EOF
  if ! { systemctl --user daemon-reload && systemctl --user enable minar.service && systemctl --user restart minar.service; }; then
    fail "systemd did not start $UNIT"
  fi
  echo "Minar runs as a service: systemctl --user status minar"
  echo "To keep it running after you sign out: loginctl enable-linger"
}

launchd_agent() {
  xml() { printf %s "$1" | sed 's/&/\&amp;/g; s/</\&lt;/g'; }
  mkdir -p "$(dirname "$AGENT")" "$HOME/Library/Logs"
  cat >"$AGENT" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.minar.server</string>
  <key>ProgramArguments</key>
  <array><string>$(xml "$ROOT")/current/harness</string><string>serve</string><string>--no-open</string></array>
  <key>WorkingDirectory</key><string>$(xml "$HOME")</string>
  <key>EnvironmentVariables</key><dict><key>PATH</key><string>$(xml "$PATH")</string></dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ProcessType</key><string>Interactive</string>
  <key>AbandonProcessGroup</key><true/>
  <key>StandardErrorPath</key><string>$(xml "$HOME")/Library/Logs/minar.log</string>
</dict>
</plist>
EOF
  if launchctl bootout "gui/$(id -u)/dev.minar.server" 2>/dev/null; then
    # The new one cannot start before the old one has stopped.
    for _ in $(seq 30); do launchctl print "gui/$(id -u)/dev.minar.server" >/dev/null 2>&1 || break; sleep 1; done
  fi
  launchctl bootstrap "gui/$(id -u)" "$AGENT" || fail "launchd did not start $AGENT"
  echo "Minar runs as a service. Its log: ~/Library/Logs/minar.log"
}

uninstall() {
  if [ -e "$UNIT" ]; then
    systemctl --user disable --now minar.service || true
    rm -f "$UNIT"
    systemctl --user daemon-reload || true
  fi
  if [ -e "$AGENT" ]; then
    launchctl bootout "gui/$(id -u)/dev.minar.server" || true
    rm -f "$AGENT"
  fi
  for old in "$ROOT"/versions/*; do
    users=$(users_of "$old")
    [ -z "$users" ] || fail "Minar ${old##*/} still runs (process $users): stop it first"
  done
  for name in harness minar; do if ours "$BIN/$name"; then rm -f "$BIN/$name"; fi; done
  rm -rf "$ROOT/versions" "$ROOT/packages" "$ROOT/current"
  rmdir "$ROOT" 2>/dev/null || true
  echo "Minar is removed. Settings and sessions are still in ~/.harness."
}

# The line that puts the commands on the PATH, for the file that a terminal of this system reads.
path_line() {
  case $(uname -s):${SHELL:-} in
    Darwin:*) file='~/.zprofile' ;;
    *:*/zsh) file='~/.zshrc' ;;
    *) file='~/.bashrc' ;;
  esac
  echo "To find the commands harness and minar, run this line once and open a new terminal:"
  echo "  echo 'export PATH=\"$BIN:\$PATH\"' >> $file"
}

main() {
  version=
  archive=
  service=
  while [ $# -gt 0 ]; do
    case $1 in
      --version) version=${2#v}; shift ;;
      --archive) archive=$2; shift ;;
      --service) service=1 ;;
      --uninstall) uninstall; return ;;
      --help | -h) usage; return ;;
      *) usage >&2; exit 2 ;;
    esac
    shift
  done
  if [ -n "$service" ]; then check_service; fi
  check_node
  temporary=$(mktemp -d)
  trap 'rm -rf "$temporary"' EXIT
  [ -n "$archive" ] || download
  unpack
  install_packages
  switch
  link_commands
  echo "Minar $version is installed."
  if [ -n "$service" ] || [ -e "$UNIT" ] || [ -e "$AGENT" ]; then
    if [ "$(uname -s)" = Darwin ]; then launchd_agent; else systemd_unit; fi
  else
    echo "Start it with: harness serve"
  fi
  remove_unused
  case :$PATH: in *:"$BIN":*) ;; *) path_line ;; esac
}

# At the end, so that an incomplete download does nothing.
main "$@"
