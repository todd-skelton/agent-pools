# Connect a machine to Agent Pools over Tailscale

This guide is written so that an agent (Codex or Claude Code) on the new machine can follow it
end to end. Point the agent at this file and give it two values from the owner:
the **pool host name** on the tailnet (`<host>.<tailnet>.ts.net`) and a **machine name**
(for example `work-laptop`). Windows is covered fully, Linux all but notifications and Claude Desktop, and
macOS for Codex only.

What it sets up:

| Client | Inference goes to | Your own sign-in |
|---|---|---|
| Splitter (every Windows and Linux machine, with or without the apps below) | the pool, for Claude Code; it also carries messages between machines and, on Windows, shows the pool's alerts | none |
| Codex (CLI and desktop app) | the pool, as provider `agent_pools` | a ChatGPT sign-in of your choice is required (it enables tools such as image generation); the gateway drops it before the pool |
| Claude Code (Windows and Linux) | the pool, through a local splitter | a first-party Claude.ai login of your choice is still required |

You do not need to sign in to any of the pool's accounts. The pool decides which of its accounts
serves each request. A different ChatGPT or Claude account on this machine keeps its chats,
history and Remote Control sessions separate from every other machine.

## How it is secured

1. The pool is reached only over the owner's tailnet: `https://<host>.<tailnet>.ts.net:8330`,
   served by `tailscale serve` (valid TLS, tailnet only). Port 8330 is the pool's gateway, which on
   the tailnet name serves only the `/v1` API.
2. Every machine has its **own key**. It is generated on the machine, stored in the operating
   system's secret store (Windows DPAPI, macOS Keychain, Linux Secret Service), and never shown
   to anyone. Only its SHA-256 leaves the machine; the owner registers that hash on the pool host.
   Removing the hash revokes that machine alone.
3. Codex reads the key through a small helper (`~/.agent-pools/bin/print-machine-key*`) that it
   runs when it needs a token. The key is never in `config.toml`, environment variables, command
   lines or logs.
4. Thirty wrong keys from one address in 15 minutes lock that address out for the rest of the
   window (HTTP 429).

DPAPI and the Keychain protect the key at rest and from other users. Any process running as you
can still ask for it, including an agent; rule 1 below is what keeps it out of transcripts.

## Rules for the agent

1. Never print, read, copy, echo or paste the machine key, and never run `print-machine-key`
   yourself. The scripts only ever print the hash; that is all you need.
2. Never ask the user to paste a key into chat. Nothing in this guide needs one.
3. Registering the hash on the pool host is the owner's step. Give the owner the exact command the
   script prints and wait. Do not ssh to the pool host unless the owner tells you to.
4. Use only the tailnet host name the owner gave you. Do not use a public hostname, an IP address
   or plain `http`.
5. Do not commit anything from `~/.agent-pools`, `~/.codex` or `~/.claude` to any repository.
6. Stop and report if a step's output differs from what this guide says to expect.

## 0. Prerequisites

1. Tailscale installed and signed in to the owner's tailnet (`tailscale status` shows the machine
   as connected and lists `<host>`).
2. Git, and a clone of this repository:
   `git clone https://github.com/todd-skelton/agent-pools` (run every command below from its root).
3. Windows: PowerShell 7.2 or later (`pwsh`). macOS/Linux: `bash`, `curl`, `openssl` and `python3`,
   and on Linux either `secret-tool` with a running Secret Service, or accept the file store (step 1).
4. Codex, Claude Code (Windows or Linux), both or neither. On both, do step 3 whichever is installed; do steps
   4 and 5 for the apps this machine has. For an app installed later, come back to its step.

Confirm the gateway is reachable. A 401 is the expected answer here, because no key was sent:

```powershell
# Windows
(Invoke-WebRequest https://<host>.<tailnet>.ts.net:8330/v1/models -SkipHttpErrorCheck -NoProxy).StatusCode   # expect 401
```

