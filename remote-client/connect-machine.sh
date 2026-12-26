#!/usr/bin/env bash
# macOS (Bash 3.2) and Linux. Do not source: the helper's stdout is a secret.
set +x +v +a
set -euo pipefail
umask 077
export LC_ALL=C
unset machine_secret
base=$HOME/.agent-pools
meta=$base/machine.json
helper=$base/bin/print-machine-key
cfg=${CODEX_HOME:-$HOME/.codex}/config.toml
service=agent-pools-machine-key
scratch=

die() { printf '%s\n' "$1" >&2; exit 1; }
usage() {
  cat >&2 <<'USAGE'
Usage: connect-machine.sh init --name NAME --url HTTPS_ORIGIN [--rotate] [--store keychain|secret-tool|file]
       connect-machine.sh check | codex [--keep-default-provider] | smoke [--model MODEL]
       connect-machine.sh status | uninstall [--remove-key]
USAGE
  exit 2
}
clean() {
  if [[ -n $scratch ]]; then
    rm -f -- "$scratch/helper" "$scratch/key" "$scratch/json"
    rmdir -- "$scratch"
  fi
}
trap clean EXIT
trap 'exit 1' HUP INT TERM

valid_name() { [[ $1 =~ ^[A-Za-z0-9][A-Za-z0-9_.-]{0,47}$ && ! $1 =~ ^ap-m-[A-Za-z0-9_-]{43}$ ]]; }
origin() {
  # urlsplit alone accepts controls, empty ports and malformed DNS labels.
  python3 - "$1" <<'PY'
import ipaddress, re, sys
from urllib.parse import urlsplit
try:
    value = sys.argv[1]
    if not re.fullmatch(r"https://[a-zA-Z0-9.\[\]:-]+/?", value, re.I | re.ASCII):
        raise ValueError
    url = urlsplit(value)
    host, port = url.hostname, url.port
    if ":" in host:
        host = "[" + ipaddress.IPv6Address(host).compressed + "]"
    elif not all(re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", s)
                 for s in host.split(".")) or len(host) > 253:
        raise ValueError
    if not port and port is not None:
        raise ValueError
    authority = host + (":" + str(port) if port is not None else "")
    if url.netloc.lower() != authority:
        # Accept alternate valid IPv6 spellings, not extra text after ']'.
        if not (host.startswith("[") and re.fullmatch(r"\[[0-9a-fA-F:.]+\](:[0-9]+)?", url.netloc)):
            raise ValueError
    print("https://" + host + (":" + str(port) if port not in (None, 443) else ""))
except (TypeError, ValueError):
    sys.exit("Expected an HTTPS origin without credentials, path, query or fragment.")
PY
}
field() {
  if command -v jq >/dev/null; then jq -er --arg k "$1" '.[$k] | strings' "$meta" 2>/dev/null
  else
    python3 -c 'import json,sys; v=json.load(open(sys.argv[1]))[sys.argv[2]]; assert isinstance(v,str); print(v)' "$meta" "$1" 2>/dev/null
  fi
}
load_meta() {
  [[ -f $meta && ! -L $meta ]] || die 'No machine metadata; run init first.'
  [[ $(field schema) == agent-pools-machine/v1 ]] || die 'Invalid machine metadata.'
  name=$(field name)
  valid_name "$name" || die 'Invalid saved name.'
  url=$(field url)
  local normalized
  normalized=$(origin "$url")
  [[ $normalized == "$url" ]] || die 'Invalid saved origin.'
  hash=$(field keySha256)
  [[ $hash =~ ^[0-9a-f]{64}$ ]] || die 'Invalid saved key hash.'
  store=$(field store)
  case $store in file|keychain|secret-tool) ;; *) die 'Invalid saved key store.' ;; esac
}
registration() {
  printf "ssh <pool-host> 'bash -s' -- add %s %s < ops/remote-client.sh\n" "$name" "$hash"
}
digest() { openssl dgst -sha256 | awk '{print $NF}'; }
file_warning='No usable Secret Service. --store file keeps the key in ~/.agent-pools/machine-key (0600, directory 0700), protected only by file permissions.'
check_store() {
  case $store in
    keychain)
      [[ $(uname -s) == Darwin ]] || die 'Keychain requires macOS.'
      command -v security >/dev/null || die 'Missing macOS security tool.'
      # security -i parses commands. Never interpolate an untrusted account token.
      [[ ${USER:-} =~ ^[a-zA-Z0-9_][a-zA-Z0-9_.-]*$ ]] || die 'Unsupported Keychain account name.'
      ;;
    secret-tool)
      command -v secret-tool >/dev/null || die "$file_warning"
      [[ -n ${USER:-} ]] || die 'USER is required for Secret Service.'
      if command -v gdbus >/dev/null; then
        gdbus call --session --timeout 5 --dest org.freedesktop.secrets \
          --object-path /org/freedesktop/secrets --method org.freedesktop.DBus.Peer.Ping >/dev/null 2>&1 || die "$file_warning"
      elif command -v dbus-send >/dev/null; then
        dbus-send --session --print-reply --reply-timeout=5000 --dest=org.freedesktop.secrets \
          /org/freedesktop/secrets org.freedesktop.DBus.Peer.Ping >/dev/null 2>&1 || die "$file_warning"
      else die "$file_warning"; fi
      ;;
    file) ;;
    *) usage ;;
  esac
}
make_helper() {
  {
    printf '#!/bin/sh\nset +x +v +a\nunset machine_secret\nstore="%s"\n' "$store"
    cat <<'SH'
fail() { printf '%s\n' 'Machine key unavailable.' >&2; exit "$1"; }
case $store in
  keychain)
    machine_secret=$(security find-generic-password -s agent-pools-machine-key -a "$USER" -w 2>/dev/null) ||
      { rc=$?; [ "$rc" = 44 ] && fail 1; fail 2; } ;;
  secret-tool)
    machine_secret=$(secret-tool lookup service agent-pools-machine-key account "$USER" 2>/dev/null) || fail 1 ;;
  file)
    path=$HOME/.agent-pools/machine-key
    [ ! -L "$path" ] || fail 2
    [ -e "$path" ] || fail 1
    [ -f "$path" ] || fail 2
    machine_secret=$(cat "$path" 2>/dev/null) || fail 2 ;;
  *) fail 2 ;;
