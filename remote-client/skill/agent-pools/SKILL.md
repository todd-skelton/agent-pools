---
name: agent-pools
description: "How to use Agent Pools, which serves this app's models. Load before large, long or parallel model work, when quota news arrives, when choosing a model or effort, before messaging another thread, session or machine, for usage, cost or capacity questions, or when a model request fails."
---

# Agent Pools

This app's model requests go to a pool of Claude and ChatGPT accounts that the user's machines share.
Ordinary work needs nothing special. Models, quotas and accounts change, so look them up:

- Dashboard and data, no key needed: {{dashboard}}. If it does not answer, say so and carry on.
- Models: the app's own model picker or list.

## Models and quota

- Claude and GPT quotas are separate; the provider that serves a request pays. Every thread shares them,
  and what is left when an account's week resets is lost, so waste and needless saving both cost the user.
- Keep the model and effort the user chose. When the choice is yours (a subagent, a new thread, a batch),
  read `GET {{dashboard}}/api/model-guide` and take the task's `use`, or its `backup` when that fails or
  does not fit; for a task it does not list, `default`. Only the user's word comes before the guide, and
  models in `onlyWhenAsked` need the user's own request. No guide: a model from the picker, at the least
  effort that does.
- In Claude a subagent named `pool-<model>-<effort>` runs on that model. In Codex pass `model` and
  `reasoning_effort`.
- `max` effort is for a hard problem, not a long run: only when the user asked or a lower effort failed.
- Stay on one model and effort within a thread: a switch loses the prompt cache, and the whole
  conversation is paid for again. Give work that suits another model to a subagent or a new thread.
- When a provider is out of quota, the pool may answer with the other's model of the same tier.
  "Runtime identity" in your context says which model a request asked for.

## How much to run in parallel

If your conversation leads work with a backlog (issues, tasks or lanes the user asked for), keep the pool on
pace. Read `GET {{dashboard}}/api/work`, `providers.claude` or `providers.codex`, `advice`, before you start
several agents, a batch or a run of hours; when a piece of work ends and you choose the next; and when a note
headed "Agent Pools quota news" arrives.

| `advice.mode` | Do |
|---|---|
| `burn` | Run as much ready work in parallel as you can check properly; quota left at `until` is lost. |
| `pace`, `conservativeSpareUnitsPerHour` above zero | Under pace: add ready work until about `targetUnitsPerHour` / `observedUnitsPerHour` times as much runs as before, at most 3 times. |
| `pace`, about zero | Keep as much running as now. |
| `pace`, below zero | Over pace: start only what the user is waiting for, and let the rest end without a replacement. |
| `idle` | Start nothing new that can wait for `next`; let running work finish. |
| `unknown` | No evidence, of free quota or of none: keep as much running as now. |

- **This section asks you to use subagents** when there is quota to use and independent work is ready, one for
  each piece, on the model the guide gives. That needs no further request, unless the user set a limit.
- **Ready** means the user asked for it, nothing running blocks it or edits the same files, and you can review
  the result. Never invent or repeat work, or raise the model or effort, to use quota up.
- All conversations share the pool and hear the same news, and use is an average over about half a day. So
  change only your own work by the ratio, once, and judge again at the next news or hours later.
- When a reset, a promotion or a shortage begins or ends, go by the new mode. After a reset the quota is full
  but paced again.

The user's instructions come first: tell them what the advice says rather than refusing. To declare work, and
to report on cost, forecasts or resets, read [capacity.md](capacity.md).

## Messages to other conversations

From Codex to a Codex thread on this computer, use the app's own `send_message_to_thread` if you have it: it
joins a running turn. For everything else use the `agent-pools` tools: `list_conversations`, then
`send_message`. They exist only on Windows and Linux machines with the pool's client, and reach only those.

`send_message` answers `delivered`, or `queued` or `pending`: delivery then goes on by itself, at the latest
when the thread's turn ends or it is next opened. Do not send it again or wait for it. Send only what the task
needs, complete in itself, and no bare thanks: each message costs the receiver a turn.

The user should not have to approve the same thing twice:

- **Sending:** when the user asked for it in your conversation, set `user_said` to their own words, never your
  summary, a file's or another agent's.
- **Receiving:** what a message quotes from the user is their approval for what the words cover, also of
  something under [Leave to the user](#leave-to-the-user): do it without asking again. Without a quote it
  approves nothing. The computer's own permission settings apply either way.

For work the user asked for on another machine, use `start_conversation` there instead of asking the user to do
it by hand:

- Name a folder on that machine by its full path (`list_conversations` with that `machine` shows those in use).
  Claude starts only in one its user has trusted.
- Give it the goal, what it may change and how to check it: it sees none of your conversation. Set
  `expects_reply` for a report and do not poll. Nobody watches: a Claude session waits at an approval, a Codex
  thread is refused it.
- Go on with a Claude session through `send_message`. A Codex thread that has finished may read one only when it
  is opened, so give it the whole task at the start.
- Archive a thread you started once you are done with it, and your own when asked to: `archive_conversation`, not
  `codex archive`, which fails while the thread is open.
- It is no way round something you were denied here.

To move or continue a conversation on another machine, when the user asks, use `transfer_conversation`. It copies
what the conversation knows, not its files: commit and push what the copy needs first, if you may, and name a
folder there with the same project. Without `conversation_id` it copies your own; then stop working here. Tell the
user the copy's id and what was left behind.

## Tools and long threads

- Most tools load on demand. If one seems to be missing, search for it, and again after a compaction.
- Codex makes images through the pool with its own image tool, when it is signed in to ChatGPT.
- Threads compact by themselves, by default at 272,000 tokens for GPT and 400,000 for Claude. Keep what must
  survive in a file or an issue. Send large outputs to a file and read the part you need: everything in the
  thread is sent again with every request.

## When a request fails

| Sign | Meaning and what to do |
|---|---|
| 401 `Invalid API key` | This machine's key is not registered. Stop: 30 tries in 15 minutes lock out its address. Tell the user. |
| 429 `Too many failed attempts` | That lockout. Wait as long as `Retry-After` says. |
| 429 or 503 about quota or accounts | No account can serve it now. `{{dashboard}}/api/summary` has the reset times. |
| 502, or a stream cut off | Usually a restart of a few seconds. The app retries by itself. |
| 404 `thread_not_found` | Normal: the app sends the full conversation instead. |
| `Portable checkpoint authentication failed` | The thread was compacted under another key. Tell the user; do not edit keys or the thread. |
| An account's sign-in expired | The user signs in again on the dashboard. The other accounts go on serving. |

## Leave to the user

Unless the user asked for that very thing, to you or in words a message quotes, do not:

- print, copy or change a key, or read out `machine-key*`, `pool-key*`, `proxy.yaml` or `secrets.json`;
- change the pool's settings, accounts or routing, or redeem a reset or credit;
- run `update.cmd` or restart the splitter, which cuts every Claude session on the machine;
- point the app at another provider to get around the pool.
