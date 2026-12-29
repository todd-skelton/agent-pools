# The port from Go

The pool's proxy used to be CLIProxyAPI `5b27856`, a Go program, with this repository's
`proxy-build/pool.patch`. Since 2026-12-28 it is the `pool-proxy` crate, on the same Corten revision
as the gateway and the service (`ae83e0cf`). The patch is in this repository's history up to
`109c22a`. Only what the pool was seen to use was ported. Where a module knowingly differs from Go,
its own documentation says how.

## What was ported

- Codex Responses to Claude Messages over HTTP streaming, and direct Codex and Claude requests: text,
  reasoning, tools (also namespaced, custom, and searched for by the client), images, web search and
  citations.
- Accounts: credential files, token refresh, model lists, session affinity, model-scoped quota,
  cooldowns kept over a restart, refill routing, outage holds.
- When every account of a model is out of quota: the other provider's model of the same tier.
- Compaction checkpoints and handoffs, in Go's sealed formats, so older threads still open.
- Claude token counts, image generations and edits, the model catalogs, the installed clients'
  versions, and the runtime identity section.
- The management API the service uses, sign-in, the usage queue, and `logs/main.log`.

## What was not

Each is refused, or absent, because no use of it was found:

1. The Responses WebSocket. It served 925,890 requests until 2026-12-25 and none after the Codex
   relays were removed that day.
2. Multipart image edits. Codex sends JSON: an edit from a Codex session answered 200 through this
   proxy, which refuses multipart.
3. Token counts for GPT models. While Claude is out of quota, a count gets the quota error.
4. The retry without rejected web search results (`claude_executor_search_provenance.go`): no use in
   the logs kept from 2026-12-26 on.
5. Other providers, `/v1/completions`, video, realtime, `/v1beta`, `/backend-api/codex`, plugin store
   and configuration endpoints, outbound proxies, and free-plan Codex accounts.

The duration in `logs/main.log` is always 0; the usage ledger has the real one.
`codex.stream-bootstrap-buffering` has no effect, because this proxy always does it: it holds back the
events before the first output, and a refusal among them moves the request to another account.

## Corten

Moved from `3b19711` to `ae83e0cf`. No framework gap was found, so there is no issue to link.
Quiet streams, CONNECT and shutdown on the new revision are covered by the gateway's tests.

What still runs and is not Rust:

- `cloudflared`, a third-party program, which `pools-rs tunnel` starts.
- The Claude Code sender (`shadow/src/claude_client/bridge/sender/register.ts`). Claude Code loads
  its plugin hook as TypeScript. It runs in Claude Code on the client, not in the pool.
- `Pool-Forward.ps1`, which `deploy/Move-Pool-Host.ps1` writes on the machine the pool moved from. It
  keeps an `ssh` port forward to the pool's host open and handles no request itself.

The scripts in `deploy/`, `ops/`, `proxy-build/` and `remote-client/` are run by hand or by an
installer.

`pool-proxy` is a workspace of its own. It replaces rustls with `shaped-rustls`, for the requests to
Claude, and that must not reach the gateway, the service or the client.

## Which proxy runs

`state/install.json`'s `proxyBinary` alone says which. Installing a version, or going back to one
(`--use`), does not change it.

1. **Select**: `install-pool-rs.sh --use <v> --select-proxy --canary-sha256 <hash>`
   (`Install-Pool-Rs.ps1 -SelectProxy -CanarySha256`, or `Deploy-Pool-Proxy.ps1 -Cutover`). The live
   install needs `token-refresh-owner: true` in `proxy.yaml`, set by hand, and the SHA-256 of the
   `pool-proxy` build that passed the canary. The operator vouches for the canary; the hash ties that
   to one build. `state/proxy-cutover.json` records it with the proxy it replaces and that build's
   SHA-256. A selection is refused when the proxy it would replace is not there, so there is always
   a verifiable way back. Only a first selection, with no record yet, has none.
2. **Start**: the service's next start switches, whatever starts it. It checks the same conditions
   first; if one fails it leaves the running proxy alone and logs `proxy-selection-refused`.
   `Restart-Pool-Rs.ps1` refuses a service restart that would replace the running proxy unless
   `-ProxyCutover` is given. Linux has no such script: check `/api/status` for held requests before
   `systemctl restart agent-pools-service`.
3. **Back**: `install-pool-rs.sh --rollback-proxy` (`Install-Pool-Rs.ps1 -RollbackProxy`, or
   `Deploy-Pool-Proxy.ps1 -Rollback`), then restart the service. The previous proxy's SHA-256 is
   checked before it starts as well.

There is no way back to Go: the service refuses a Go build and does not recognise one as its own.

A stopping proxy finishes its answers for up to five minutes while the next one already serves. One
that nobody stops is adopted by the next service.

## How it was checked

- Made-up translation cases, over 230 of them, answered as Go answers them. These compare the translators, not the
  body that is finally sent, and so missed three regressions that the live pool then showed: no cache
  breakpoints in requests translated for Claude (2026-12-28 17:00 to 2026-12-29 00:30 UTC), Codex
  model discovery and compaction handoffs (until 2026-12-28 19:28 UTC), and `text.format` refused for
  Claude. The service's tests now cover the body that is sent.
- Prompt cache after the fix (2026-12-29 01:05 to 01:27 UTC, 374 Claude requests from Codex): 97.0% of
  input read from it, against 96.9% under Go on 2026-12-27.
- Quota fallback answered in both directions on a spare port, with real accounts marked as out of
  quota. On the live pool it had not been needed by 2026-12-29 04:49 UTC.
- The switch was rehearsed on an install with made-up credentials and no network before it was done
  live: a build that works, one that exits at once, one that fails a check, one that is killed and one
  that hangs. Every failure went back to the previous proxy. Live, the new proxy served within 0.2 s.
- The service and the gateway on the new revision were rehearsed the same way, with the dashboard and
  the gateway's sign-in opened in a browser, and have been live since 2026-12-29 05:50 UTC. The service
  kept the running proxy. A gateway restart refuses new requests for up to 20 s, while the answers in
  progress finish.
