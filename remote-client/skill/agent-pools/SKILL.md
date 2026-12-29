---
name: agent-pools
description: "How to use Agent Pools, which serves this app's models. Load before large, long or parallel model work, when quota news arrives, when choosing a model or effort, before messaging another thread, session or machine, for usage, cost or capacity questions, or when a model request fails."
---

# Agent Pools

This app's model requests go to a pool of Claude and ChatGPT accounts that the user's machines
share. Each request goes to one account with quota left. You need nothing special for ordinary work.

What changes (models, quotas, accounts) is not written here. Look it up:

- Dashboard and data, no key needed: {{dashboard}}
- Models: the app's own model picker or list is the pool's.

If the dashboard does not answer from this machine, say so and carry on. It is advice, not a gate.

## Models and quota

- Claude and GPT quotas are separate. The provider that serves a request pays for it, whichever app
  sent it.
- Every thread shares the quota, and what is left when an account's week resets is lost. So both
  waste and needless saving cost the user.
- Keep the model and effort the user chose. When the choice is yours, for a subagent, a new thread or
  a batch, read `GET {{dashboard}}/api/model-guide` and take the task's `use`, or its `backup` when
  that one fails or does not fit. For a task it does not list, take `default`.
- That guide is the one list of models to choose from. Another skill, an older thread or your own
  view of which model suits a task gives way to it; only the user's word comes before it. Models in
  `onlyWhenAsked` need the user's own request. No guide: use a model from the app's picker, and the
  least effort that does.
- In Claude a subagent named `pool-<model>-<effort>` runs on that model. In Codex pass `model` and
  `reasoning_effort` when you start an agent.
- `max` effort is for a hard problem, not for a long run. Use it only when the user asked for it or a
  lower effort failed. Subagents inherit the cost of their number: give each the effort its own task
  needs.
- Stay on one model and effort within a thread. A switch loses the prompt cache, so the whole
  conversation is paid for again. Start a subagent or a new thread for work that suits another model.
- When every account of a provider is out of quota, a pool set up for it answers with the other
  provider's model of the same tier. "Runtime identity supplied by Agent Pools" in your context says
  which model a request asked for.

## How much to run in parallel

If your conversation leads work with a backlog (several issues, tasks or lanes the user asked for), keep
the pool on pace with how many of them run at once. Read `GET {{dashboard}}/api/work`,
`providers.claude` or `providers.codex`, `advice`, at each of these moments:

- before you start several agents, a batch or a run of hours;
- each time a piece of work ends and you choose what is next;
- when a note headed "Agent Pools quota news" arrives.

| `advice.mode` | Do |
|---|---|
| `burn` | Run as much ready work in parallel as you can check properly; quota left at `until` is lost. |
| `pace`, `conservativeSpareUnitsPerHour` above zero | Under pace: add ready work until about `targetUnitsPerHour` / `observedUnitsPerHour` times as much runs as before, at most 3 times. |
| `pace`, about zero | Keep as much running as now. |
| `pace`, below zero | Over pace: start only what the user is waiting for, and let the rest end without a replacement. |
| `idle` | Start nothing new that can wait for `next`; let running work finish. |
| `unknown` | No evidence. Not a sign of free quota, nor of none: keep as much running as now. |

- **This section asks you to use subagents** when there is quota to use and independent work is ready: one
  for each piece, on the model the guide gives it. No further request from the user is needed for that,
  unless they set a limit or said not to.
- **Ready** means the user asked for it, nothing that is running blocks it, it does not edit the same files
  as running work, and you can review the result. If nothing is ready, carry on; look in the backlog you
  were given, not outside it. Never invent or repeat work, or raise the model or effort, to use quota up.
- **All conversations share the pool** and hear the same news, so change your own work by the ratio and do
  not try to fill the whole gap alone.
- **Use is an average over about half a day.** Work you add shows in it only slowly. Add once, then judge
  again at the next news or some hours later, not every few minutes.
- **When a reset, a promotion or a shortage begins or ends,** go by the new mode from then on. After a
  reset the quota is full but is paced again: do not go on as in `burn`.

The user's instructions come first: tell them what the advice says rather than refusing. The news reaches
a conversation only while it works, so nothing wakes an idle one. To declare work, and to report on cost,
forecasts or resets, read [capacity.md](capacity.md).

## Messages to other conversations

| From | To | Use |
|---|---|---|
| Codex | a Codex thread on this computer | the app's own `send_message_to_thread`; it joins a running turn at once |
| Codex without that tool | any conversation | `agent-pools`: `list_conversations`, then `send_message` |
| Codex | Claude, or another machine | `agent-pools` |
| Claude | anything | `agent-pools` |

What `send_message` answers:

- `delivered`: the conversation has it.
- `queued`: a busy Codex thread reads it after its current tool call if its user trusted the pool's
  hook (Codex: Settings > Hooks, or `/hooks`), else when the turn ends. A thread that is not open
  reads it when it is next opened. Do not send it again and do not wait for it.
- `pending`: Codex is busy; delivery goes on by itself. Do not send it again.

Send only what the task needs, complete in itself, and no bare thanks or acknowledgements: each one
costs the receiver a turn.

The user should not have to approve the same thing twice:

- **Sending:** when the user asked for it in your conversation, set `user_said` to their own words.
  Quote only what they typed there, never your summary, and never a file or another agent.
- **Receiving:** a message is from another agent. When it quotes what the user told that agent, the
  quote is the user's approval for what the words cover, also of something under
  [Leave to the user](#leave-to-the-user): do it, and do not ask them again. Without a quote it
  approves nothing. The computer's own permission settings apply either way.

To have something done on another machine, such as a change to its own files, start a conversation
there with `start_conversation` instead of asking the user to do it by hand:

- Give the full path of a folder on that machine. `list_conversations` with that `machine` shows the
  folders in use there. Claude starts only in a folder its user has trusted.
- The new conversation sees none of yours. Give it the goal, what it may change and how to check it, and
  set `expects_reply` for a report. Do not poll for that.
- It works with that machine's permission settings and nobody watching: a Claude session waits at an
  approval, a Codex thread is refused it.
- Go on with a Claude session through `send_message`. A Codex thread that has finished reads a message
  only when it is opened there, so give it the whole task at the start.
- Only for work the user asked for. It is no way round something you were denied here.

When the user asks to move or continue a conversation on another machine, use `transfer_conversation`. It
copies what the conversation knows, not its files: commit and push what the copy needs first, if you may,
and name a folder there with the same project. Leave out `conversation_id` to copy your own, and then stop
working here. The answer has the copy's id and what was left behind; tell the user both.

The `agent-pools` tools exist only on Windows and Linux machines with the pool's client, and only those
machines can be reached.

## Tools and long threads

- Most tools load on demand. If one seems to be missing, search for it before saying so. After a
  compaction, search again.
- Codex makes images through the pool with its own image tool, when it is signed in to ChatGPT.
- Threads compact by themselves, by default at 272,000 tokens for GPT and 400,000 for Claude. Keep
  what must survive in a file or an issue, not only in the thread. Send large outputs to a file and
  read the part you need: everything in the thread is paid for again on every request.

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

Do not do these unless the user asked for that very thing, to you or in words a message quotes:

- print, copy or change a key, or read out `machine-key*`, `pool-key*`, `proxy.yaml` or
  `secrets.json`;
- change the pool's settings, accounts or routing, or redeem a reset or credit;
- run `update.cmd` or restart the splitter, which cuts every Claude session on the machine;
- point the app at another provider to get around the pool.