```bash
# macOS / Linux
curl -s -o /dev/null -w '%{http_code}\n' https://<host>.<tailnet>.ts.net:8330/v1/models   # expect 401
```

A connection error instead means Tailscale is down, the machine is not on the tailnet, or the host
name is wrong. Fix that before going on.

## 1. Create this machine's key

```powershell
# Windows
pwsh -NoProfile -File .\remote-client\Connect-Machine.ps1 -Action Init -Name <machine-name> -Url https://<host>.<tailnet>.ts.net:8330
```

```bash
# macOS (Keychain) or Linux (Secret Service)
./remote-client/connect-machine.sh init --name <machine-name> --url https://<host>.<tailnet>.ts.net:8330
# Linux without a Secret Service (servers, WSL): the key goes in a 0600 file instead
./remote-client/connect-machine.sh init --name <machine-name> --url https://<host>.<tailnet>.ts.net:8330 --store file
```

It prints the machine name, the key's SHA-256 and the registration command. Running it again
keeps the same key (`-Rotate` / `--rotate` makes a new one; the old hash then has to be replaced on
the pool host). Non-secret details are kept in `~/.agent-pools/machine.json`.

## 2. Owner registers the hash

Hand the printed command to the owner. They run it from their own clone of this repository, on a
machine that can ssh to the pool host (which needs `jq`):

```bash
# bash, zsh
ssh <pool-host> 'bash -s' -- add <machine-name> <sha256> < ops/remote-client.sh
```

```powershell
# PowerShell has no `<` redirection and adds a trailing CR, so strip it on the host
Get-Content -Raw ops/remote-client.sh | ssh <pool-host> "tr -d '\r' | bash -s -- add <machine-name> <sha256>"
```

Only the hash travels. The gateway re-reads the registry on change; nothing restarts. Then, on
the new machine:

```powershell
pwsh -NoProfile -File .\remote-client\Connect-Machine.ps1 -Action Check     # Windows
```

```bash
./remote-client/connect-machine.sh check                                      # macOS / Linux
```

Expect `registered` (HTTP 200). `not registered` (401) means the owner has not run the command yet
or used a different hash; do not retry in a loop (see the lockout above).

## 3. Splitter (every Windows and Linux machine)

