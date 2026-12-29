#!/usr/bin/env bash
# Install-Pool-Rs.ps1 on Linux: installs a build of the port into <root>/pool-rs/<version>/ and
# points <root>/pool-rs/current at it; with --units, writes the systemd units that stand in for
# the Windows tasks.
#
#   install-pool-rs.sh --root <dir> --exe <target/release/pools-rs> --version <v> [--live] [--units]
#   install-pool-rs.sh --root <dir> --use <v> [--live]          (a rollback to an installed version)
#   ... either with --select-proxy [--canary-sha256 <hash>]     (the version's proxy too)
#   install-pool-rs.sh --root <dir> --rollback-proxy [--live]   (back to the proxy before)
#
# 1. Copies pools-rs, pools-shadow and the pool-proxy beside it into <root>/pool-rs/<v>/ with
#    build.json (their SHA-256 values and the commit). A version is never replaced: the same
#    version again must be the same files.
# 2. Writes pool-rs.json ("current", "previous"; "tailnet" is kept) and updates the `current` link.
#    Which proxy runs (state/install.json's proxyBinary) does not change, and is said.
# 3. With --units (sudo): /etc/systemd/system/agent-pools-{service,gateway,tunnel,backup,client-release}
#    .service and the timers of the last two, running as the invoking user. A unit written for the
#    first time is left disabled, as a new task is on Windows (`systemctl enable --now <unit>`).
#    Each unit starts <root>/pool-rs/current/pools-rs, so a new version needs only a restart.
#
# --select-proxy points proxyBinary at the version's pool-proxy. On the live install that needs, or
# nothing is changed:
#   - `token-refresh-owner: true` in proxy.yaml, set by hand: the proxy refreshes the tokens, and
#     no other proxy may use its auth-dir;
#   - --canary-sha256, the SHA-256 of the pool-proxy build that passed the canary: this build.
# state/proxy-cutover.json records it with the proxy it replaces and that build's SHA-256. The
# service checks the same before it retires a running proxy (shadow/src/live/mod.rs, check_proxy).
# --rollback-proxy selects that recorded proxy again. Either takes effect at the service's next
# start, whatever starts it.
#
# The live install is $AGENT_POOLS_ROOT (default ~/AgentPools): refused without --live, and
# anything else must be a rehearsal (state/rehearsal.json) outside it, as the program refuses it.
set -euo pipefail

root= exe= version= use= live=0 units=0 select_proxy=0 canary_sha= rollback_proxy=0
while (($#)); do
  case $1 in
    --root) root=$2; shift 2 ;;
    --exe) exe=$2; shift 2 ;;
    --version) version=$2; shift 2 ;;
    --use) use=$2; shift 2 ;;
    --select-proxy) select_proxy=1; shift ;;
    --canary-sha256) canary_sha=${2,,}; shift 2 ;;
    --rollback-proxy) rollback_proxy=1; shift ;;
    --live) live=1; shift ;;
    --units) units=1; shift ;;
    *) echo "unknown argument $1" >&2; exit 2 ;;
  esac
done
[[ -n $root ]] || { echo "--root is required" >&2; exit 2; }
if ((rollback_proxy)); then
  [[ -z $exe$version$use$canary_sha ]] && ((!select_proxy && !units)) || { echo "--rollback-proxy takes only --root and --live" >&2; exit 2; }
elif [[ -n $use ]]; then
  [[ -z $exe && -z $version ]] || { echo "--use takes no --exe or --version" >&2; exit 2; }
else
  [[ -n $exe && -n $version ]] || { echo "--exe and --version are required (or --use)" >&2; exit 2; }
fi
[[ -z $canary_sha ]] || ((select_proxy)) || { echo "--canary-sha256 goes with --select-proxy" >&2; exit 2; }
for v in "$version" "$use"; do
  [[ -z $v || $v =~ ^[0-9A-Za-z][0-9A-Za-z._-]*$ ]] || { echo "bad version $v" >&2; exit 2; }
done

