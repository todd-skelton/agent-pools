#!/usr/bin/env bash
# The Linux half of Move-Pool-Host.ps1, which sends this file over ssh and runs it there. Each
# command acts on one install root that install-pool-rs.sh has installed (pool-rs/current) and
# whose systemd units (agent-pools-<key>.service) run that root.
#
#   check    <root> <port>...         the root is installed, its units stopped, the ports free
#   receive  <root>                   a tar on stdin, unpacked into the root (times kept)
#   remove   <root>                   relative paths on stdin, deleted
#   clear    <root> <dir>             <root>/<dir>/* deleted (auth/: no stale credential stays)
#   hash     <root>                   relative paths on stdin -> "sha256  path"
#   sizes    <root>                   relative paths on stdin -> "size path"
#   list     <root>                   every file but the builds -> "size<TAB>mtime<TAB>path"
#   prepare  <root> <windows-root>    {"install": {...}, "paths": {...}} on stdin: install.json
#                                     settings, and Windows paths (outside the root) to replace;
#                                     proxy.yaml auth-dir and the paths in it and the tunnel
#                                     config; owner-only modes; a Windows process record dropped
#   start    <root> <key>...          systemctl start the units (each must run <root>)
#   stop     <root> <key>...          systemctl stop, then the root's leftover processes ended
#   enable   <root> <key>...          systemctl enable (after a switch held)
#   disable  <root> <key>...
#   changed  <root> <epoch>           files written since <epoch>, but the host's own
#   send     <root>                   relative paths on stdin -> a tar on stdout
#   status   <root> <port>...         the units' states and who listens on the ports
#
# The live install is $AGENT_POOLS_ROOT (default ~/AgentPools); any other root must not overlap it.
set -euo pipefail

cmd=${1:-}; root=${2:-}
[[ -n $cmd && -n $root ]] || { echo "usage: $0 <command> <root> ..." >&2; exit 2; }
shift 2
[[ $root =~ ^/[A-Za-z0-9._/-]+$ ]] || { echo "bad root $root" >&2; exit 2; }
[[ -d $root ]] || { echo "$root does not exist" >&2; exit 1; }
root=$(realpath "$root")
live_root=$(realpath -m "${AGENT_POOLS_ROOT:-$HOME/AgentPools}")
if [[ $root != "$live_root" ]]; then
  case "$root/" in "$live_root/"*) echo "$root is inside the live install" >&2; exit 1 ;; esac
  case "$live_root/" in "$root/"*) echo "$root holds the live install" >&2; exit 1 ;; esac
fi
[[ -x $root/pool-rs/current/pools-rs ]] || { echo "$root has no pool-rs/current/pools-rs (install-pool-rs.sh)" >&2; exit 1; }

# Paths from stdin: one per line, relative, no "..", CR dropped.
paths() {
  tr -d '\r' | while IFS= read -r p; do
    [[ -z $p ]] && continue
    case "/$p/" in */../*|*/./*) echo "refused path $p" >&2; exit 1 ;; esac
    [[ $p == /* ]] && { echo "refused path $p" >&2; exit 1; }
    printf '%s\0' "$p"
  done
}

unit_of() {
  case $1 in
    service|gateway|tunnel) echo "agent-pools-$1.service" ;;
    backup) echo "agent-pools-backup.timer" ;;
    *) echo "unknown unit key $1" >&2; exit 2 ;;
  esac
}

# A unit runs this root when its WorkingDirectory is the root (install-pool-rs.sh writes it so);
# the timer is checked through its service.
check_unit() {
  local u=$1 svc=$1
  [[ $u == *.timer ]] && svc=${u%.timer}.service
  local wd
  wd=$(systemctl show -p WorkingDirectory --value "$svc" 2>/dev/null || true)
  [[ $wd == "$root" ]] || { echo "unit $svc runs ${wd:-nothing}, not $root" >&2; exit 1; }
}

# A listener the pool's loopback bind would collide with: on loopback or every address. One on
# another interface (tailscale serve on the tailnet address) shares the port number only.
listening() {
  ss -Hltn "sport = :$1" 2>/dev/null | awk -v p=":$1" '
    { a = $4; sub(/%[^:]*:/, ":", a) }
    a == "127.0.0.1" p || a == "0.0.0.0" p || a == "*" p || a == "[::]" p || a == "[::1]" p || a == "[::ffff:127.0.0.1]" p { found = 1 }
    END { exit !found }'
}

# The root's own processes: its pools-rs builds and its proxies, by executable path. One left out
# would go on refreshing the tokens beside the other host's pool.
own_pids() {
  local p exe
  for p in /proc/[0-9]*; do
    exe=$(readlink "$p/exe" 2>/dev/null) || continue
    case "$exe" in "$root"/pool-rs/*/pools-rs|"$root"/pool-rs/*/pools-shadow|"$root"/pool-rs/*/pool-proxy) echo "${p#/proc/}" ;; esac
  done
}

