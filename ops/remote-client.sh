#!/usr/bin/env bash
# Registers client-generated hashes only. The gateway re-reads this file on
# modification-time changes, so no restart is needed. Also works via bash -s.
set +x
set -euo pipefail
umask 077
export LC_ALL=C

die() { printf '%s\n' "$1" >&2; exit 1; }
usage() { die 'Usage: [--root DIR] add NAME SHA256 [--replace] | remove NAME | disable NAME | enable NAME | list'; }

root=${AGENT_POOLS_ROOT:-$HOME/AgentPools}
args=()
while (($#)); do
  case $1 in
    --root) [[ $# -ge 2 && -n $2 ]] || usage; root=$2; shift 2 ;;
    ap-m-*) die 'Only the SHA-256 hash is accepted, never a machine key.' ;;
    *) args+=("$1"); shift ;;
  esac
done
set -- "${args[@]}"
cmd=${1:-}
name=${2:-}
hash=${3:-}
case $cmd in
  add)
    [[ $# == 3 || ( $# == 4 && $4 == --replace ) ]] || usage
    [[ $hash =~ ^[a-f0-9]{64}$ ]] || die 'Only a 64-character lowercase SHA-256 hash is accepted.'
    ;;
  remove|disable|enable) [[ $# == 2 ]] || usage ;;
  list) [[ $# == 1 ]] || usage ;;
  *) usage ;;
esac
[[ $cmd == list || $name =~ ^[A-Za-z0-9][A-Za-z0-9_.-]{0,47}$ ]] || die 'Invalid machine name.'
command -v jq >/dev/null || die 'Install jq on the pool host.'

dir=$root/state
file=$dir/remote-clients.json
lock=$file.lock
mkdir -p -- "$dir"
deadline=$((SECONDS + 60))
while ! (set -C; printf '{"pid":%s,"at":"%s"}\n' "$$" "$(date -u +%FT%TZ)" > "$lock") 2>/dev/null; do
  # Another writer can release the lock between our create and stat.
  if [[ ! -e $lock && ! -L $lock ]]; then
    ((SECONDS < deadline)) || die 'Cannot acquire registration lock.'
    sleep 0.25
    continue
  fi
  [[ -f $lock && ! -L $lock ]] || die 'Cannot acquire registration lock.'
  modified=$(stat -c %Y -- "$lock") || continue
  if (( $(date +%s) - modified > 1800 )); then rm -f -- "$lock"; continue; fi
  ((SECONDS < deadline)) || die 'Registration lock busy.'
  sleep 0.25
done
tmp=
cleanup() { [[ -z $tmp ]] || rm -f -- "$tmp"; rm -f -- "$lock"; }
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
[[ ! -L $file && ( ! -e $file || -f $file ) ]] || die 'Expected a regular registration file.'
tmp=$(mktemp -- "$dir/.remote-clients.XXXXXXXX")
if [[ ! -e $file ]]; then
  printf '%s\n' '{"schema":"remote-clients/v1","clients":[]}' > "$tmp"
  mv -T -- "$tmp" "$file"
  tmp=$(mktemp -- "$dir/.remote-clients.XXXXXXXX")
fi

# Never overwrite an unreadable/unknown document or render unvalidated data.
jq -se 'length == 1 and (.[0] | .schema == "remote-clients/v1" and
  (.clients | type == "array" and all(.[];
    (.name | test("^[A-Za-z0-9][A-Za-z0-9_.-]{0,47}\\z")) and
    (.name | test("^ap-m-[A-Za-z0-9_-]{43}\\z") | not) and
    ((.disabled == null) or (.disabled | type == "boolean")) and
    (.keySha256 | test("^[0-9a-f]{64}\\z")) and
    (.addedAt | test("^[0-9T:.+Z-]+\\z")))))' "$file" >/dev/null 2>&1 ||
  die 'Invalid registration file; no changes made.'
chmod 600 -- "$file"
if [[ $cmd == list ]]; then
  printf 'name\taddedAt\tdisabled\tsha256-prefix\n'
  jq -r '.clients[] | [.name, .addedAt, (.disabled // false | tostring), .keySha256[:12]] | @tsv' "$file"
  exit
fi

# Windows names compare case-insensitively. Use the same identity here.
# shellcheck disable=SC2016 # $name is a jq --arg, not a shell variable.
match='(.name | ascii_downcase) == ($name | ascii_downcase)'
if jq -e --arg name "$name" "any(.clients[]; $match)" "$file" >/dev/null; then
  [[ $cmd != add || ${4:-} == --replace ]] || die 'Machine already registered. Use --replace to replace its key.'
elif [[ $cmd != add ]]; then
  die 'No such machine.'
fi
case $cmd in
  add) filter=".clients |= (map(select(($match) | not)) + [{name:\$name,keySha256:\$hash,addedAt:\$at}])" ;;
  remove) filter=".clients |= map(select(($match) | not))" ;;
  disable) filter="(.clients[] | select($match)).disabled = true" ;;
  enable) filter="(.clients[] | select($match)).disabled = false" ;;
esac
jq --arg name "$name" --arg hash "$hash" --arg at "$(date -u +%FT%TZ)" "$filter" "$file" > "$tmp"
chown --reference="$file" -- "$tmp"
chmod 600 -- "$tmp"
mv -T -- "$tmp" "$file"
printf '%s: %s\n' "$cmd" "$name"