# Resolve-PoolRoot.
root=$(realpath "$root")
live_root=$(realpath -m "${AGENT_POOLS_ROOT:-$HOME/AgentPools}")
is_live=0; [[ $root == "$live_root" ]] && is_live=1
if ((is_live && !live)); then echo "$root is the live install: pass --live (cutover only)" >&2; exit 1; fi
if ((!is_live && live)); then echo "--live names the live install, and $root is not it" >&2; exit 1; fi
if ((!is_live)); then
  [[ -f $root/state/rehearsal.json ]] || { echo "$root is not a rehearsal (state/rehearsal.json is missing)" >&2; exit 1; }
  case "$root/" in "$live_root/"*) echo "$root overlaps the live install" >&2; exit 1 ;; esac
  case "$live_root/" in "$root/"*) echo "$root overlaps the live install" >&2; exit 1 ;; esac
fi

home_dir=$root/pool-rs
settings=$home_dir/pool-rs.json
install=$root/state/install.json
cutover=$root/state/proxy-cutover.json
mkdir -p "$home_dir"
[[ -f $settings ]] || echo '{}' > "$settings"

set_current() {
  local v=$1
  [[ -x $home_dir/$v/pools-rs ]] || { echo "version $v is not installed in $home_dir" >&2; exit 1; }
  local tmp
  tmp=$(mktemp "$settings.XXXXXX")
  jq --arg v "$v" '(if .current and .current != $v then .previous = .current else . end) | .current = $v' "$settings" > "$tmp"
  mv -f "$tmp" "$settings"
  ln -sfn "$v" "$home_dir/.current.new" && mv -Tf "$home_dir/.current.new" "$home_dir/current"
  echo "current: $v (previous: $(jq -r '.previous // ""' "$settings"))"
}

