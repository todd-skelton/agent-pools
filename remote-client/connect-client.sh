#!/usr/bin/env bash
# Installs the pool's local client (the splitter) on Linux, as Bootstrap-SignedInCode.ps1 does on
# Windows. Run it from a clone of this repository after `connect-machine.sh init --store file`, once
# the pool's owner registered the key. No root and no local build. The key stays in
# ~/.agent-pools/machine-key and is never printed.
set +x
set -euo pipefail
umask 077
export LC_ALL=C

base=$HOME/.agent-pools
client=$base/claude-split
claude=${CLAUDE_CONFIG_DIR:-$HOME/.claude}
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
release_key=$here/../shadow/src/client_release/release-key.pem
platform=linux-x64
scratch=

die() { printf '%s\n' "$1" >&2; exit 1; }
usage() {
  cat >&2 <<'USAGE'
Usage: connect-client.sh install [--release client-<sha>] [--port PORT]
       connect-client.sh status | uninstall
USAGE
  exit 2
}
trap '[[ -z $scratch ]] || rm -rf -- "$scratch"' EXIT
trap 'exit 1' HUP INT TERM

# The build the systemd unit starts for this client.
installed() {
  local unit line
  for unit in "${XDG_CONFIG_HOME:-$HOME/.config}"/systemd/user/*.service; do
    [[ -f $unit ]] || continue
    line=$(grep -F -- " serve-claude-split \"$client\"" "$unit" | head -n 1) || continue
    line=${line#ExecStart=\"}
    printf '%s' "${line%%\"*}"
    return
  done
  return 1
}

# GET <path> from the pool into <file>; prints the HTTP status. The key travels on stdin.
pool() {
  "$base/bin/print-machine-key" | { printf 'Authorization: Bearer '; cat; printf '\n'; } |
    curl -q --silent --proto '=https' --noproxy '*' --connect-timeout 30 --max-time 900 --max-redirs 0 \
      -H @- -o "$2" -w '%{http_code}' "$url$1"
}

install_client() {
  local release='' port=8326 code file sha size actual exe
  while (($#)); do
    case $1 in
      --release) (($# >= 2)) || usage; release=$2; shift 2 ;;
      --port) (($# >= 2)) || usage; port=$2; shift 2 ;;
      *) usage ;;
    esac
  done
  [[ -z $release || $release =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ ]] || die 'Invalid release name.'
  [[ $port =~ ^[0-9]{4,5}$ ]] && ((port >= 1024 && port <= 65535)) || die 'The port must be from 1024 to 65535.'
  [[ $(uname -s)/$(uname -m) == Linux/x86_64 ]] || die 'This client is built for Linux on x86-64 only.'
  local tool
  for tool in curl jq openssl sha256sum systemctl; do
    command -v "$tool" >/dev/null || die "Install $tool first."
  done
  systemctl --user show-environment >/dev/null 2>&1 || die 'The client needs a systemd user session (systemctl --user).'
  [[ -f $base/machine.json ]] || die 'Run connect-machine.sh init --store file first.'
  [[ $(jq -r .store "$base/machine.json") == file ]] ||
    die 'A service cannot count on an unlocked Secret Service: set this machine up again with connect-machine.sh init --store file.'
  url=$(jq -er .url "$base/machine.json")

  scratch=$(mktemp -d)
  code=$(pool "/v1/agent-pools/client${release:+/$release}" "$scratch/envelope") || die 'The pool did not answer.'
  case $code in
    200) ;;
    401) die "The pool does not know this machine's key; its owner has to register it. Do not retry in a loop." ;;
    404) die "The pool offers no such client release; its owner approves one with 'client-release approve'." ;;
    *) die "The pool answered HTTP $code." ;;
  esac
  # What CI signed, checked with the key in this clone, as the client checks its updates.
  jq -jer .manifest "$scratch/envelope" > "$scratch/manifest"
  jq -jer .signature "$scratch/envelope" | openssl base64 -d -A > "$scratch/signature"
  openssl pkeyutl -verify -rawin -pubin -inkey "$release_key" -in "$scratch/manifest" -sigfile "$scratch/signature" >/dev/null 2>&1 ||
    die "The client release is not signed with this repository's key; nothing was installed."
  local version
  version=$(jq -er .version "$scratch/manifest")
  [[ -z $release || $release == "$version" ]] || die "The pool answered with $version instead."
  file=$(jq -er --arg p "$platform" '.builds[$p].file' "$scratch/manifest") || die "$version has no $platform build."
  sha=$(jq -er --arg p "$platform" '.builds[$p].sha256' "$scratch/manifest")
  size=$(jq -er --arg p "$platform" '.builds[$p].size' "$scratch/manifest")
  [[ $version =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ && $file =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ && $sha =~ ^[0-9a-f]{64}$ ]] || die 'Invalid client release.'
  code=$(pool "/v1/agent-pools/client/$version/$file" "$scratch/build") || die 'The download stopped; run this again.'
  [[ $code == 200 ]] || die "The pool answered HTTP $code for $file."
  actual=$(sha256sum "$scratch/build" | cut -d ' ' -f 1)
  [[ $actual == "$sha" && $(stat -c %s "$scratch/build") == "$size" ]] || die 'The download does not match the signed release; nothing was installed.'
  printf 'Downloaded %s (sha256 %s).\n' "$version" "$sha"

  mkdir -p "$client/bin/$sha"
  chmod 700 "$client"
  exe=$client/bin/$sha/pools-rs
  install -m 700 "$scratch/build" "$exe.new"
  mv -f "$exe.new" "$exe"
  if [[ -f $client/splitter.json ]]; then
    [[ $(jq -r .poolOrigin "$client/splitter.json") == "$url" ]] || die 'The installed client belongs to another pool; uninstall it first.'
  else
    jq -n --arg url "$url" --argjson port "$port" '{schema:"claude-splitter/v1", poolOrigin:$url, port:$port, codexRemote:true}' > "$client/splitter.json"
  fi
  "$exe" init-claude-split "$client"
  # It answers and reaches the pool before Claude's settings name it.
  "$exe" client-service install "$client"
  "$exe" claude-settings apply "$client" "$claude"
  "$exe" claude-models configure "$client" "$claude" >/dev/null
  # Again, so that it serves the models it was just given.
  "$exe" client-service install "$client"
  "$exe" check-claude-split "$client"
  if [[ $(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null) != yes ]]; then
    printf 'It runs only while you are signed in. To keep it running: sudo loginctl enable-linger %s\n' "$(id -un)"
  fi
  printf 'Client installed. To use Claude, sign in as yourself: claude auth login --claudeai\n'
}

uninstall_client() {
  local exe
  exe=$(installed) || die 'No client is installed here.'
  "$exe" codex-remote off "$client" || printf 'Turn Codex remote control off yourself: codex app-server daemon disable-remote-control\n'
  "$exe" claude-models disable "$client" "$claude" >/dev/null
  "$exe" claude-settings restore "$client" "$claude"
  "$exe" client-service remove "$client"
  printf 'Client removed. Its settings and backups stay in %s.\n' "$client"
}

(($# >= 1)) || usage
cmd=$1; shift
case $cmd in
  install) install_client "$@" ;;
  status) (($# == 0)) || usage
    exe=$(installed) || die 'No client is installed here.'
    "$exe" check-claude-split "$client" ;;
  uninstall) (($# == 0)) || usage; uninstall_client ;;
  *) usage ;;
esac