esac
case $machine_secret in ap-m-*) ;; *) fail 2 ;; esac
case $machine_secret in *[!A-Za-z0-9_-]*) fail 2 ;; esac
[ "${#machine_secret}" = 48 ] || fail 2
printf '%s' "$machine_secret"
SH
  } > "$scratch/helper"
  chmod 700 "$scratch/helper"
}
init() {
  local want_name='' want_url='' want_store='' rotate=false known=false
  while (($#)); do
    case $1 in
      --name) (($# >= 2)) || usage; want_name=$2; shift 2 ;;
      --url) (($# >= 2)) || usage; want_url=$2; shift 2 ;;
      --store) (($# >= 2)) || usage; want_store=$2; shift 2 ;;
      --rotate) rotate=true; shift ;;
      *) usage ;;
    esac
  done
  valid_name "$want_name" || die 'Invalid machine name.'
  want_url=$(origin "$want_url")
  if [[ -e $meta ]]; then
    load_meta
    [[ $want_name == "$name" && $want_url == "$url" && ${want_store:-$store} == "$store" ]] ||
      die 'Name, origin or store changed. Uninstall --remove-key before enrolling a different machine.'
    known=true
  else
    name=$want_name url=$want_url store=$want_store
    if [[ -z $store ]]; then
      if [[ $(uname -s) == Darwin ]]; then store=keychain; else store=secret-tool; fi
    fi
  fi
  check_store
  [[ ! -L $base && ! -L $base/bin && ! -L $meta && ! -L $helper ]] || die 'Refusing symlink in machine state.'
  mkdir -p "$base/bin"
  chmod 700 "$base" "$base/bin"
  scratch=$(mktemp -d "$base/.init.XXXXXXXX")
  make_helper
  local existing='' rc=0
  existing=$("$scratch/helper" 2>/dev/null | digest) || rc=$?
  if [[ $rc != 0 ]]; then
    [[ $rc == 1 && ( $known == false || $rotate == true ) ]] || die 'Cannot read existing key; no changes made.'
  elif $known && ! $rotate; then
    [[ $hash == "$existing" ]] || die 'Stored key differs from its saved hash; use --rotate to replace it.'
  fi
  if [[ $rc != 0 ]] || $rotate; then
    machine_secret=$(openssl rand -base64 32 | tr '/+' '_-' | tr -d '=\n')
    machine_secret=ap-m-$machine_secret
    [[ ${#machine_secret} == 48 ]] || die 'Key generation failed.'
    hash=$(printf '%s' "$machine_secret" | digest)
    case $store in
      keychain) printf 'add-generic-password -U -s %s -a %s -w %s\n' "$service" "$USER" "$machine_secret" |
        security -i >/dev/null 2>&1 || die 'Keychain write failed.' ;;
      secret-tool) printf '%s' "$machine_secret" |
        secret-tool store --label='Agent Pools machine key' service "$service" account "$USER" >/dev/null 2>&1 ||
        die 'Secret Service write failed.' ;;
      file) printf '%s' "$machine_secret" > "$scratch/key"; mv -f "$scratch/key" "$base/machine-key" ;;
    esac
    unset machine_secret
    [[ $("$scratch/helper" | digest) == "$hash" ]] || die 'Could not verify stored key.'
  else hash=$existing; fi
  if [[ $store == file ]]; then chmod 600 "$base/machine-key"; fi
  if ! $known; then
    local created
    created=$(date -u +%FT%TZ)
    if command -v jq >/dev/null; then
      jq -n --arg name "$name" --arg url "$url" --arg hash "$hash" --arg store "$store" --arg at "$created" \
        '{schema:"agent-pools-machine/v1", name:$name, url:$url, keySha256:$hash, store:$store, createdAt:$at}' > "$scratch/json"
    else
      # All fields have restricted alphabets; none can contain JSON escapes.
      printf '{"schema":"agent-pools-machine/v1","name":"%s","url":"%s","keySha256":"%s","store":"%s","createdAt":"%s"}\n' \
        "$name" "$url" "$hash" "$store" "$created" > "$scratch/json"
    fi
  elif $rotate; then
    python3 -c 'import json,sys; m=json.load(open(sys.argv[1])); m["keySha256"]=sys.argv[2]; print(json.dumps(m,indent=2))' \
      "$meta" "$hash" > "$scratch/json"
  fi
  if [[ -f $scratch/json ]]; then mv -f "$scratch/json" "$meta"; fi
  mv -f "$scratch/helper" "$helper"
  printf 'Machine: %s\nSHA-256: %s\n' "$name" "$hash"
  registration
  if $rotate; then printf 'For a registered name, add --replace after the hash.\n'; fi
}
check() {
  local code
  machine_secret=$("$helper") || die 'Could not read machine key.'
  code=$(printf 'Authorization: Bearer %s\n' "$machine_secret" |
    curl -q --silent --proto '=https' --max-time 15 --max-redirs 0 -H @- -o /dev/null -w '%{http_code}' "$url/v1/models") ||
    die 'Could not connect to the HTTPS gateway.'
  unset machine_secret
  case $code in
    200) printf '200: registered.\n' ;;
    401) printf '401: not registered yet. Ask the owner to run:\n'; registration; return 1 ;;
    429) die '429: locked out. Stop retrying and wait for the lockout to expire.' ;;
    *) die "Unexpected HTTP status: $code" ;;
  esac
}