case $cmd in
  check)
    for port in "$@"; do
      if listening "$port"; then echo "port $port is in use" >&2; ss -Hltnp "sport = :$port" >&2 || true; exit 1; fi
    done
    pids=$(own_pids)
    [[ -z $pids ]] || { echo "processes of $root are running: $pids" >&2; exit 1; }
    echo "ok $root ($(readlink "$root/pool-rs/current"))"
    ;;
  receive)
    tar -xf - -C "$root" --no-same-owner --no-same-permissions --warning=no-unknown-keyword
    ;;
  remove)
    paths | (cd "$root" && xargs -0 -r rm -f --)
    ;;
  clear)
    dir=${1:?dir}
    [[ $dir =~ ^[A-Za-z0-9._-]+$ ]] || { echo "bad dir $dir" >&2; exit 2; }
    mkdir -p "$root/$dir"
    find "$root/$dir" -mindepth 1 -delete
    ;;
  hash)
    # "sha256  path"; a missing file is reported on stderr and left out.
    paths | (cd "$root" && xargs -0 -r sha256sum --) || true
    ;;
  sizes)
    paths | (cd "$root" && xargs -0 -r stat -c '%s %n' -- 2>/dev/null) || true
    ;;
  list)
    # Every file but the builds: "size<TAB>mtime seconds<TAB>path".
    (cd "$root" && find . -type f -not -path './pool-rs/*' -not -path './proxy/*' -not -path './build/*' \
      -not -path './node_modules/*' -printf '%s\t%T@\t%P\n') | awk -F'\t' -v OFS='\t' '{ split($2, t, "."); $2 = t[1]; print }'
    ;;
  prepare)
    # stdin: {"install": {install.json settings}, "paths": {"<Windows path>": "<path here>"}}, or
    # the install.json settings alone.
    overlay=$(cat)
    jq -e 'type == "object"' <<<"$overlay" > /dev/null || { echo "the overlay is not a JSON object" >&2; exit 1; }
    if jq -e 'has("install") or has("paths")' <<<"$overlay" > /dev/null; then
      settings=$(jq -c '.install // {}' <<<"$overlay")
      pathmap=$(jq -c '.paths // {}' <<<"$overlay")
    else
      settings=$overlay pathmap='{}'
    fi
    jq -e '(.paths // {}) | type == "object" and all(.[]; type == "string")' <<<"{\"paths\":$pathmap}" > /dev/null || { echo "paths must map strings to strings" >&2; exit 1; }
    install=$root/state/install.json
    tmp=$(mktemp "$install.XXXXXX")
    jq --argjson o "$settings" '. + $o' "$install" > "$tmp" && mv -f "$tmp" "$install"
    yaml=$root/proxy.yaml
    n=$(grep -c '^auth-dir:' "$yaml" || true)
    if ((n == 1)); then
      sed -i "s|^auth-dir:.*|auth-dir: '$root/auth'|" "$yaml"
    elif ((n > 1)); then
      echo "proxy.yaml has $n auth-dir lines" >&2; exit 1
    fi
    # Each mapped Windows path, then the Windows root (both as Windows wrote them, with forward
    # slashes), becomes its path here in the files that name paths; none may keep a Windows path.
    win=${1:?the Windows root}
    from=() to=()
    while IFS=$'\t' read -r k v; do from+=("$k"); to+=("$v"); done < <(jq -r 'to_entries[] | "\(.key)\t\(.value)"' <<<"$pathmap")
    from+=("$win"); to+=("$root")
    for f in "$yaml" "$root/state/cloudflared/config.yml"; do
      [[ -f $f ]] || continue
      tmp=$(mktemp "$f.XXXXXX")
      while IFS= read -r line || [[ -n $line ]]; do
        for i in "${!from[@]}"; do
          back=${from[i]//\//\\}
          [[ $line == *"$back"* ]] && line=${line//\\//}
          line=${line//"${from[i]}"/"${to[i]}"}
        done
        printf '%s\n' "$line"
      done < "$f" > "$tmp"
      mv -f "$tmp" "$f"
      if grep -nE "(^|[^A-Za-z])[A-Za-z]:[/\\\\]" "$f" >&2; then echo "${f#"$root"/} still names a Windows path" >&2; exit 1; fi
    done
    rm -f "$root/state/process-proxy.json" "$root/state/guardian-stop.request"
    chmod 700 "$root/state"
    [[ -d $root/auth ]] && { chmod 700 "$root/auth"; find "$root/auth" -type f -exec chmod 600 {} +; }
    [[ -d $root/state/certs ]] && { chmod 700 "$root/state/certs"; find "$root/state/certs" -type f -exec chmod 600 {} +; }
    [[ -d $root/state/cloudflared ]] && { chmod 700 "$root/state/cloudflared"; find "$root/state/cloudflared" -type f -exec chmod 600 {} +; }
    for f in state/secrets.json state/compaction-keys.json state/remote-clients.json proxy.yaml; do
      [[ -f $root/$f ]] && chmod 600 "$root/$f"
    done
    pb=$(jq -r '.proxyBinary // ""' "$install")
    [[ -n $pb && -x $root/$pb ]] || { echo "proxyBinary ${pb:-(none)} is not an executable in $root" >&2; exit 1; }
    echo "prepared: proxyBinary $pb, auth-dir lines $n"
    ;;
  start)
    for k in "$@"; do u=$(unit_of "$k"); check_unit "$u"; sudo systemctl start "$u"; echo "started $u"; done
    ;;
  stop)
    for k in "$@"; do u=$(unit_of "$k"); check_unit "$u"; sudo systemctl stop "$u" || true; done
    # The guardian leaves the proxy for the next service to adopt (KillMode=process); here nothing
    # of the root may stay.
    for sig in TERM TERM TERM KILL; do
      pids=$(own_pids)
      [[ -z $pids ]] && break
      kill -"$sig" $pids 2>/dev/null || true
      sleep 3
    done
    pids=$(own_pids)
    [[ -z $pids ]] || { echo "still running: $pids" >&2; exit 1; }
    echo "stopped: $* and the root's processes"
    ;;
  enable|disable)
    for k in "$@"; do u=$(unit_of "$k"); check_unit "$u"; sudo systemctl "$cmd" "$u" 2>&1 | grep -v '^Created symlink\|^Removed' || true; echo "${cmd}d $u"; done
    ;;
  changed)
    since=${1:?epoch}
    [[ $since =~ ^[0-9]+$ ]] || { echo "bad epoch $since" >&2; exit 2; }
    (cd "$root" && find . -type f -newermt "@$since" \
      -not -path './pool-rs/*' -not -path './proxy/*' -not -path './build/*' \
      -not -path './state/install.json' -not -path './proxy.yaml' -not -path './state/rehearsal.json' \
      -not -path './state/process-proxy.json' -not -path './state/guardian-stop.request' -printf '%P\n')
    ;;
  send)
    paths | tar -cf - -C "$root" --null -T -
    ;;
  status)
    for k in service gateway tunnel; do
      u=agent-pools-$k.service
      printf '%s %s %s\n' "$u" "$(systemctl is-active "$u" 2>/dev/null || true)" "$(systemctl is-enabled "$u" 2>/dev/null || true)"
    done
    for port in "$@"; do
      owner=$(ss -Hltnp "sport = :$port" 2>/dev/null | grep -o 'pid=[0-9]*' | head -1 | cut -d= -f2 || true)
      if [[ -n $owner ]]; then printf 'port %s %s %s\n' "$port" "$owner" "$(readlink "/proc/$owner/exe" 2>/dev/null)"; else printf 'port %s free\n' "$port"; fi
    done
    ;;
  *) echo "unknown command $cmd" >&2; exit 2 ;;
esac