# install.json's proxyBinary, or the default the service takes without one.
selected_proxy() {
  jq -e 'type == "object"' "$install" > /dev/null || { echo "$install is missing or is not a JSON object" >&2; return 1; }
  jq -r '.proxyBinary // "pool-rs/current/pool-proxy"' "$install"
}
at_root() { if [[ $1 == /* ]]; then echo "$1"; else echo "$root/$1"; fi; }
legacy_proxy() { if [[ -f $cutover ]]; then jq -r '.legacyProxyBinary // ""' "$cutover"; fi; }
write_proxy_binary() {
  local tmp
  tmp=$(mktemp "$install.XXXXXX")
  jq --arg p "$1" '.proxyBinary = $p' "$install" > "$tmp"
  mv -f "$tmp" "$install"
}

# Exits unless the pool-proxy file $1 may be selected: what check_proxy asks of it in the service.
check_cutover() {
  local file=$1 yaml=$root/proxy.yaml hash was
  [[ -x $file ]] || { echo "$file is not there" >&2; exit 1; }
  was=$(selected_proxy) || exit 1
  # Before the first cutover no proxy ran that could be gone back to.
  if [[ -f $cutover && ! -x $(at_root "$was") ]]; then
    echo "the selected proxy $was is not there, so nothing could be rolled back to" >&2; exit 1
  fi
  ((is_live)) || return 0
  hash=$(sha256sum "$file" | cut -d' ' -f1)
  [[ -n $canary_sha ]] || { echo "--select-proxy on the live install needs --canary-sha256: the SHA-256 of the pool-proxy build that passed the canary" >&2; exit 1; }
  [[ $canary_sha == "$hash" ]] || { echo "$file is $hash, not the build that passed the canary ($canary_sha)" >&2; exit 1; }
  if [[ $(grep -c '^token-refresh-owner:' "$yaml") != 1 ]] || ! grep -qE '^token-refresh-owner: +true( +#.*)?[[:space:]]*$' "$yaml"; then
    echo "$yaml does not have the line 'token-refresh-owner: true': nothing would refresh the tokens" >&2; exit 1
  fi
}

# Points proxyBinary at version $1's pool-proxy (check_cutover passed). The record goes first: alone
# it selects nothing.
select_proxy_of() {
  local binary=pool-rs/$1/pool-proxy
  local was legacy="" legacy_sha="" tmp
  was=$(selected_proxy)
  if [[ -f $cutover ]]; then
    legacy=$was
    legacy_sha=$(sha256sum "$(at_root "$legacy")" | cut -d' ' -f1)
  fi
  tmp=$(mktemp "$cutover.XXXXXX")
  jq -n --arg proxyBinary "$binary" --arg canarySha256 "$canary_sha" --arg legacyProxyBinary "$legacy" --arg legacySha256 "$legacy_sha" --arg at "$(date -u +%Y-%m-%dT%H:%M:%S.%3NZ)" \
    'def set: if . == "" then null else . end; {proxyBinary: $proxyBinary, canarySha256: $canarySha256, legacyProxyBinary: ($legacyProxyBinary | set), legacySha256: ($legacySha256 | set), selectedAt: $at}' > "$tmp"
  mv -f "$tmp" "$cutover"
  write_proxy_binary "$binary"
  echo "proxy: $binary selected (was $was); the service's next start switches to it, whatever starts it"
  if [[ -n $legacy ]]; then echo "back to the previous proxy: $0 --root $root --rollback-proxy$( ((is_live)) && echo ' --live' ), then restart the service"; fi
}

if ((rollback_proxy)); then
  was=$(selected_proxy)
  legacy=$(legacy_proxy)
  [[ -n $legacy ]] || { echo "$cutover names no proxy to go back to" >&2; exit 1; }
  [[ -x $(at_root "$legacy") ]] || { echo "the previous proxy $legacy is not there" >&2; exit 1; }
  write_proxy_binary "$legacy"
  echo "proxy: $legacy selected (was $was); sudo systemctl restart agent-pools-service switches to it"
  echo "the service starts it only while it is the build legacySha256 names and proxy.yaml has token-refresh-owner: true"
  exit 0
fi

if [[ -n $use ]]; then
  if ((select_proxy)); then check_cutover "$home_dir/$use/pool-proxy"; fi
  set_current "$use"
  if ((select_proxy)); then select_proxy_of "$use"; else echo "proxy: $(selected_proxy), not changed"; fi
  echo "sudo systemctl restart agent-pools-service agent-pools-gateway runs it"
  exit 0
fi

exe=$(realpath "$exe")
shadow=$(dirname "$exe")/pools-shadow
[[ -x $shadow ]] || { echo "$shadow is missing: build both binaries (cargo build -p pools-shadow --release)" >&2; exit 1; }
proxy=$(dirname "$exe")/pool-proxy
[[ -x $proxy ]] || { echo "$proxy is missing: build pool-proxy too (cargo build --release --manifest-path pool-proxy/Cargo.toml --target-dir target)" >&2; exit 1; }
if ((select_proxy)); then check_cutover "$proxy"; fi
hash=$(sha256sum "$exe" | cut -d' ' -f1)
proxy_hash=$(sha256sum "$proxy" | cut -d' ' -f1)
dir=$home_dir/$version
if [[ -d $dir ]]; then
  had=$(jq -r '.sha256 // ""' "$dir/build.json" 2>/dev/null || true)
  had_proxy=$(jq -r '.proxySha256 // ""' "$dir/build.json" 2>/dev/null || true)
  [[ $had == "$hash" && $had_proxy == "$proxy_hash" ]] || { echo "$dir exists with another build; versions are not replaced" >&2; exit 1; }
  echo "version $version is already installed (same build)"
else
  repo=$(cd "$(dirname "$0")/.." && pwd)
  mkdir "$dir"
  install -m 755 "$exe" "$dir/pools-rs"
  install -m 755 "$shadow" "$dir/pools-shadow"
  install -m 755 "$proxy" "$dir/pool-proxy"
  commit=$(git -C "$repo" rev-parse HEAD 2>/dev/null || echo "")
  dirty=false; [[ -n $(git -C "$repo" status --porcelain 2>/dev/null) ]] && dirty=true
  jq -n --arg version "$version" --arg sha256 "$hash" --arg proxySha256 "$proxy_hash" --arg commit "$commit" --argjson dirty "$dirty" \
    --arg at "$(date -u +%Y-%m-%dT%H:%M:%S.%3NZ)" \
    '{version: $version, sha256: $sha256, proxySha256: $proxySha256, commit: $commit, dirty: $dirty, installedAt: $at}' > "$dir/build.json"
  echo "installed $version in $dir"
fi
set_current "$version"
if ((select_proxy)); then select_proxy_of "$version"; else echo "proxy: $(selected_proxy), not changed"; fi

((units)) || exit 0

# Get-PoolRsTasks: key, command, whether it takes --live, restart, nice, description.
user=$(id -un)
# A build or another service that fills the host's memory must not take the pool with it: the
# slice keeps memory for the pool's units, and the kernel ends other processes first.
sudo tee /etc/systemd/system/agentpools.slice > /dev/null <<'EOF'
[Unit]
Description=Agent Pools on Corten: memory and CPU for the pool's units.

[Slice]
MemoryMin=1G
CPUWeight=300
EOF
live_arg=; ((live)) && live_arg=" --live"
write_unit() {
  local key=$1 command=$2 takes_live=$3 extra=$4 description=$5
  local unit=/etc/systemd/system/agent-pools-$key.service
  local args="$command $root"
  [[ $takes_live == yes ]] && args+=$live_arg
  local new=0; [[ -f $unit ]] || new=1
  sudo tee "$unit" > /dev/null <<EOF
[Unit]
Description=$description
After=network-online.target
Wants=network-online.target

[Service]
User=$user
WorkingDirectory=$root
Environment=AGENT_POOLS_ROOT=$live_root
ExecStart=$home_dir/current/pools-rs $args
Slice=agentpools.slice
OOMScoreAdjust=-900
OOMPolicy=continue
$extra
EOF
  if ((new)); then echo "unit agent-pools-$key: written, disabled ($command)"; else echo "unit agent-pools-$key: rewritten ($command)"; fi
}

# The guardian stops its service gracefully on SIGTERM and leaves the proxy running for the next
# service to adopt, so only the guardian is signalled (KillMode=process).
write_unit service guardian yes "Restart=always
RestartSec=5
KillMode=process
TimeoutStopSec=40

[Install]
WantedBy=multi-user.target" 'Agent Pools on Corten: the guardian, the service and the proxy.'
write_unit gateway serve-gateway yes "Restart=always
RestartSec=10
Nice=5

[Install]
WantedBy=multi-user.target" 'Agent Pools on Corten: the public gateway.'
write_unit tunnel tunnel no "Restart=always
RestartSec=10
Nice=5

[Install]
WantedBy=multi-user.target" 'Agent Pools on Corten: cloudflared for the public gateway hostname.'
write_unit backup backup no "Type=oneshot
Nice=10
TimeoutStartSec=600" 'Agent Pools on Corten: the owner-only backup of the credentials and state.'

timer=/etc/systemd/system/agent-pools-backup.timer
sudo tee "$timer" > /dev/null <<'EOF'
[Unit]
Description=Agent Pools on Corten: the daily backup.

[Timer]
OnCalendar=*-*-* 03:30
Persistent=true

[Install]
WantedBy=timers.target
EOF
echo "unit agent-pools-backup.timer: written (daily 03:30, and at boot when one was missed)"

write_unit client-release 'client-release follow' yes "Type=oneshot
Nice=10
TimeoutStartSec=900" 'Agent Pools on Corten: approves a new client release, which the machines then install.'
sudo tee /etc/systemd/system/agent-pools-client-release.timer > /dev/null <<'EOF'
[Unit]
Description=Agent Pools on Corten: looks for a new client release.

[Timer]
OnCalendar=*:0/10
RandomizedDelaySec=60

[Install]
WantedBy=timers.target
EOF
echo "unit agent-pools-client-release.timer: written (every 10 minutes)"
sudo systemctl daemon-reload