# Keep the reversible edit and its metadata together. Read with newline=''
# rather than letting universal-newline conversion change unrelated bytes.
edit_config() {
  python3 - "$meta" "$cfg" "$helper" "$@" <<'PY'
import json
import os
import re
import sys
import tempfile
from pathlib import Path

meta, cfg, helper = map(Path, sys.argv[1:4])
action, option = sys.argv[4:]
begin = "# >>> agent-pools machine (managed by Connect-Machine; edits inside are replaced) >>>"
end = "# <<< agent-pools machine <<<"
selection = 'model_provider = "agent_pools"'
quote = r'''(?:"((?:[^"\\]|\\.)*)"|'([^']*)'|([A-Za-z0-9_-]+))'''
keypart = re.compile(quote)
header_line = re.compile(r"^\s*\[{1,2}\s*(.*?)\s*\]{1,2}\s*(?:#.*)?$")

def fail(msg):
    sys.exit(msg)

def atomic(path, value):
    with tempfile.NamedTemporaryFile(dir=str(path.parent), delete=False) as f:
        try:
            f.write(value.encode("utf-8"))
            f.close()
            os.replace(f.name, path)
        finally:
            if os.path.exists(f.name):
                os.unlink(f.name)

def unquote_path(value):
    parts = []
    while True:
        m = keypart.match(value.strip())
        if not m:
            return ()
        if m[1] is not None:
            try:
                parts.append(json.loads('"' + m[1] + '"'))
            except ValueError:
                fail("Unsupported quoted TOML key; no changes made.")
        else:
            parts.append(m[2] if m[2] is not None else m[3])
        value = value.strip()[m.end():].lstrip()
        if not value:
            return tuple(parts)
        if not value.startswith("."):
            return ()
        value = value[1:]

def lexical(line, multi, depth):
    # Strings (including multiline ones) and comments mask brackets and quotes.
    i = 0
    while i < len(line):
        c = line[i]
        if multi:
            if multi == '"""' and c == "\\":
                i += 2
            elif line.startswith(multi, i):
                i += 3
                while i < len(line) and line[i] == multi[0]:
                    i += 1
                multi = ""
            else:
                i += 1
        elif c == "#":
            break
        elif c in "\"'":
            if line.startswith(c * 3, i):
                multi = c * 3
                i += 3
            else:
                i += 1
                while i < len(line) and line[i] != c:
                    i += 2 if c == '"' and line[i] == "\\" else 1
                i += 1
        else:
            depth += int(c in "[{") - int(c in "]}")
            i += 1
    return multi, depth

def scan(lines):
    multi, depth, markers, defaults, table = "", 0, [], [], ()
    foreign = False
    for i, line in enumerate(lines):
        s = line.rstrip("\r\n")
        if not multi and depth == 0:
            if s in (begin, end):
                markers.append((i, s))
            header = header_line.match(s)
            if header:
                table = unquote_path(header[1]) or ("?",)
                foreign |= table[:2] == ("model_providers", "agent_pools")
            elif "=" in s and not s.lstrip().startswith("#"):
                key = unquote_path(s.split("=", 1)[0])
                if key and table + key == ("model_provider",):
                    defaults.append(i)
                    # Codex expects a model-provider ID, not a multiline value.
                    if lexical(line, "", 0) != ("", 0):
                        fail("Unsupported multiline model_provider; no changes made.")
                foreign |= (table + key)[:2] == ("model_providers", "agent_pools")
        multi, depth = lexical(line, multi, depth)
    if multi or depth != 0:
        fail("Unbalanced TOML; no changes made.")
    if len(defaults) > 1:
        fail("Duplicate model_provider; no changes made.")
    return markers, defaults, foreign

def others(block):
    # Codex adds a table (`codex mcp add`) after the last one, before the end marker: not ours to replace.
    multi, depth, mine, kept = "", 0, True, []
    for line in block:
        header = header_line.match(line.rstrip("\r\n")) if not multi and depth == 0 else None
        if header:
            mine = unquote_path(header[1])[:2] == ("model_providers", "agent_pools")
        if not mine:
            kept.append(line)
        multi, depth = lexical(line, multi, depth)
    return kept

with meta.open(encoding="utf-8") as f:
    machine = json.load(f)
state = machine.get("codexInstall")
if action == "uninstall" and not state:
    sys.exit(0)
if cfg.is_symlink() or cfg.exists() and not cfg.is_file():
    fail("Expected a regular Codex config file.")
if state and state["config"] != str(cfg.absolute()):
    fail("CODEX_HOME changed since installation.")
existed = cfg.exists()
original = cfg.read_bytes().decode("utf-8") if existed else ""
lines = original.splitlines(True)
nl = "\r\n" if "\r\n" in original else "\n"
markers, _, _ = scan(lines)
if markers:
    if not (state and len(markers) == 2 and [x[1] for x in markers] == [begin, end]):
        fail("Unowned or malformed managed block; no changes made.")
    start, stop = markers[0][0], markers[1][0]
    kept = others(lines[start + 1:stop])
    lines[start:stop + 1] = kept
    # Only the separator before the marker may not have existed before install.
    if state["pad"] and start and not kept and lines[start-1].endswith(state["pad"]):
        lines[start-1] = lines[start-1][:-len(state["pad"])]
elif state:
    fail("Managed block missing; no changes made.")
_, defaults, foreign = scan(lines)
if foreign:
    fail("Foreign [model_providers.agent_pools] table exists; no changes made.")
idx = defaults[0] if defaults else None

if state and state["selected"]:
    if idx is None or lines[idx].rstrip("\r\n") != selection:
        fail("model_provider changed since install; no changes made.")
    if state["previous"] is None:
        del lines[idx]
        idx = None
    else:
        lines[idx] = state["previous"]

if action == "codex":
    take_default = option != "--keep-default-provider"
    state = dict(config=str(cfg.absolute()), existed=state["existed"] if state else existed,
                 selected=take_default, previous=lines[idx] if take_default and idx is not None else None)
    if take_default:
        if idx is None:
            lines.insert(0, selection + nl)
        else:
            line = lines[idx]
            lines[idx] = selection + line[len(line.rstrip("\r\n")):]
    body = "".join(lines)
    pad = nl if body and not body.endswith("\n") else ""
    state["pad"] = pad
    block = [begin, "[model_providers.agent_pools]", 'name = "Agent Pools"',
             "base_url = " + json.dumps(machine["url"] + "/v1"),
             # Codex drops a list it finds by itself when it is over 1 MiB, as the pool's is; one named here has no limit.
             "model_catalog_url = " + json.dumps(machine["url"] + "/v1/models"), 'wire_api = "responses"',
             "requires_openai_auth = true", "request_max_retries = 5", "stream_max_retries = 6",
             # Codex compacts locally, without tools, unless told otherwise; that misses Claude's whole prompt cache.
             'capabilities = { remote_compaction = "v2" }', "",
             "[model_providers.agent_pools.gateway_oauth]",
             'delivery = { kind = "header", name = "X-Api-Key", scheme = "Bearer" }', "",
             "[model_providers.agent_pools.gateway_oauth.credential_export]",
             "command = " + json.dumps(str(helper.absolute()), ensure_ascii=False),
             "args = []", end, ""]
    result = body + pad + nl.join(block)
    machine["codexInstall"] = state
else:
    result = "".join(lines)
    del machine["codexInstall"]

# Where available, validate the whole document, including dotted/quoted TOML
# keys, before replacing anything. Never include config contents in errors.
try:
    import tomllib
except ImportError:
    try:
        import tomli as tomllib
    except ImportError:
        tomllib = None
if tomllib:
    try:
        tomllib.loads(result)
    except ValueError:
        fail("Conflicting or invalid Codex TOML; no changes made.")

if action == "codex" and existed and original != result:
    backups = meta.parent / "backups"
    backups.mkdir(mode=0o700, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=str(backups), prefix="config-", suffix=".toml", delete=False) as f:
        f.write(original.encode("utf-8"))
if action == "uninstall" and not state["existed"] and not result:
    cfg.unlink()
elif result != original:
    cfg.parent.mkdir(parents=True, exist_ok=True)
    atomic(cfg, result)
atomic(meta, json.dumps(machine, indent=2, ensure_ascii=False) + "\n")
print("Codex config installed." if action == "codex" else "Codex config restored.")
PY
}
# The agents' guide to the pool, as the client's skill.rs installs it: a skill of this name
# without the marker is the user's own. The pool works without it, so a failure is only reported.
skill() {
  python3 - "$1" "$(dirname -- "$cfg")/skills/agent-pools" "$(dirname -- "$0")/skill/agent-pools" "$url" <<'PY' ||
import os
import sys
import tempfile
from pathlib import Path
from urllib.parse import urlsplit

action, target, source = sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3])
marker = "<!-- Installed by Agent Pools; an update replaces changes made here. -->"
names = ("SKILL.md", "capacity.md")
main = target / names[0]
if main.exists():
    foreign = marker not in main.read_text(encoding="utf-8")
