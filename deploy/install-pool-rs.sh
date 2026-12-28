#!/usr/bin/env bash
# Install-Pool-Rs.ps1 on Linux: installs a build of the port into <root>/pool-rs/<version>/ and
# points <root>/pool-rs/current at it; with --units, writes the systemd units that stand in for
# the Windows tasks.
#
#   install-pool-rs.sh --root <dir> --exe <target/release/pools-rs> --version <v> [--live] [--units]
#   install-pool-rs.sh --root <dir> --use <v> [--live]          (a rollback to an installed version)
#
# 1. Copies pools-rs (and pools-shadow beside it) into <root>/pool-rs/<v>/ with build.json (its
#    SHA-256 and the commit). A version is never replaced: the same version again must be the same
#    file.
# 2. Writes pool-rs.json ("current", "previous"; "tailnet" is kept) and the `current` link.
# 3. With --units (sudo): /etc/systemd/system/agent-pools-{service,gateway,tunnel,backup,client-release}
#    .service and the timers of the last two, running as the invoking user. A unit written for the
#    first time is left disabled, as a new task is on Windows (`systemctl enable --now <unit>`).
#    Each unit starts <root>/pool-rs/current/pools-rs, so a new version needs only a restart
#    (deploy/restart-pool-rs.sh).
#
# The live install is $AGENT_POOLS_ROOT (default ~/AgentPools): refused without --live, and
# anything else must be a rehearsal (state/rehearsal.json) outside it, as the program refuses it.
set -euo pipefail

root= exe= version= use= live=0 units=0
while (($#)); do
  case $1 in
    --root) root=$2; shift 2 ;;
    --exe) exe=$2; shift 2 ;;
    --version) version=$2; shift 2 ;;
    --use) use=$2; shift 2 ;;
    --live) live=1; shift ;;
    --units) units=1; shift ;;
    *) echo "unknown argument $1" >&2; exit 2 ;;
  esac
done
[[ -n $root ]] || { echo "--root is required" >&2; exit 2; }
if [[ -n $use ]]; then
  [[ -z $exe && -z $version ]] || { echo "--use takes no --exe or --version" >&2; exit 2; }
else
  [[ -n $exe && -n $version ]] || { echo "--exe and --version are required (or --use)" >&2; exit 2; }
fi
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

if [[ -n $use ]]; then
  set_current "$use"
  echo "deploy/restart-pool-rs.sh runs it"
  exit 0
fi

exe=$(realpath "$exe")
shadow=$(dirname "$exe")/pools-shadow
[[ -x $shadow ]] || { echo "$shadow is missing: build both binaries (cargo build -p pools-shadow --release)" >&2; exit 1; }
hash=$(sha256sum "$exe" | cut -d' ' -f1)
dir=$home_dir/$version
if [[ -d $dir ]]; then
  had=$(jq -r '.sha256 // ""' "$dir/build.json" 2>/dev/null || true)
  [[ $had == "$hash" ]] || { echo "$dir exists with another build; versions are not replaced" >&2; exit 1; }
  echo "version $version is already installed (same build)"
else
  repo=$(cd "$(dirname "$0")/.." && pwd)
  mkdir "$dir"
  install -m 755 "$exe" "$dir/pools-rs"
  install -m 755 "$shadow" "$dir/pools-shadow"
  commit=$(git -C "$repo" rev-parse HEAD 2>/dev/null || echo "")
  dirty=false; [[ -n $(git -C "$repo" status --porcelain 2>/dev/null) ]] && dirty=true
  jq -n --arg version "$version" --arg sha256 "$hash" --arg commit "$commit" --argjson dirty "$dirty" \
    --arg at "$(date -u +%Y-%m-%dT%H:%M:%S.%3NZ)" \
    '{version: $version, sha256: $sha256, commit: $commit, dirty: $dirty, installedAt: $at}' > "$dir/build.json"
  echo "installed $version in $dir"
fi
set_current "$version"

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