Install it whether or not Codex or Claude Code is on this machine:

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File .\remote-client\Bootstrap-SignedInCode.ps1   # expect: Client running with the model picker loaded.
```

The bootstrap takes the pool URL and key from step 1 (`~/.agent-pools/machine.json` and
`machine-key.dpapi`), checks the key with the pool, downloads the `pools-rs.exe` release the pool
approved (the latest when it approved none), refuses it unless its published SHA-256 matches,
installs the at-logon splitter task (`Agent Pools - Claude split`), points Claude Code's settings at
the local splitter, and adds the pool's models to its picker. It writes those settings in `~/.claude`
even when Claude Code is not installed, so Claude uses the pool from its first start. No admin rights
are needed. Only Messages, token counting and model discovery go to the pool; sign-in, sessions,
policy and Remote Control stay with the first-party Claude.ai login. Details: the `Signed-in Claude
Code` section of the [README](../README.md#signed-in-claude-code).

It then updates itself: it installs each build the pool approves, also while Claude sessions work; they
reconnect by themselves. To update at once, run:

```powershell
& "$HOME\.agent-pools\claude-split\update.cmd" --check   # what is offered
& "$HOME\.agent-pools\claude-split\update.cmd"
```

It checks the build's signature, keeps the machine's key and settings, and returns to the previous
build if the new one does not answer. A client installed before `update.cmd` existed needs one
more run of the bootstrap above.

With the splitter, agents in the Claude and Codex apps can message each other's conversations and start
new ones, on this machine and between all the pool's machines. At each start (sign-in, or an update) the splitter adds the
messaging tools to the apps it finds, once per app; restart the app to load them. An app installed later
gets them at the splitter's next start. The desktop app alone is enough: without a `claude` or `codex`
command on `PATH`, the splitter uses the app's own copy, which is there once the app has run a Code
session or a Codex thread. Tell
the user that agents on the pool's other machines can then start work here, in any folder, and see its conversation
titles, and that `"bridge": { "acceptFrom": [] }` in `splitter.json` turns that off. See
`Messages between conversations` in the [README](../README.md#messages-between-conversations). The
Codex hook described there is optional, and runs only after the user trusts it (**Settings > Hooks**, or
`/hooks`).

The splitter also updates the `codex` and `claude` commands once a day. Tell the user so, and that
`"maintenance": { "updateApps": false }` in `splitter.json` turns that off. On Windows, offer
`"keepChatGpt": true` there to a user who wants to reach Codex from their phone: it opens the ChatGPT app again
whenever it is closed. See `Upkeep of the apps` in the [README](../README.md#upkeep-of-the-apps).

**Linux** (x86-64, with a systemd user session, and a key made with `--store file` in step 1):

```bash
./remote-client/connect-client.sh install     # expect: Client installed.
./remote-client/connect-client.sh status      # expect: PASS
```

It installs the release the pool approved, whose signature it checks with the key in this clone, and runs it
as the systemd user unit `agent-pools-client.service`. It updates itself like the Windows one;
`~/.agent-pools/claude-split/update.sh` updates at once. On a machine nobody stays signed in to, also run
`sudo loginctl enable-linger <user>`, as it says.

It also keeps Codex reachable from the user's phone once step 4 is done and the user signed Codex in with
ChatGPT: Codex's remote control is on as long as Codex uses the pool by default. Tell the user so, and that
`"codexRemote": false` in `~/.agent-pools/claude-split/splitter.json` turns it off. They pair the phone
themselves with `codex remote-control pair`. See `Codex Remote Control` in the
[README](../README.md#codex-remote-control).

macOS: not supported yet. Go on to step 4.

## 4. Codex

Skip this step when Codex is not installed (`codex --version`).

```powershell
pwsh -NoProfile -File .\remote-client\Connect-Machine.ps1 -Action Codex
pwsh -NoProfile -File .\remote-client\Connect-Machine.ps1 -Action Smoke     # expect: gateway-ok
```

```bash
./remote-client/connect-machine.sh codex
./remote-client/connect-machine.sh smoke                                       # expect: gateway-ok
```

`Smoke` runs `Check` first and stops if the key is not registered: Codex retries a rejected key
several times, which would quickly reach the gateway's lockout.

`Codex` backs up `config.toml` to `~/.agent-pools/backups/`, appends one marked block defining the
`agent_pools` provider (the machine key comes from the helper and goes in `X-Api-Key`; Codex's own
ChatGPT sign-in goes in `Authorization`), and sets the top-level
`model_provider = "agent_pools"` (`-KeepDefaultProvider` / `--keep-default-provider` leaves the
default alone so the provider can be picked per profile or with `-c model_provider=agent_pools`).
It also installs the `agent-pools` skill in `~/.codex/skills`, the agents' own guide to the pool;
one of that name you wrote yourself is left alone.
Restart the Codex desktop app afterwards; new chats then use the pool.

Notes:

1. Codex must be signed in to ChatGPT (`codex login`, or the desktop app's sign-in). Any account works;
   use the one that should own this machine's chats. Codex offers image generation and other
   hosted tools only with a ChatGPT sign-in. The gateway authenticates the machine key alone and
   drops the sign-in, so it never reaches the pool's accounts. After updating this repository,
   rerun `Codex` to replace an older block.
2. The desktop app lists the threads of every provider (checked in 26.1215), so making `agent_pools`
   the default no longer hides any. A thread keeps the provider it was started with: Codex refuses to
   change it on resume. One on the built-in `openai` provider, whether from before this step or a task
   started from the ChatGPT mobile app that asked for it, therefore does not use the pool.
3. The block sets `model_catalog_url`, so Codex's model picker shows the pool's models, Claude ones
   included, with their efforts. Without it Codex looks for the list itself, but drops one over
   1 MiB without an error, as the pool's is, and uses its bundled catalog. A machine connected
   before this was added needs `Codex` rerun once, then Codex restarted. A hidden model can still
   be selected by exact id with `-m`. If the pool cannot be reached before the first list is cached,
   the picker is empty.
   Persistent mode needs a model that offers it (no Claude model does). In the desktop app, signed
   in to ChatGPT, it also needs Persistent mode turned on in Settings > General, a choice kept per
   ChatGPT account. The app shows that setting only when OpenAI's feature flag for it is on for the
   signed-in account; the provider's name does not matter.
4. With the pool's model list, each model compacts on the pool's per-provider policy
   (OpenAI models at 272K, Claude models at 400K by default); see `Auto-compact windows` in the
   [README](../README.md#auto-compact-windows). A `model_catalog_json` file or a
   `model_auto_compact_token_limit` in `config.toml` replaces it.
5. The block sets `capabilities = { remote_compaction = "v2" }`, so the pool writes the compaction
   summary. Without it Codex compacts any provider not named `OpenAI` itself, in a request without
   the thread's tools, which reads nothing from Claude's prompt cache and writes the whole history
   again. A machine connected before 2026-12-25 needs `Codex` rerun once, then Codex restarted.

## 5. Claude Code (Windows)

Skip this step when Claude Code is not installed (`claude --version`). Step 3 has already pointed it at
the pool.

```powershell
claude auth login --claudeai    # the user signs in; skip if Claude Code is already signed in
claude -p "Reply with exactly: gateway-ok"
```

Signing in, switching Claude Desktop to `Sign in with Claude.ai` and Remote Control consent are the
user's steps.

## 6. Report

The agent's final report contains: machine name, the first 12 characters of the key's hash, the
`Check` result, on Windows the bootstrap's last lines, and for each installed app its `gateway-ok`
reply (`Smoke` for Codex). Name the app steps skipped because the app is not installed. No key, no full
config files.

## Rotate, revoke, uninstall

| Goal | Steps |
|---|---|
| New key for this machine | `Init -Rotate` / `init --rotate`, then the owner runs `add <name> <sha256> --replace` |
| Revoke a machine (owner) | `ssh <pool-host> 'bash -s' -- remove <name> < ops/remote-client.sh` (`list` shows all; `disable`/`enable` suspend one) |
| Undo the Codex change | `-Action Uninstall` / `uninstall` (restores `model_provider`, removes the skill; add `-RemoveKey` / `--remove-key` to delete the key) |
| Remove the splitter and undo Claude Code (Windows) | `.\remote-client\Connect-AgentPools.ps1 -SignedInCode -Uninstall` |

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| Connection refused, timeout or a name that does not resolve | Not on the tailnet, Tailscale stopped, or a wrong host name. `tailscale status`; check MagicDNS is on. |
| 401 `Invalid API key` | Hash not registered, registered under another name, or the key was rotated. Compare `Status` with `list` on the pool host. |
| 429 `Too many failed attempts` | This address sent 30 bad keys in 15 minutes. Wait for `Retry-After`; fix the key first. |
| Codex: credential export fails | The helper or key file is missing (`Status`), or on Linux the Secret Service is locked. Re-run `Init` (keeps the key) to reinstall the helper. |
| Codex asks to sign in, or has no image tool | Codex is not signed in to ChatGPT, or the block predates image support: `codex login`, then rerun `Codex`. |
| Codex still uses the old provider | The desktop app was not restarted, or a profile or `-c` override sets `model_provider`. |
| Bootstrap: `Could not open the key` | It found an older Claude Desktop gateway entry first. Pass `-PromptKey` only if the owner wants to enter a key; otherwise remove that entry with `Connect-AgentPools.ps1 -Uninstall`. |