else:
    foreign = target.is_dir() and any(target.iterdir())
if foreign:
    if action == "install":
        print("Skill agent-pools left alone: %s is not the pool's." % target)
elif action == "install":
    host = urlsplit(sys.argv[4]).hostname
    dashboard = "https://%s:8443" % host if host.endswith(".ts.net") else "<the pool's dashboard: ask the user for its address>"
    texts = [(source / n).read_text(encoding="utf-8").replace("{{dashboard}}", dashboard).rstrip() + "\n\n" + marker + "\n"
             for n in names]
    target.mkdir(parents=True, exist_ok=True)
    for name, text in zip(names, texts):
        with tempfile.NamedTemporaryFile(dir=str(target), delete=False) as f:
            f.write(text.encode("utf-8"))
        os.replace(f.name, str(target / name))
    print("Skill agent-pools installed.")
elif main.exists():
    for name in names:
        if (target / name).exists():
            (target / name).unlink()
    if not any(target.iterdir()):
        target.rmdir()
PY
    printf 'Skill agent-pools not changed.\n' >&2
}
smoke() {
  local model=${1:-} rc=0
  command -v codex >/dev/null || die 'codex is not on PATH.'
  # Do not replay arbitrary model/CLI diagnostics: they may contain headers.
  # Only final assistant output on stdout can satisfy the check (not the prompt
  # echoed in some versions on stderr). The filter prints a short, safe tail.
  set -- exec --ephemeral --skip-git-repo-check -s read-only -c 'model_provider="agent_pools"'
  if [[ -n $model ]]; then set -- "$@" --model "$model"; fi
  codex "$@" 'Reply with exactly: gateway-ok' \
    2> >(awk '/401|[Uu]nauthorized/ {s=401} /429|[Tt]oo [Mm]any [Rr]equests/ {s=429}
         END {if (s) print "Gateway status: " s}' >&2) |
    awk '/gateway-ok/ {ok=1} END {if(ok) print "gateway-ok"; else exit 1}' || rc=$?
  [[ $rc == 0 ]] || die 'Smoke check failed.'
}
uninstall() {
  edit_config uninstall ''
  skill remove
  if [[ ${1:-} == --remove-key ]]; then
    case $store in
      file) rm -f "$base/machine-key" ;;
      keychain) security delete-generic-password -s "$service" -a "$USER" >/dev/null 2>&1 || die 'Keychain removal failed.' ;;
      secret-tool) secret-tool clear service "$service" account "$USER" >/dev/null 2>&1 || die 'Secret Service removal failed.' ;;
    esac
    rm -f "$helper" "$meta"
    printf 'Local key removed. Ask the pool owner to run: remove %s\n' "$name"
  fi
}

(($# >= 1)) || usage
cmd=$1; shift
command -v python3 >/dev/null || die 'Install Python 3 to validate the origin and edit Codex configuration.'
case $cmd in
  init) init "$@" ;;
  check) (($# == 0)) || usage; load_meta; check ;;
  codex) [[ $# == 0 || ( $# == 1 && $1 == --keep-default-provider ) ]] || usage
    load_meta; edit_config codex "${1:-}"; skill install ;;
  smoke) [[ $# == 0 || ( $# == 2 && $1 == --model && -n $2 ) ]] || usage
    # An unregistered key makes Codex retry every 401 and trips the gateway's lockout.
    load_meta; check >/dev/null || die 'Smoke not run: check must pass first.'; smoke "${2:-}" ;;
  status) (($# == 0)) || usage; load_meta
    printf 'Machine: %s\nOrigin: %s\nStore: %s\nSHA-256: %s\n' "$name" "$url" "$store" "$hash" ;;
  uninstall) [[ $# == 0 || ( $# == 1 && $1 == --remove-key ) ]] || usage
    load_meta; uninstall "${1:-}" ;;
  *) usage ;;
esac
