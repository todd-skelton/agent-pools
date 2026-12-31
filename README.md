# Agent Pools on Corten

Agent Pools in Rust on Corten: the program that runs the pool (`pools-rs.exe`), the scripts
that install and operate it (`deploy/`, `ops/`, `proxy-build/`, `remote-client/`) and the evidence that
it does what the Node version did (`golden/`: outputs recorded from the retired JavaScript). The
live install is `/home/toddskelton/AgentPools` on the mini PC (moved from Windows on 2026-12-06, below);
it holds only the pool's data (`auth/`, `state/`, `logs/`, `proxy.yaml`, `model-*.json`,
`model-guide.json`) and the installed builds (`pool-rs/`, `proxy/`). Only the port and the proxy
run there. The Node code left the install on 2026-11-01, and its copy here (`reference/`, the
`golden/*.mjs` recorders) on 2026-12-09; both are in git history before then.

To connect another machine to the pool over Tailscale (Codex on Windows, macOS or Linux; Claude Code
on Windows), follow [remote-client/CONNECT.md](remote-client/CONNECT.md). It is written for an agent
on that machine to follow, and the machine's key never leaves it: only its hash is registered.

Plan:

1. Golden outputs: what the current JavaScript produces from recorded inputs (`golden/`). Done.
2. `pool-core`: the forecast, routing, reset choice, quota windows, value report and summary in
   Rust with no web dependencies, matching the golden outputs exactly. Done: every golden
   output matches with no tolerance (`cargo test --release`, 15 tests): quota windows,
   normalized usage, routing order, `chooseReset`, both credit banks, reset policies, the
   capacity forecast (now, 72 replayed hours, 22 variants, including a kept drain-first boost), the usage value report and session
   usage (deployed and short windows, plus quota increments, pricing and settings), and
   `/api/summary` (now and five other times or missing documents).
3. A read-only shadow dashboard on Corten, compared with the live `/api/summary` over days.
   In progress: `shadow/` (below) runs beside the live service and checks every summary,
   forecast and value report it publishes; the evidence is collecting.
4. Writes and the public gateway, in the port only. Done on a copy, short of cutover (2026-10-28): the refresh cycle
   (`pool-core::refresh`, refresh.mjs with usage.mjs, quota-recovery.mjs, reset-lifecycle.mjs,
   notifications.mjs, projection.mjs and both adapters) takes its I/O through a trait and matches
   Agent Pools' own cycle on 46 scripted scenarios (65 cycles): every result, proxy call, event,
   sample, toast, save, hook call and final state (`golden/outputs/refresh/traces.json`,
   `cargo test -p pool-core --test refresh`). `pools-shadow run-copy` runs that cycle, the
   capacity publisher and a manual refresh on a copied state directory
   (below). The public gateway is ported (`gateway/`, below) on Corten's `Relay`.
   Agent Pools' inference relay and desktop (backend) relay were ported too, and removed on
   2026-12-25: Codex reaches the pool through the local splitter or the public gateway.
   Remove an installed `agent-pools-inference` unit (or "- inference relay" task) before
   updating past that: a version without `serve-inference` starts the read-only shadow instead. The model registry's
   build (`pool-core::registry`, model-registry.mjs: versions, lineage, efforts, the probe plan,
   the admission judges and the routing view) matches every call Agent Pools' own registry tests
   make (50), and `pools-shadow check-registry` rebuilds the live `state/model-registry.json`
   from its inputs, reading only (measured 2026-10-27: 20 models, generation 7, the same document
   and digest). The hourly refresh and the recheck run on the copy, probing through the stand-in
   rather than the real `codex` and `claude` tools (below). The supervisor's decisions
   (`pool-core::supervise`: health-policy.mjs's restart policies and process identity,
   proxy-takeover.mjs's adopt, spawn or wait plan) pass Agent Pools' own tests of them
   (`cargo test -p pool-core --test supervise`, 12, from platform.test.mjs and
   proxy-takeover.test.mjs).
5. Cutover: only with Todd's go-ahead. Ready to rehearse (2026-10-28): the live commands
   (`guardian`, `serve-service`, `serve-gateway`, below) run each Node
   process's job with its ports, files and event logs, and were rehearsed on a made-up install
   with the stand-in as a separate proxy process. The install (`deploy/`, below) and every
   cutover step, forward and back, were rehearsed against Agent Pools' own Node processes on
   the same made-up install. Done live (2026-10-28, version 0.1.0-bff8a30): gateway at
   15:46Z (about 16 s down), inference relay at 15:56Z (about 14 s), service with the tailnet
   dashboard at 16:00Z (about 10 s, proxy adopted, not restarted). Node's tasks for those four
   jobs are disabled, not removed. Model refresh, model recheck, backup and the cloudflare
   tunnel still ran on Node then; the tunnel and backup moved later that day (`tunnel`, `backup`),
   and the model refresh and recheck into the service (`Cutover-Pool-Rs.ps1 -Step models`).
6. Node retired (2026-11-01): the port had run every job for four days. Node's eight disabled
   tasks were exported (`D:\Users\ToddS\AgentPools-backups\node-tasks-20261101\`) and removed, the
   `.mjs`, `.vbs` and Node-only scripts deleted from the install, and its git history kept as
   `AgentPools-backups\agentpools-node-history-20261101.bundle`. What was still only there moved
   here: the operator scripts (`ops/`), the proxy patch and build (`proxy-build/`), the remote
   machine installer (`remote-client/`) and the last `dashboard.html` (removed on 2026-12-09).
   `Cutover-Pool-Rs.ps1`, which moved jobs between Node's tasks and the port's, went with them.

## The shadow

`shadow/` (`pools-shadow`) is the dashboard and `/api/summary` on Corten, built by `pool-core`
from the live install's files. It only reads: `state/pool-state.json`, the forecast, the value
report, the four `install.json` settings the port uses (`capacityForecast`, `resetPolicy`,
`expectedAccounts`, `usageLedger`), `model-prices.json`, the model registry, the sample logs
and the usage ledger. It never opens `auth/` or secrets, and calls the live service with
`GET /api/summary` only.

```powershell
cargo build --release -p pools-shadow
target\release\pools-shadow.exe   # http://localhost:8320 (PORT), settings in shadow/src/main.rs
```

| Route | |
|---|---|
| `/`, `/accounts`, `/usage`, `/policy` | the live dashboard's four tabs (overview, accounts, usage & value, automation), drawn on the server |
| `/live?tab=&filter=&open=` | the open tab, sent again whenever it changes (server-sent events for `<corten-live>`) |
| `/summary` | `/api/summary` as a page |
| `/api/status` | `/api/status` from the files (`processes`, `holds`, `usageLedger` are `null`: the live service's memory) |
| `/parity`, `/api/parity` | the parity checks: counts per kind, the last difference, the recent checks |
| `/api/summary` | `agent-pools-summary/v1`, written as `JSON.stringify` writes it |

Three checks run, each appended to `shadow-state/parity.jsonl`:

| Check | Live document | Shadow's build | Aligned when |
|---|---|---|---|
| summary (every 60 s) | `GET /api/summary` | `build_summary` over the files read just after, at the live `generatedAt` | the answer names the pool state's `checkedAt`, the forecast and the value report on disk |
| forecast (each one published) | `state/capacity-forecast.json` | `build_forecast` with the document before it as memory | the shadow saw the one before, and a pool state saved in the same refresh cycle |
| value (each report) | `state/usage-value.json` | `build_usage_reports` over the ledger up to the row count the report gives (`coverage.ledgerRows`), with the pool state and forecast on disk at its `generatedAt` | the shadow was watching before the report was built |

The proxy appends to the ledger while the report streams it, so no time cut-off reproduces what
it read (measured on the 04:25 report: cut-offs from its `generatedAt` to its write came out 33
rows under to 37 over). The rows it counted mark where its read ended, and cut there the
rebuilt report matched exactly.

`pools-shadow check-value` rebuilds the live value report once (about 17 s over 611,054 rows)
and prints the check. It uses the pool state and forecast on disk now, so it is only exact while
those have not changed what the report shows.

### The dashboard

#### Weekly plan weights

One unit is one baseline weekly allowance within a provider: Plus for Codex, Pro for
Claude. It is not a dollar amount, a task count, or a way to compare work across providers.
The live writer keys weights on the reported billing tier, not the credential filename.
The dashboard, forecast, summary and value report share the same `weeklyPlanWeight`.
A usage sample carries the weight in force when it was read, never the account's current one,
so a window that ended with quota left before its weight was recorded cannot be sized. The
value report's `waste.measured` counts such windows as `unmeasuredWindows` (present only when
there are any) and leaves them out of `unusedUnits`; a window that ended full counts zero.
A plan weight is an allowance per week. An account's main window is its all-models window of
a week or longer, so a 30-day window (a Codex plan on monthly windows) holds 30/7 weights. The
forecast converts that window's percentages at this size for both supply and demand, so its
natural supply per hour matches a weekly account's, and `weightedAccounts` still sums plan
weights. The value report sizes it the same way for quota used, the quota-rate fits and waste,
and a 30-day end in `waste.measured` carries `durationSeconds`. The request ledger keeps a Codex
header reading for a window longer than a week as `quota.main`, with its length in `seconds`. A
plan change that shortens or lengthens the window ends the old one early, so it is not waste.
Routing reads the main window whatever its length: whether an account is out (the `weekly`
reset trigger, before-lapse redemption, drain-first dispatch) and the refill runway. So does
detection of credits redeemed outside the pool, which treats a window that changed length
between two reads as a plan change. A window longer than a week is labelled in days
(`30-day`). The 30/7 sizing is an assumption about the provider, so each account on a main
window that is not weekly carries `windowCheck` in the value report: the quota it used against
what its spend predicts (`ratio`, null until there is traffic to compare), counting only use and
spend `since` its first reading of a window that long. Near 1 bears the sizing out; the Usage
page shows it under the account.
Codex Pro 100 and Pro 200 have **estimated** weights of 10 and 20, based on the prior
5x/20x tiers and [OpenAI's allowance change](https://help.openai.com/en/articles/9793128-about-chatgpt-pro-tiers).
The [Claude Max](https://support.claude.com/en/articles/11049741-what-is-the-max-plan)
and [Ultra (formerly Max 20x)](https://support.claude.com/en/articles/17728952-what-is-the-ultra-plan)
weekly multipliers are 5 and 10, respectively. These are not model-specific or five-hour limits.

For a new or revised tier, set `capacityForecast.planWeights["<provider>:<reported plan>"]`
in `state/install.json` to its weekly allowance divided by the provider's baseline.
Claude tiers can also be calibrated automatically when `seven_day.limit_dollars` is
reported. The pool compares only positive, recent all-model weekly allowances with a
same-provider Pro baseline (or consistent published/configured anchors); a reading from
one account applies to peers on the same tier. A changed allowance triggers a billing
recheck. Nulls, expired observations and conflicting denominators are not a calibration.
Explicit plan settings take precedence.

For Codex, a changed `plan_type` on a usage poll requests a fresh billing read.
The usage hint can be less specific than billing, so it never assigns a tier on its own.

The next refresh applies a configured change to **every** matching account; no restart or rename
is needed. Pro 500 (`codex:promax`) and other tiers without a supported weekly ratio show
unknown until configured. An enabled account with an unknown weight suppresses weighted
guidance for that provider, not ordinary account availability. Prices never supply a ratio.

Every new quota sample records its plan and resolved weight. A changed plan or weight
starts a new series, even if the percentage did not move. The forecast starts learning
from stamped readings rather than mixing old and new units. Archived, unstamped reports
retain the original account-week scale and `capacityForecast.weights` overrides; do not
compare those totals directly with the new scale. Absolute forecast settings such as
`spendEnterUnits` and `spendExitUnits` are now in baseline units. In a mixed value window,
`knownQuotaUnitsUsed` is the stamped subtotal; `quotaUnitsUsed` is null when observed
usage could not be weighted.

To recover forecast history at migration, use `ops/Export-WeeklyPlanHistory.ps1` with
`-BackupDirectory`, `-PoolState` and a new staging `-OutputFile`. This exports dated billing
confirmations, not credentials or usage. Preview with
`cargo run --release -p pool-core --example weekly-history-preview -- <install-root> <staged-file>`.
Place the reviewed file at `state/weekly-plan-history.json` before starting the service.
The forecast replays original weekly percentages only between consecutive matching account
plan and window confirmations, at most 36 hours apart. It does not bridge a tier change,
guess an ambiguous five-hour window, rewrite raw logs, or change value accounting.
Recovered hours without comparable readings are not counted as zero. Below the configured
observation threshold the demand ratio is unavailable; current weekly supply is independent.

For some minutes around a reset, a provider can answer with the window that just ended after it has
already answered with the new one. The forecast and the value report take such a reading as that
window going on: its use is not counted again, and the new window does not end. On 2026-12-28 one
such answer (34%, 0%, 34%, 0%) had added 6.8 units to Codex demand.

#### Reset and refill guidance

The live forecast adds `providers.<provider>.guidance` (`benefit-guidance/v1`) beside the
historical current-policy forecast. `/api/summary` includes the same block and the overview
shows, under each provider's Forecast details, the schedule, account deadlines, recurring supply, finite-horizon supply including
known banked benefits, extra useful work needed, and differences from the legacy baseline. The existing
`pace`, `creditPlan`, provider shortage state, routing prices and redemption automation are
unchanged. Legacy `pace.maxUnits` is a burst reference, not an optimum.

Claude account routing also considers the **next named single-model refill**. While its
model cap has room, eligible requests for that family prefer the holder; other models
prefer an ordinary account. If only holders are available, matching traffic takes the
first-ranked holder and other traffic the last. A sole eligible account still serves
either. These preferences expire within five minutes without fresh readings and do not
change model selection, credential pins, quota blocks, or when a refill is claimed.

Fable's weekly cap is exactly 50% of the shared weekly quota. The value report uses
that rule rather than fitting a percentage from usage samples. By default a scoped
refill's holder is reserved for that family when alternatives exist. To also allow other
traffic under ordinary account priorities, set `resetPolicy.claude.otherModelBudgetPercent`
in `install.json` to a map from the **exact grant ID** to a shared-weekly percentage
from 0 to 50. For a Fable grant, other usage is reported shared usage minus half of
reported Fable-cap usage. At the configured threshold the holder is reserved again.
This is a routing preference based on the latest reading, not a per-request spending
limit. No percentage is assumed for other families. The supervisor and proxy both
need this routing change; older proxies continue to use ordinary priorities.

A Codex window does not start its clock until first use: until then it reads 0% used and
its reset floats a full window ahead of each reading. An available Codex account whose main
window (weekly or 30-day) reads that way ranks first for new sessions, ahead of reset
dispatch and the drain order, so idle accounts start their windows instead of waiting for
their turn. The first reading after use fixes the reset, and the account returns to its
ordinary place; a reading still rounding to 0% lets go within ten minutes.

When no new session comes, the pool can start the window itself, so that an idle account's next
reset is not pushed back by the time nobody used it. `startCodexWindows` in `state/install.json`
turns this on and names the model that does it, or a family of the model registry for its current model:

```json
"startCodexWindows": "luna"
```

It is read again each cycle. Two readings must show the reset moving with the clock; the pool then
sends that account, and no other, one request for about 150 words. The proxy must allow this call
(`POST /backend-api/codex/responses` through `api-call`). `logs/pool-events.jsonl` has each request
(`window-start`, or `window-start-error`) and the reset it led to (`window-started`), which only a
later reading confirms. While the window still floats it tries again after 10 minutes, then after
twice as long each time up to 6 hours, and raises an alert when the third request fails too. These
requests are not in the usage ledger.

For Codex, `resetDispatch` separates what to do now from the shortage forecast. When a
known reset is projected to lapse and the recommended schedule avoids a lapse on that
holder by draining it now, prefer eligible queued work on the earliest-expiring ready
holder. Check the positive schedule segment, real credit, available quota, and deadline on
each forecast. In active mode the pool rechecks the credit and account before ranking new
sessions. Existing dispatchers see a temporary Codex balance across their configured
eligible rows, not a change to model admission. Shadow mode previews without acting.
The ordinary balance resumes without carrying the override into its ramp history. If a
fresh weekly reading confirms the holder reached the configured headroom and still lists
that credit expiry, the existing before-lapse redemption policy may consider it; roster,
runway, refusal, cooldown and automation checks remain in force.
`until` is the end of this preference, not an instruction to redeem. Without a usable
holder the API reports lapse risk only; no work is launched or counted by the forecast.

Guidance uses a deterministic, bounded search over hourly simulations: account priorities,
OpenAI redemption gates (resets restart the clock), Claude drain-first choices (refills keep
the renewal date), and up to three rate segments at quota/credit events. `optimal: false`
means best found, not a global-optimum guarantee. The objective is delivered work plus window
quota left at the end. Banked credits at the end have zero objective value and are reported
separately. Both current-policy and candidate schedules use the same horizon. The nominal
stock ledger includes overwritten quota and terminal stock stranded behind model/session
caps. Per-credit marginal value removes that credit and replays the chosen schedule; those
values are not independently additive.

The highest-scoring benchmark and the recommendation are separate: `recommended` selects a
lower peak when it is within `0.002 * naturalUnitsPerHour * horizonHours` of `bestFound`, and
publishes its exact ledger and objective gap. `capacityGainUnits` is the benchmark improvement;
`extraWorkNeededUnits` is the extra work delivered by the recommendation, not a minimum work
requirement. Account actions belong to that extra-work schedule. `currentDemandAction` and
`differsFromLegacyBaseline` compare policies at the same measured demand. `creditsModeled: false`
and `automation-off` mean banked benefits are excluded by policy, not that they are worthless.

`currentPolicyBasis` explicitly identifies bare `simulate` (the legacy `pace` baseline), not
an actual automation replay: real-time headroom, before-lapse selection, refusal/cooldown gates,
holder tie-breaks and future replanning are not reproduced. `legacyBaselineAction` and the
difference flag refer to that baseline; the flag requires a material provider-wide gain and is
not an account-specific attribution. For Claude, `creditPlanAction` and `creditPlanDrainBy`
copy the published plan without simulation; null values carry `creditPlanReason`.

`sustainableUnitsPerHour` is natural renewal only. `finiteHorizonUnitsPerHour` includes the
modeled banked benefit and ends at `until`; it is not indefinitely sustainable. No future
grants are assumed, other than [known resets](#known-resets). Every candidate rate is finite and capped at 100 times natural supply;
a segment at that ceiling carries `uncapped: true`, meaning use as fast as possible, and its
`unitsPerHour` is the modeled ceiling rather than a target. For OpenAI, a reset restarts the
window clock, so time spent draining before each redemption delays later renewals: the search
tries uncapped use until the last modeled redemption (`recommended.creditsUsedBy`), a pause
until the first window renews, then the recurring pace. Those segmented schedules assume each
first-use window starts in the hour it renews, as routing across the roster does; the legacy
baseline still leaves it idle until its drain turn. `feasibility: "unverified"` explicitly
avoids treating the quota model as a measured throughput limit. More useful work and a different account schedule may be required. Guidance never
records hypothetical work as actual demand or redeems a real credit. An account whose
usage cannot be read counts as last read for up to 24 hours while such accounts hold under half of
the provider's quota; past that there is no guidance. No plan spends a stale account's credits, and
no work is steered to a credit about to lapse while any Codex reading is stale. Disabled automation
prevents credit use in candidate runs.

#### Known resets

A provider sometimes announces that it will reset everyone's usage at a certain time. What is left of
the quota then is lost, so record it and the forecast has the quota used first. On the dashboard,
**Announcements** takes the provider, the latest time announced, its time zone and a note; or send the
service's own write (as for `/api/work`; `GET` lists them):

```json
POST /api/known-resets
{ "provider": "codex", "at": "2026-12-26T16:00:00-08:00", "note": "second reset, by 4 pm PST" }
{ "id": "codex@2026-12-27T00:00:00.000Z", "remove": true }
```

`at` needs its offset from UTC and must be within 35 days. The list is `state/known-resets.json`; a
write starts a refresh, which rebuilds the forecast (`pool-core/src/forecast/known.rs`):

- Every simulation empties the provider's windows at that time. A Codex window restarts its clock then,
  as OpenAI's reset of 2026-12-25 did; a Claude window is assumed to keep its renewal date, as with a refill.
- The recommended schedule is uncapped until the reset (`advice.mode` is `burn`, `knownResetAt` its time) in
  the last 24 hours, and earlier when using up what is left takes more than the planning demand.
- While it is, the balance goes to that provider with every step at once (`known-codex-reset`), instead
  of ramping, unless both providers have one. Nothing starts work by itself: orchestrators that read the
  advice do.
- Running short in the last 24 hours before it does not put the provider in `conserve`.
- Automation does not spend a banked reset in the last 24 hours before a free one, unless the banked one
  expires first. You can still spend one by hand.
- An announcement is a latest time. When, in the last 24 hours before it, most of the provider's running
  weekly windows start again before they were due, the reset has landed (`status: landed`) and the burn ends.
  At `at` it ends in any case; if the reset is late, record the new time.

#### Promotions

A provider sometimes gives more usage for a while, such as twice the usual limits over the holidays.
Then the same work moves the used percent half as far: without a record of it, demand reads too low
until some days after the promotion, and quota looks worth more work than it is. Record it on the
dashboard under **Announcements**, or with the service's own write:

```json
POST /api/promotions
{ "provider": "claude", "from": "2026-12-21T11:00:00-08:00", "until": "2027-01-03T16:00:00-08:00", "factor": 2, "note": "holiday usage" }
{ "id": "claude@2026-12-21T19:00:00.000Z", "remove": true }
```

Both times need their offset from UTC. `from` may be past; `until` must be within 90 days. Recording the
same provider and `from` again replaces the entry, for a promotion that ends early or is extended. The
list is `state/promotions.json` (`pool-core/src/forecast/promo.rs`). Keep an ended promotion on it for as
long as the usage measured under it is read (the value report's `analysisDays`).

- Quota units stay normal-rate units. A percent used while a factor of 2 runs counts double in the demand
  and in the value report's `quotaUnitsUsed`, `usdPerAccountWeek` and model fits, so they compare across it.
- `remainingUnits`, `weightedAccounts` and `naturalUnitsPerHour` are what the quota is worth now, so they
  double too. `sustainableUnitsPerHour` is the pace that lasts after the promotion.
- Every simulation gives what is left its usual worth again at `until`; the used percent stays. The
  difference counts as waste. The recommended schedule is the highest steady pace that does not run out
  before the end, then the usual pace.
- Running short after the end does not put the provider in `conserve` before it: what is saved is worth
  less by then, and demand is measured anew.
- `providers.<provider>.promotions` in `/api/capacity` lists those running or ahead. While one runs and
  there is no guidance (too many stale readings), `/api/work` targets `naturalUnitsPerHour`.

`shadow/src/dash/` is `dashboard.html` on Corten: `model.rs` ports its pure functions of `S`
(`/api/status`), `V` (`/api/value`) and `NOW` (names kept, so the two read side by side),
`fmt.rs` its en-US formatting in US Central time with daylight saving (`SHADOW_UTC_STANDARD_HOURS`,
default -6), and `views.rs` its markup as `html!`. The tabs are routes and the account filter
and open row are query parameters, so every view is a link and there is no script of the app's
own. Each tab's body sits in a `<corten-live>` on `/live?tab=`, which sends the tab, with the
header's count and freshness, whenever it changes:

- a save of `pool-state.json`, the forecast or the value report is noticed within a quarter
  second (their modification times), and the live service's memory (`usageLedger`, from
  `/api/status`) is read every 5 s; either makes open tabs read their inputs again;
- in between, the tab is drawn again each second, so countdowns and "ago" times move;
- a redraw that comes out the same (style numbers to a tenth of a percent) is not sent. The
  cursor is a hash of the fragment, so a page that is current and a reconnect get nothing.

Measured on the live install: a pool-state save at 11:53:58.781Z was on an open page at
11:53:58.949Z (168 ms). The shadow can be no fresher than the live service's saves: usage is
checked every two minutes, and the ledger's row count moves every 10 s or so. The pages
use the shadow's `/api/status`, with the live service's memory keys taken from its last
`/api/status` answer, and `state/usage-value.json`. Sign-in and refresh change the pool, so
the read-only shadow shows them disabled; on a copy they work (below).

Until Node was retired, every part was drawn with Agent Pools' page's own JavaScript (its last
`dashboard.html`) and by the shadow from the same documents at the same moment, and the words,
the tooltips and the computed sizes compared (the recorder and `pools-shadow render-dash` were
removed on 2026-12-09). On a live `/api/status` and value report (2026-10-27) every part matched for each filter, each
account opened, no value report, and `now` moved from -24 h to +14 days. Getting there fixed one
real difference: Intl rounds a tie away from zero on the shortest decimal (`$1,246.5` is
`$1,247`, `1.005` is `1.01`), where Rust's `{:.0}` keeps the even digit.

The live page sizes meters, bars and timeline marks with `style` attributes. Here each is a
custom property its component registers with `@property` and sets from data
(`style={WIDTH.pct(..)}`, written as `data-vars`): Corten puts the values in one style block
allowed by its hash, and after a live update the runtime sets them, so no page allows style
attributes ([corten#139 A size or position drawn from data needs style attributes, and allowing them opens style-src-attr 'unsafe-inline' for the whole app](https://github.com/todd-skelton/corten/issues/139),
closed). That comparison read the live page's `width:42%` against the shadow's
`--meter__width:42%`. The markup is the design system's components (below).

#### Declared work and capacity advice

`GET /api/work` (`work-advice/v1`, also through the public gateway for a signed-in session)
tells dispatchers in every project how far current use is from what the forecast recommends,
and what each kind of declared work costs. It is **advice only**: Agent Pools never refuses,
delays or reserves work, and a declaration is never refused for capacity. Each dispatcher reads
the advice and decides.

Per provider, `advice.mode` follows the forecast's recommended schedule:

| mode | meaning |
|---|---|
| `burn` | an `uncapped` segment: use quota as fast as useful work allows until `until`. A Codex reset restarts its window's clock, so draining before a redemption is the modeled best; `ceilingUnitsPerHour` is the model's ceiling, not a target. |
| `pace` | a target rate (`targetUnitsPerHour`, from the segment, else a fresh `pace.fullUse`, else natural renewal). `spareUnitsPerHour` = target - observed (all traffic, every project) - pending (running declared work the hourly usage report has not seen yet); it can be negative. |
| `idle` | the schedule expects no quota until `until` (target 0). |
| `unknown` | see `reason`; a missing or stale forecast is not spare capacity. |

A dispatcher declares a body of work with `POST /api/work` (same-origin JSON, as the
service's other writes: send `Origin: http://127.0.0.1:8318`), an upsert by `id`:

```json
{ "id": "chase-sets/lane-07/20261204T1410", "project": "chase-sets", "kind": "implementation",
  "provider": "codex", "model": "gpt-6.2-sol", "effort": "high", "rootSid": "<root session id>" }
```

`project`, `kind` and `provider` are required the first time an id is written; `rootSid` can
follow once the worker's session id is known (the Codex thread id, or the id given to
`claude --session-id`), and `{ "id": ..., "ended": true }` marks the end. Work without an end,
update or usage for two hours stops counting as running, and work on a root session that several
declarations name stops a day after its last write whatever the session uses, since that usage may
be any of theirs. Events are appended to
`state/work.jsonl`.

Two optional fields say what the work was: `row`, the dispatcher's own number for that kind of task
(`"11"`), and `label`, a short name for it (the id otherwise). Each
declared root session is a routing attempt in `state/routing-attempts.json` with its measured
quota units, list-price dollars and hours, whatever project sent it; one with a `row` is a
measured configuration on that row's ladder.

A body of work is its root session and everything under it: Codex subagents share the
root's session id and Claude subagents name their parent, so a benchmark that fans out ten
ways measures as one costlier kind of work. `costs` gives, per project, kind, model and
effort, the median quota units per declared hour of ended work (with `fitsInSpare`, spare
divided by that median, in `pace` mode). A root session several declarations name (a thread
reused for one task after another) holds all of their usage, so it gives no cost sample
(`sharedRootSamplesExcluded`); until 0.2.47 it did, and Corten's rates read 66-432 units an
hour.

Running work the usage report has not seen yet and whose kind has no measured cost
(`pendingUnknown`) is left out of `spareUnitsPerHour`, so a dispatcher could not tell how much
of the spare it would take. `conservativeSpareUnitsPerHour` counts it: each such entry at the
costliest measured kind with its model and effort, else the costliest measured kind on the
provider (`pendingEstimatedUnitsPerHour`; each running entry's `estimatedUnitsPerHour` and
`estimateBasis`), with `fitsInConservativeSpare` on each cost. It is null only when nothing on
the provider is measured (`pendingUnestimated`).

A lane may be started from either provider's client and run on either, so its `rootSid` can be
a session of the other provider than the one it declares (a Codex lane started from a Claude
session). Its usage is measured where the root's sessions are: running work is seen once the
root has sessions under either provider (`running[].rootProvider`, in whose units `unitsSoFar`
is), a cost sample is listed under the provider holding the root (quota units compare only
within one provider), and a routing attempt carries `rootProvider`. Until 0.2.47 such a lane
was never seen, and its kind was counted as unpriced until it ended or expired. For a cost
sample, every contributing session needs valid start and end timestamps contained within the
declared run, including its boundaries. Usage rows are aggregates and cannot be sliced by
time. Roots with incomplete or out-of-window usage are counted in
`rootOutsideRunSamplesExcluded`; that usage still counts toward provider-wide demand.

Quota is spent by the provider that serves a request, whichever client sent it, so running
work is listed and counted under the provider `state/model-registry.json` gives its declared
`model`; the declared `provider` is used only when the model is not given or not in the
registry. Work declared as `codex` on `claude-opus-5-5` takes Claude's spare. Measured usage
never depends on the declared fields: it comes from the pool's own session records under
whichever provider served each request.

What a declaration should say, for any project:

| field | meaning |
|---|---|
| `id` | one body of work; reuse it only to update or end that work |
| `rootSid` | the root session the work itself runs in (its Codex thread id, or the id given to `claude --session-id`), not the coordinating session: declare the work before usage starts and end it after usage stops to get a cost sample |
| `model`, `effort` | what the work is started on; the pool measures switches itself |
| `provider` | the provider expected to serve it, used only when `model` is not in the registry |
| `project`, `kind` | how the work is grouped for its costs |
| `row`, `label` | optional: the routing-table row it was routed by, and a short name |
| `ended: true` | as soon as it ends; work quiet for two hours stops counting as running |

A root several declarations name gives no cost sample, so one body of work per root session
measures best. A dispatcher deciding whether new work fits reads
`conservativeSpareUnitsPerHour` and `fitsInConservativeSpare`, which already count unpriced
running work; it is null only when nothing on that provider has been measured yet.

Threads also change provider, model and effort as they run. `session-usage/v1` prices each
provider's spend in that provider's units: `quotaUnits` is the session's own provider's, and a
session served by both has `quotaUnitsByProvider` (until 0.2.47 every provider's spend was
priced in the first provider's units, so a handed-off thread charged GPT spend as Claude
quota). A declared routing attempt names its model only when that model is at least 90% of the
root's spend (`declaredModelShare`; Claude Code's small side calls stay under the rest), and
its effort only when the root ran at that one effort (`efforts`; spend is not recorded per
effort). Otherwise the field is null. `/api/work` costs
stay keyed by the declared configuration: what dispatching it cost, switches included. `attribution` divides the usage window between
declared projects and undeclared use (interactive threads, orchestrators, projects that do
not declare). Units are the forecast's baseline weekly allowances.

`roles` (`pool_core::roles`) divides the same window by what the spend did: orchestration,
implementation, review, research, other, and what cannot be told apart. Agents report nothing
for it. It is built from the session report and the declarations already held:

1. A Claude subagent is a session naming its parent (`psid`) on whichever provider serves it.
   Following `psid` across providers finds each session's ancestors; `rootSid` stops at a
   provider boundary, so a GPT subagent of a Claude orchestrator is its own root there.
2. A session with subagents and no parent is an `orchestrator`. All of its own spend counts,
   including work it did itself instead of handing out.
3. A subagent takes the kind of the declaration under one of its ancestors written (declared
   or updated) nearest its first request, from 10 minutes before to 30 seconds after. A
   declared model of another family counts a minute further, since a pooled agent can be
   served by another model than it declared. With none in range it is `unmatched`.
4. A session a declaration names as its own `rootSid` takes that kind; kinds of different roles
   make it `mixed`. A Codex thread's subagents share its session, so a Codex thread that ran
   several kinds cannot be split further.
5. Any other session is `undeclared`.

A kind's role comes from words in it (`review`, `audit` and `security` are review;
`coordination` is orchestration; `benchmark`, `measurement`, `experiment` and `research` are
research; `implementation`, `fix`, `lane` and `prototype` are implementation; anything else is
other). `byKind` lists each declared kind with its role so the grouping can be checked, and
`orchestrators` lists the ten costliest orchestrators with their subagents' spend by role.
`apiEquivalentUsd` compares across providers; `units` are each provider's own. Checked on
2026-12-15 against two orchestrators' Claude Code subagent transcripts: 99% of their subagent
spend matched a declaration, and where a subagent's own description disagreed with its matched
kind, the description was usually the misleading one ("#3223 review fixes" is implementation).

#### Prompt cache

The value report's `cache` section (`pool_core::cache`) measures how much of each request's
input the provider served from its prompt cache, from the ledger's `in`, `cr` and `cw`, per
provider and per provider, client and model (`pairs`). Each has three windows: the value window
(`window`), its last six hours (`recent`) and the rest (`baseline`). `hitRate` is cache reads
over all input; `uncachedTokens` is uncached input plus cache writes; a cold request had at
least 4,096 input tokens and read nothing. Failed requests and rows without tokens are left out.

A pair is flagged (`alerts`, with its three largest recent sessions) when its recent window has
at least 200 requests and at least 10% of its provider's recent uncached input, and either
under 90% of its input was read from cache, over 10% of its requests were cold, or its hit rate
fell 3 points below its baseline while its uncached tokens per request at least doubled. The
share condition keeps Claude Code's Haiku helper calls, cold by design and small, from being
flagged. On Claude, cache writes and output drive quota (the value report's per-token-type fit
gives cache reads no weight), so a regression spends quota without any error: two in December
2026 (desktop Claude Code cloaked, and Codex developer messages moved into the system prompt,
under the proxy's pool.54 to pool.59 below) were found by hand days later. The Usage page shows
the hit rates as a "Prompt cache" card, and each alert is an attention item that links to it.
A new alert is also sent as a notification, once.

Two more things use the same counts, since a break on 2026-12-28 (the new proxy sent Claude requests
without cache breakpoints for about four hours of traffic) used about a week of one Max 20x account
and then made the pool look busier than it was:

- **The watch** (`cache::Watch`) judges the last 20 minutes of requests at every ledger drain. A client
  and model with at least 50 requests that read under 70% of their input from cache, when the last value
  report had them at 90% or more, is logged as `prompt-cache-broken` and sent as a notification, once
  until it recovers. This is the check to wait for after changing the proxy. Replayed over the ledger, it
  tells that break within minutes of the switch.
- **Broken hours** (`cache.brokenHours`): hours with at least 50 requests in which a provider read under
  70% from cache while its other hours read 90% or more. The forecast leaves them out of demand
  (`demand.brokenCacheHours` counts them), as it does hours without quota, because the same work used
  several times its usual quota then. An hour is left out only once a later one was sound: while a break
  goes on, its use is real and advice must not ask for more work on top.

### The design system

The dashboard is drawn with Corten's UI kit (`corten ui`, copied into the app as source) themed
to Agent Pools, and Agent Pools' own components on the same tokens:

| Layer | Where | What |
|---|---|---|
| Theme | `shadow/tokens/` (`ui.tokens.json` light, `ui-dark.tokens.json`, `ui.resolver.json`) | the kit's token names (`--background`, `--card`, `--primary`, `--muted-foreground`, `--border`, `--input`, `--ring`, `--radius`, ...) in Agent Pools' colors, and Agent Pools' own: `--success`, `--warning`, `--info`, `--subtle-foreground`, `--claude`, `--codex`, `--font-sans`, `--font-mono` |
| Kit | `shadow/src/ui/` (`ui.rs` lists them) | `Button`, `Card`, `Table`, `Alert`, `Badge`, `Input`, from `corten ui add` |
| Design system | `shadow/src/design/` | `Chip`, `ProviderDot`, `StatusDot`, `Meter`, `Stats`/`Stat`, `Kpi`, `Eyebrow`, `Segmented` |
| Dashboard | `shadow/src/dash/views.rs`, `signin.rs` and a stylesheet per component beside them | the top bar, attention, provider cards, timeline, the four tabs and the sign-in steps |
| Page | `shadow/static/base.css` | the theme's page colors, the font and element defaults |

Each text color meets WCAG AA (4.5:1) on the surfaces it is drawn on, and `--input` 3:1, in both
themes. The live page's quietest text (`#677c8d`, 3.98:1 on a card) and field border (`#2e4152`,
1.64:1) did not; `--subtle-foreground` (`#7a8fa1`) and `--input` (`#56708a`) replace them. The
dashboard is dark (`data-theme="dark"` on `<html>`); the light theme is the same files without
the attribute. The summary and parity pages follow the system's theme.

The kit's copies are the app's, edited where Agent Pools differs, and each edit is said at the top
of the file: `card` (one header row with a divider, `CardAction`, the dashboard's density),
`table` (dense rows, small uppercase headings, ellipsis), `alert` (`Info`, `Success`, `Warning`,
the role chosen where it is used, `AlertActions`), `badge` (`Success`, `Warning`). `button` and
`input` are as the kit ships them. Run `corten ui diff` in `shadow/` to see the edits and what a
newer kit changed. What the kit lacked is filed against Corten (below, Gaps).

#### Gaps

Filed against Corten from this port; each is worked around here as said:

- [#571 The kit has no meter, so every app draws a share used as a bar of divs with no meter role](https://github.com/todd-skelton/corten/issues/571): `design::Meter`, which has no meter role yet.
- [#572 The kit has no labelled figure (stat) or status dot, so a dashboard writes its own and names status only by color and title](https://github.com/todd-skelton/corten/issues/572): `Stats`, `Kpi`, `StatusDot`, `Chip`.
- [#573 Kit Card header has no slot for actions, so a card with a button in its header is an edit to the copied card](https://github.com/todd-skelton/corten/issues/573): `CardAction` in the copy.
- [#574 Kit tabs styles only TabGroup, so a nav of filter links (aria-current) has no segmented look](https://github.com/todd-skelton/corten/issues/574): `design::Segmented`.
- [#575 Kit Table has no stacked layout for phones, so a wide table only scrolls sideways or each app rewrites it as cards](https://github.com/todd-skelton/corten/issues/575): the phone rules in `accounts_tab.css`.
- [#576 Sizes from data (data-vars) in markup placed with raw() never reach the page's style block, and nothing says so](https://github.com/todd-skelton/corten/issues/576): `dash::Body`, rendered inside each response.
- Already open, with this port's case added: [#552 Kit Badge and Alert have no success, warning or info tone, and every Alert is announced as role=alert](https://github.com/todd-skelton/corten/issues/552) (the tones and `AlertRole` in the copies) and [#561 Kit control heights, spacing and type are literals, so a theme cannot give every control a 44 px touch target without editing each copied file](https://github.com/todd-skelton/corten/issues/561) (the density edits to `card.css` and `table.css`). Also met: [#551 corten ui init on an app that already has tokens adds a second theme instead of mapping onto the app's](https://github.com/todd-skelton/corten/issues/551) (init looked for `App::new` in `lib.rs`, and its `color-scheme` block was moved to `base.css`).

An unaligned check (the live service read its inputs at another moment than the files show) is
counted apart and never as a match. The shadow's tests (`cargo test --release -p pools-shadow`)
run each check over an install laid out from the golden inputs and require a match.

### Writes on a copy

`shadow/src/writer/` is the write side, run only on a copy of the install's state:

```powershell
target\release\pools-shadow.exe make-copy shadow-state\copy   # reads the live install only
target\release\pools-shadow.exe run-copy shadow-state\copy    # http://localhost:8321
```

`make-copy` copies the state documents, the four `install.json` keys, the usage-sample logs and
the public price table (`model-prices.json`), the model refresh's inputs (`model-families.json`,
the proxy's `state/live-models.json`, the lineage, the admission evidence and the calibration
preview), and writes stand-in Claude auth files that hold only a fake organization id. `run-copy` refuses
the live install and any directory with `state/secrets.json` (`writer::copy::guard`), starts a
stand-in proxy on a free loopback port (answers from the copy's accounts, refuses every credit
claim, logs each call to `logs/fake-proxy.jsonl`), and then runs:

- the refresh loop: `pool-core::refresh` every 120 s, 30 s after a degraded or follow-up cycle
  (`SHADOW_COPY_REFRESH_SECS` overrides the normal delay), saving `pool-state.json`, events and
  usage samples into the copy;
- reset claims (refresh.mjs `processReset`) within each cycle: a claim is journaled and saved
  before it is sent, and the stand-in refuses it (`no_credit` for Codex, `ineligible` for
  Claude), so the credit is backed off for 30 minutes and the next one is tried; nothing is
  spent (`an_exhausted_pool_claims_a_reset_on_the_copy_and_the_refusal_backs_that_credit_off`);
- the capacity publisher after each save: the forecast rebuilt and published;
- On the writable local dashboard (or as the tailnet owner), expand a Claude row under
  **Accounts** and choose **Review refill**. The confirmation names the account and the full or
  model-only grant. Confirming spends only that grant, after another provider check. It does not
  change automation or the weekly renewal date. Stale confirmations are not applied to another
  grant. Manual claims use the same pending journal, retry identity and refusal backoff as
  automated claims. The public machine-key gateway does not forward refill submissions.
- the dashboard, where Refresh is a form posting to `/refresh` (Corten's cross-site check
  applies: a cross-site POST gets 403), and so is each "Refresh", "Retry now" and "Refresh
  usage" (a row's comes back to that row). The read-only shadow keeps them disabled and answers 404;
- the dashboard's sign-in (`shadow/src/dash/signin.rs`): "Add account", "Connect ...", "Sign in
  again" and "Reconnect" open `/signin`, the live page's drawer as a page with no script of the
  app's own: choose a provider, "Open ... sign-in" (`POST /signin`, the proxy's
  `<loginId>-auth-url`), then the provider's page as a link, and a box for the localhost link a
  phone ends on (`POST /signin/finish`, checked as `finishSignin` checks it, then the proxy's
  `oauth-callback`) or "Cancel sign-in". The pending sign-in (`pendingSignin`, 15 minutes) is
  kept on the server, so the "Finish sign-in" banner is on every open page, and `waitForSignin`
  (a refresh now and every fourth of up to 24 checks) runs whether a page is open or not; a new
  account or a cleared sign-in confirms it ("Signed in: ... is connected", on the banner for two
  minutes). The stand-in signs nothing in, so on the copy a sign-in is submitted and never
  confirmed. Differences: the provider's page is a link rather than a tab the script opens (what
  the live page shows when its tab is blocked), and there is no "Paste from clipboard" button or
  submit-on-paste. Measured on 2026-10-27: Codex and Claude sign-ins started from the copy's
  pages reached the stand-in (`codex-auth-url`, `oauth-callback`, `anthropic-auth-url`), each
  start and a row's "Refresh usage" ran a cycle, and the banner followed a navigation;
- after a subscription change, open its row on **Accounts** and select **Refresh plan** to
  bypass that account's plan cache in the next cycle. **Plan last read** shows the last
  successful check; if the provider read fails, the row keeps the previous plan and shows
  the error. **Refresh usage** continues to use the normal plan cache;
- the proxy watch (pool-service.mjs `checkProxy`, every 10 s): the stand-in's health, its outage
  hold counters (`holds` on `/api/status`, `holdSince` saved with the state, start and clear
  logged and toasted), and the first refresh when the proxy was not up at start;
- the service's API: `GET /api/health`, `/api/capacity`, `/api/value`, and `POST /api/refresh`,
  `/api/login`, `/api/callback` behind pool-service.mjs's same-origin JSON check (8 KiB), the sign-in
  calls answered by the stand-in, which signs nothing in. The read-only shadow serves the
  documents and answers 404 for the rest;
- the usage ledger (usage-ledger.mjs's drain, `writer::ledger`): the stand-in's `usage-queue`
  popped in batches of 1,000 every `drainIntervalSeconds` (10) while the proxy answers, rows
  (`pool_core::ledger`) appended to `logs/usage-ledger/raw-YYYY-MM-DD.jsonl` by UTC day, rows
  held across a failed write (up to 100,000), files pruned past `rawRetentionDays`, a problem
  logged once per change, stats as `usageLedger` on `/api/status` and the dashboard. The live
  proxy's queue is never read (reading it removes records). The stand-in makes up
  `SHADOW_STANDIN_REQUESTS_PER_HOUR` (30) requests on the copy's accounts, client `stand-in`,
  with quota headers from its drifting windows;
- the value report (`writer::report`): `writeValueReport` two minutes after the start, then every
  `reportIntervalMinutes` (60), writing `state/usage-value.json` and `state/session-usage.json`
  from the copy's ledger, samples, state and forecast, and `state/routing-attempts.json`
  (`writer::attempts`: each root session declared through `POST /api/work`, with its `row`,
  `label`, project and kind, `source: "declared"`; several declarations under one root are one
  attempt carrying only the fields they agree on). While install.json names an
  `orchestratorRoot`, Agent Pools' `buildRoutingAttempts` join is kept as well: each dispatch in
  that orchestrator's `dispatch-log.jsonl` joined to the session its transcript started, and a
  root it covers is not counted again from a declaration. Without one the report says the
  dispatch join is disabled and holds the declared attempts. make-copy does not carry
  `orchestratorRoot`. The dispatch join is held to Agent Pools' own function over a fixture
  orchestrator (4 cases, 11 attempts, with no declarations),
  and `pools-shadow check-attempts` rebuilds the live `state/routing-attempts.json` from the live
  `state/session-usage.json`, `state/work.jsonl` and the orchestrator's log, reading only
  (measured 2026-10-27: 5,481 attempts, the same document). The [verified rate supplement](pool-core/src/model-prices-supplement.json)
  fills missing entries in new reports without replacing install prices. In `/api/value`, `unpricedRequests` counts
  requests outside the API subtotal, and `unallocatedUsd` is active plan spend that could not be
  split by model. Model and session costs estimate each account's share of prorated plan spend
  from priced requests, weighted by fitted quota use or API cost. Unpriced requests keep unknown
  costs and do not dilute the weights, so the estimates can overstate priced models' shares.
  Without positive weights, only a fully priced account can fall back to request counts.
  Neither missing prices nor unallocated spend imply idle time. Value vs plans divides the priced
  API subtotal by the full prorated plan cost for the same window;
- the model refresh (`writer::models`, model-refresh.mjs with model-store.mjs): three minutes
  after the start and then hourly (`SHADOW_COPY_MODEL_FIRST_SECS`, `SHADOW_COPY_MODEL_REFRESH_SECS`),
  under `state/model-registry.json.lock` (renewed while held, taken over only when stale, released
  only by its holder), the registry built from the live model lists, the copy's own `/api/status`,
  the families, the evidence and the lineage; the efforts the plan lacks probed (16 at most, least
  recently tried first, none started after 20 minutes); built again and written atomically with
  the lineage. Every five minutes (`SHADOW_COPY_MODEL_RECHECK_SECS`) the recheck rebuilds without
  probes while a family reports an unavailable effort. Output goes to the copy's
  `logs/model-refresh.log`. The probes never run `codex` or `claude` (Agent Pools' do, and that
  is a provider call): `writer::models::StandIn` sends the admission prompt to the stand-in, which
  answers it `OK`, queues it for the ledger and logs the pool's selector and status lines to the
  copy's `logs/main.log`; the answer is judged as the tool's output with Agent Pools' judges and,
  for Codex, its routing evidence from that log. Rows carry `standIn: true`, and the harness
  versions are the ones the copied registry recorded, so copied evidence keeps counting. The
  benchmark and arena fetches (external sites, one with a key) are not ported; the copy runs as
  `benchmarks: false` and keeps the snapshot it was copied with (the live service takes them:
  [Live mode](#live-mode)). The stand-in's model lists are
  re-read hourly and on `POST live-models/refresh` (which `/api/refresh` sends). Agent Pools'
  lock and recheck tests are ported (`writer::models::tests`), and
  `a_copy_admits_models_through_the_stand_in_and_publishes_its_registry` runs a refresh end to end;
- the guardian's stop: `POST /api/shutdown` with the run's management key as a Bearer
  (`managementKey` in `stand-in/keys.json`; anything else is 403 `Unauthorized`) answers 202,
  logs `supervisor-stopping`, sets `closing` on `/api/health`, and begins Corten's graceful
  shutdown (`corten::shutdown`, [corten#178 corten::shutdown](https://github.com/todd-skelton/corten/pull/178) for [corten#174 An app cannot begin its own graceful shutdown](https://github.com/todd-skelton/corten/issues/174)):
  writes get 503 `Service stopping`, the tasks are told (a cycle in progress finishes, the
  ledger drains a last time), and every listener closes. A signal stops the copy the same way.
  Measured on 2026-10-27: after the 202, the dashboard and gateway refused connections
  within 117 and 192 ms, and the process exited;
- the public gateway on `127.0.0.1:8324` for `Host: pool-copy.localhost`
  (`SHADOW_COPY_GATEWAY_PORT`; Agent Pools' 8330 behind the tunnel), `writer::edge` in front
  of the stand-in, which answers inference with a canned reply in each provider's shape (streamed
  when asked; the WebSocket for `/v1/responses` too) and queues each answer for the ledger. Every
  key is made up for the run; the copy's `stand-in/keys.json` has the registered machine
  `copy-test`'s key. The live install's `state/secrets.json` and `state/remote-clients.json` are
  never read.

#### Answering from memory

A copy answers as pool-service.mjs does, from what it holds (`writer::memory`): the pool state as
the refresh cycle last saved it, the forecast as last published, the value
report as last written, and install.json as read at the start (reset policies as the last cycle
loaded them). No request reads a file. Each change tells open dashboard pages to redraw
(`notice-memory`), so a copy no longer looks at file times.

`/api/status` and `/api/summary` depend on the moment only through each account's three readings
(usage, routing, credits: fresh for five minutes), so they are built once per change and kept
(`served::Answers`) until an input changes or a reading turns stale; `/api/summary`'s
`generatedAt` is set into the kept bytes per request. `/api/capacity` is
written out once per publication, and `/api/value` sends the bytes the report task wrote. The
read-only shadow keeps the same answers over the live install's files, each parsed once per save
(`sources::Install::doc`). Measured on 2026-10-28 (release build, 300 sequential requests, server
CPU per request, the copy before and after, then live `pool-service.mjs`):

| Route | Before (parse cache) | From memory | Live |
|---|---|---|---|
| `/api/summary` | 1.09 ms | 0.36 ms | 0.94 ms |
| `/api/status` | 2.14 ms | 0.16 ms | 0.57 ms |
| `/` | 2.24 ms | 0.63 ms | 0.78 ms (a static file) |
| `/api/capacity` | 0.68 ms | 0.10 ms | 0.16 ms |
| `/api/value` | 0.42 ms | 0.10 ms | 0.78 ms |

#### Compression

The shadow builds Corten with `compress` (`1149c5a` when measured; `ae83e0cf` now). Pages and JSON are compressed per request (zstd 1,
brotli 2 or gzip 1, by the client's `Accept-Encoding`). The dashboard's live stream is compressed
as one stream per connection, so a redraw that repeats the last one costs only what changed.
pool-service.mjs compresses nothing. Measured on 2026-10-28:

1. `/api/status` is 30,229 bytes as it is and 4,547 with zstd.
2. A `/live?tab=overview` stream over 120 s received 8 patches, 149,769 bytes uncompressed.
   Ten zstd streams in the same window received 8.2 to 8.3 KB each.
3. The process's working set rose from 45.0 MB idle to 54.3 MB with the eleven streams open
   (Corten holds a 480 KiB zstd context per stream). Server CPU was 578 ms per 120 s idle and
   1,859 ms per 120 s with the streams; a refresh cycle can fall in either window.

Cargo features are unified per build, so the gateway in the same binary compresses
too. A relayed `/v1/responses` stream asked for with `Accept-Encoding: zstd` comes back
`content-encoding: zstd` (314 bytes against 726), where Agent Pools passes the stream as
it is. That was [corten#205 With compress on, a Relay's answer is re-encoded per connection, so a gateway holds a 480 KiB coder for every relayed model stream and cannot opt out](https://github.com/todd-skelton/corten/issues/205);
since `1149c5a` ([corten#240 A Relay's answer is passed on as it came with compress on](https://github.com/todd-skelton/corten/pull/240))
a `Relay`'s answer passes as it came, and `Relay::compressed()` opts back in.

### Live mode

`shadow/src/live/` runs Agent Pools' own processes, one command each, on an install named on
the command line (nothing defaults to the live one):

| Command | Agent Pools | Ports (install.json, default) |
|---|---|---|
| `guardian <root>` | pool-guardian.mjs | none |
| `serve-service <root>` | pool-service.mjs, with the proxy child | `supervisorPort` 8318 |
| `serve-gateway <root>` | public-gateway-service.mjs | `publicGateway.port` 8330 |

`Install::open` accepts the live install only with `--live`, refuses `--live` on any other
root, and opens any other root only as a rehearsal (`state/rehearsal.json`) apart from the
live install. `pools-shadow make-rehearsal <dest>` makes one: make-copy's files plus made-up
secrets and machine key, ports 8340, 8341 and 8344, and this program at `pool-rs/0.0.0-standin/pool-proxy.exe`, which runs as the
stand-in when started as the proxy is (`-config <root>\proxy.yaml`) and refuses any other
config.

To publish the source registry without provider probes or benchmark fetches, set
`"models": "publish-only"` in `pool-rs/pool-rs.json` and restart the service. It tries on startup
and every five minutes. It reads the pool's existing account status, model lists, installed tool
versions, and recorded admission evidence; it does not mint new admission evidence. The existing
registry is kept if pool status is unknown or its timestamp is missing, more than 15 minutes old,
or more than five minutes ahead. Publishing does not change the model catalog generation merely
because account status changed, and it does not authenticate or deliver the registry to dispatchers.
Use `model-refresh <root> --live --registry-only` for a single publication with the same checks.

An effort is admitted while its latest probe is ok and under 14 days old, whichever tool version
ran it, so a nightly `codex` or `claude` update does not withdraw admission. Full maintenance
still re-probes every admitted effort whose latest probe ran on another version, and a failure on
the installed version, being the latest probe, withdraws it.

Full model maintenance is separate: it runs when `pool-rs/pool-rs.json` says `"models": true` (or
`serve-service` is given `--models`; a rehearsal never runs either live job): hourly at :15 and the recheck
every five minutes, one at a time, as "Agent Pools - model refresh" and "- model recheck" ran
`Run-Model-Refresh.vbs`, with the same lock, logs (`logs/model-refresh.log`,
`logs/model-recheck.log`), evidence rows and registry. A refresh that overruns skips the marks
it missed rather than drifting. The parts that were not ported for the copy are here:

- admission probes with the real tools (`live::admission::Native`, model-admission.mjs): the
  first `codex.exe`/`claude.exe` on `PATH`, no shell, the prompt on stdin, 240 s each, in a
  directory of its own under the temp directory that is removed after; Codex's verdict needs
  the pool's routing line in `logs/main.log`, whose stamps are read in the host's own time zone
  (the proxy writes local time; the dashboard's UTC-6 zone found nothing on the UTC Linux host
  until 2026-12-09). Each probe gets the environment
  `ops/Invoke-PooledLane.ps1` gives a lane: `CODEX_HOME` or `CLAUDE_CONFIG_DIR` set to the
  install's `profiles/codex` or `profiles/claude`, the pool's `clientKey` (and for Claude
  `ANTHROPIC_BASE_URL` at the proxy), the caller's own keys and Codex session variables removed.
  So `profiles/codex/config.toml` must hold the `account_pool` provider and paths that exist on
  the host. Node's probes inherited the user's own `~/.codex` and `~/.claude`; on the Linux host
  those did not exist and every probe failed before reaching the pool (2026-12-09). A failed
  probe's reason ends with the tool's last `Error` line (or Claude's `result`). Probing waits while a
  `controller-release-battery.ps1` runs (found with the process list, not CIM). A tool's
  `--version` is read again only when its executable changes, with a 90 s limit: Node read it
  every run with 30 s, and its timing out failed the whole refresh about 13 times since 10-19;
- the benchmark snapshots (`writer::benchmarks`, model-benchmarks.mjs and model-arena.mjs),
  once the last is 20 hours old, started only in the run's first 26 minutes and stopped at 38:
  Artificial Analysis (the key from `state/secrets.json`, never logged; every page of the cost
  endpoint at one index version, or nothing published) and Arena (the Hugging Face dataset
  pinned to the commit it read; Parquet read with the `parquet` crate, rows only, Snappy),
  each an immutable file published by hard link, then its pointer written atomically.

By hand, against the live install (2026-10-28): `pools-shadow fetch-benchmarks <root> --live
--out <dir>` published both snapshots under `<dir>` in 5 s; the AA one is Node's of 09:15Z
apart from its time and the two speed medians, which change between fetches (63 rows, 35 with
a cost), and the Arena one is the same document. `model-refresh <root> --live --probe codex
gpt-6-luna low` passed with its routing evidence (9 s) and `--probe claude claude-haiku-5-5
low` with its model usage (29 s); `model-refresh <root> --live --no-probe` and Node's
`model-refresh.mjs --no-probe` run one after the other wrote the same registry and lineage
apart from their times (4.7 s and 9.4 s).

Arena published 0 rows from 2026-10-21 to 10-28 on both sides: the dataset began naming models
by display name ("Claude Opus 5.5 (Max)") and the matching took only "<id>-<effort>". Both sides
now also take a display name: case-folded, spaces as dashes, matched to exactly one identity,
the parentheses holding one effort and nothing else. A name with a harness, a thinking budget
or a date ("GPT-5.6 Sol (xHigh, Codex Harness)", "Claude Opus 4.5 (High, 32K, 20251101)") is a
different configuration, and one with no effort ("Claude Opus 4.8") an unknown one; they stay
in `unmatched`. A fetch of revision `6852ae7a` (2026-10-28, 7.6 s) published 555 rows over 34
boards for 19 (model, effort) pairs, every pair of the last good snapshot (10-20, 253 rows) and
ten more, with none ambiguous.

The proxy child keeps Node's record format (`state/process-proxy.json`, `{pid, creationDate}`),
so either supervisor adopts what the other started. The port's `portOwner` reads the TCP
table (`GetExtendedTcpTable`); `Get-NetTCPConnection` took 27 s here, past the 20 s lookup
limit, and a takeover without a record then waited forever (`port-held-unidentified`). A
process's record (`ProcessId`, `CreationDate`, `ExecutablePath`, `CommandLine`) is read with
the process's own calls (`GetProcessTimes`, `QueryFullProcessImageNameW`,
`NtQueryInformationProcess`), not Windows PowerShell's CIM, which took about a second each and
once read nothing for want of a piped output; `a_running_process_reads_with_its_identity`
checks it field for field against CIM. Toasts go through WinRT from the process, not a
PowerShell child. Nothing the port runs starts PowerShell or wscript.

Rehearsed on 2026-10-28 (`shadow-state/rehearsal`, scripts `target/rehearse-*.ps1`):

1. The guardian started the service, which spawned the stand-in and wrote its record.
   `/api/health`, the dashboard and `/api/summary` answered 200. The gateway gave 200 with the machine key and
   401 with another.
2. A service started with the proxy running and no record found it by its port, adopted it
   (`process-adopted`) and wrote the record.
3. The adopted proxy, ended, was gone within 10 s (`process-exit`, `adopted`) and a new one was
   spawned with a new record. The spawned one, ended, came back after 10 s (`process-exit`,
   `retryInMs` 10000).
4. `state/guardian-stop.request` stopped the guardian, which stopped the service through
   `/api/shutdown` (`supervisor-stopping`). The proxy kept running, and the next guardian's
   service adopted the same PID from the record.
5. The service, ended, was restarted by the guardian (`supervisor-exit`), and the new one
   adopted the same proxy.

Resources, measured over 60 s on 2026-10-28 at about 13:19Z. The Node processes serve the real pool,
and the port serves the rehearsal with no outside traffic, so CPU is not like for like:

| Process | Node working set / private | Port working set / private | CPU per 60 s, Node / port |
|---|---|---|---|
| guardian | 20.2 / 73.6 MB | 11.3 / 2.0 MB | 62 / 47 ms |
| service | 74.8 / 124.6 MB | 35.9 / 26.3 MB | 1,031 / 516 ms |
| public gateway | 6.2 / 76.1 MB | 9.9 / 2.2 MB | 0 / 0 ms |

### Install and cutover

`deploy/` holds three scripts. The build makes two programs from one source:
`pools-shadow.exe` (a console program, for commands by hand) and `pools-rs.exe` (the same with
no console window). The scheduled tasks start `pools-rs.exe` directly; until 0.2 they went
through wscript and `Run-Pool-Rs.vbs`, as Agent Pools' own tasks still do.

1. `Install-Pool-Rs.ps1 -Root <install> -Exe <pools-shadow.exe> -Version <v> [-RegisterTasks]`
   copies both programs and the static files into `<install>\pool-rs\<v>` (with `build.json`:
   SHA-256s and commit). A version is never replaced. It writes `pool-rs\pool-rs.json`
   (`current`, `previous`, `tailnet`) and points every registered task of the port's at
   `pool-rs\<v>\pools-rs.exe`. With `-RegisterTasks` it registers "Agent Pools (rs) -
   subscriptions", "- public gateway", "- cloudflare tunnel" (logon plus a
   5-minute keepalive, IgnoreNew; all but the guardian restart on failure; the gateway and
   tunnel at priority 4) and "- backup" (03:30 daily and at logon). New tasks start disabled.
   `-Use <v>` points `current` and the tasks back at an installed version of 0.2 or later.
   Agent Pools' own files are not changed. The keepalive does not end a running task when its
   day ends (`StopAtDurationEnd`, which `New-ScheduledTaskTrigger` sets): until 0.2.28 it did,
   so each night the gateway and the tunnel were cut and the guardian was ended
   while its service ran on unwatched. A task registered that way is corrected by the next
   install.
2. `Restart-Pool-Rs.ps1 -Root <install> -Step service|gateway|tunnel|all` starts a
   command again on the current version: the service through `state\guardian-stop.request`
   (the proxy is adopted, not restarted), or through `POST /api/shutdown` when its guardian is
   gone, the others by stopping and starting their task.
3. Until 2026-11-01, `Cutover-Pool-Rs.ps1 -Root <install> -Step gateway|inference|service|tunnel|backup|models [-Undo]`
   moved one job between the Agent Pools task and the port's: it disabled the old task, stopped
   its process (the service through `state\guardian-stop.request`, leaving the proxy running),
   enabled the port's and waited for it to listen and pass its health check. Every job had moved
   by 2026-10-28; the script was removed with the Node code (it is in this repository's history).

The jobs Agent Pools ran through wscript and Windows PowerShell are commands of the program
(`shadow/src/live/ops.rs`): `tunnel <install>` (Run-Cloudflare-Tunnel.vbs), `backup <install>`
(Backup-Pool-Secrets.ps1: the same zip, protected with DPAPI for this account, the newest 14
kept) and `restore [<backup>] [--target <dir>] [--list]` (Restore-Pool-Secrets.ps1, into a new
directory only). Each restores the other's backups.
A backup holds what nothing can work out again: `auth/`, `proxy.yaml`, the secrets and keys, the
registered machines, the settings and recorded state, known resets and promotions, imported plan
history, model approvals, the model guide with its earlier revisions, model families and prices,
and the tunnel's configuration (`BACKED_UP` in that file). Usage, forecasts and logs are left out.

The scripts refuse the live install without `-Live`, and any other root that is not a rehearsal.
The static files are compiled into the program (`corten::assets::embed!`, since
[corten#268 Static files are a directory found at run time, so a built program cannot be deployed by itself and each app writes its own lookup](https://github.com/todd-skelton/corten/issues/268)
closed), so the install is the two executables and `build.json`.

Rehearsed on 2026-10-28 on `shadow-state/rehearsal`. Agent Pools' own `.mjs` files were copied
there and run by rehearsal tasks ("Agent Pools rehearsal (node) - subscriptions", "- public
gateway") on the rehearsal's ports, against the stand-in proxy. The port's tasks were
"Agent Pools rehearsal (rs) - ...". Times are measured:

1. Node's service adopted the proxy the port had started (PID 142292) from its record.
2. Gateway: Node to the port with an outage of 17 s (stopped 14:07:30Z, the port listening and
   answering at 14:07:47Z). Back to Node took 16 s, and forward again was a no-op.
3. Service, three times (forward, back, forward): Node's guardian stopped on the stop file in
   4-5 s, and the next service adopted proxy 142292 each time ("adopted, not restarted"). The
   port's `/api/health` was down for 27-40 s per handover, Node's for 36 s.
4. Killing the guardian and the service together left the pool down until the next 5-minute
   keepalive (185 s in one run, 203 s in another), then it came back on the same proxy. The
   same holds for Agent Pools: its guardian is not watched by anything but that trigger.
5. A cold start from the task to `/api/health` 200 took 25.7 s. Of that, 16.8 s passed before the
   guardian process existed (Task Scheduler and wscript) and 8 s more before the service did.
   Where those 8 s go is not yet measured; the guardian only reads the secrets and asks
   `/api/health` (1 s timeout) before it starts the service.

Found and fixed while rehearsing: the scripts read the port's owner from `netstat`, since
`Get-NetTCPConnection` took 27 s per call here. They also match the service's command line with
the install path unquoted, as the guardian starts it.

### Moving the install to a Linux host

`deploy/Move-Pool-Host.ps1` moves a Windows install to a Linux host prepared with
`deploy/install-pool-rs.sh --units`, and back.
Its Linux half, `deploy/pool-host-remote.sh`, is sent over ssh on each run. The two pools
never run at once, since both would refresh the same tokens.

1. `-Phase Presync`, while the pool runs here: every file of the install but its builds
   (`build\`, `pool-rs\`, `proxy\`, `node_modules\`) and its credentials and secrets (`auth\`,
   `state\secrets.json`, the certificates, the tunnel's, `proxy.yaml`, DPAPI blobs) goes over by
   `tar | ssh -C | tar`. A file already on Linux with the same size and modification second is
   skipped, so a presync repeated shortly before the switch sends only what changed, and a broken
   stream is retried from what arrived. Files written in the last 15 minutes (the live logs) are
   left for the switch, since one changing under Windows `tar` ends the stream. The SHA-256
   of each file sent is compared on both sides, and a file that differs is sent again at the
   switch. A top-level folder nothing has written to for a week is recorded as frozen and not
   listed again.
2. `-Phase Switch [-Detach]`, the outage: the moving tasks (`-Move`, default service, gateway,
   tunnel, backup) are disabled and stopped, along with the proxy. The files changed since the
   presync go over, with every credential and `state\install.json`, and are compared by SHA-256;
   every file's size is compared. `-Overlay` (`{"install": {...}, "paths": {...}}`) replaces
   install.json settings (`proxyBinary`, `claudeCode`, `orchestratorRoot`, which a Linux host
   cannot read when the orchestrator stays on Windows: declared work keeps measuring) and maps Windows
   paths outside the install (the proxy's `installed-clients`) to Linux ones. The Windows root
   becomes the Linux root in `proxy.yaml` (`auth-dir`, the live-model cache, the quota-fallback
   inputs, the compaction key file) and the tunnel's `config.yml`, and a Windows path left in
   either fails the switch. Then the Linux units start, and "<prefix> - forward" holds `ssh -L` for the proxy,
   service and gateway ports, so this machine's clients keep their addresses. With
   `-ClaudeProfile`, "<prefix> - claude split" runs the splitter here, where its DPAPI-sealed key
   opens. The Linux units are enabled once the health API, `/v1/models`, the gateway,
   the splitter's own check and Linux's listeners all answer through the forward within
   `-HealthSeconds`. On any failure after the stop, it rolls back: Linux stops, every file
   Linux wrote comes back (a refreshed token above all) and is compared, and this machine's
   tasks start again. If the rollback itself fails, the tasks stay disabled and `last.json` says
   so.
3. `-Phase Back` is that return, for an install that moved.

After a move, this machine's clients can reach the Linux host directly instead of through the
forward. The Linux host serves its proxy on the owner's tailnet over HTTPS
(`tailscale serve --bg --https=8317 http://127.0.0.1:8317`; its dashboard and `/api/work` are
already on `https://<host>.<tailnet>.ts.net:8443`). The Claude splitter's `splitter.json`
`poolOrigin` becomes `https://<host>.<tailnet>.ts.net:8317`. It accepts only HTTPS
or loopback HTTP, so the pool key never leaves this machine in plain text.

`-Detach` runs the phase as a one-time task, so nothing that reaches the pool through this
machine has to carry it through the outage. Logs and `last.json` are in
`%LOCALAPPDATA%\agent-pools-move\<install>`.

Rehearsed on 2026-12-05 from a Windows rehearsal (ports 8340-8345, with a splitter profile of its
own) to a Linux rehearsal over Wi-Fi, the forward over the tailnet. Times are measured:

1. A forced failure (`-RehearseFailure health`): Linux answered through the forward 4 s after
   its units started, then the rollback brought back the 4 files Linux had written and the
   Windows service answered again, 47 s after the stop began.
2. The switch: 23-24 s of outage, of which the Windows stop took 11-12 s. Linux's ledger,
   samples and event log each began with the whole Windows file. A killed forward was back in
   3.2 s.
3. Back: 25-35 s. The Windows files then began with Linux's whole files, and 10 of 10 copied
   back were identical.

Found and fixed while rehearsing: an `ssh` given the task's headless console for stdin outlived
its finished remote command, so every `ssh` now has its stdin written and closed and a deadline.
`state\install.json`, rewritten on Linux by the overlay, was not sent again when unchanged here.
Windows `tar` writes file attributes GNU tar warns about once per file (`--no-fflags`).
On a real install the bulk is about 155,000 files (4.4 GB), mostly Node-era archives; the first
presync moves them outside the outage, at whatever the link allows.

### Memory on a shared Linux host

The units run in `agentpools.slice`, which keeps 1 GiB for the pool when the host runs short, and
ask the kernel to end almost any other process first (`OOMScoreAdjust=-900`). If one process of the
service is ended anyway, the others keep running (`OOMPolicy=continue`) and the guardian starts it
again.

A running unit keeps its old slice, and the proxy outlives a restart of `agent-pools-service`, so
units written before these settings take them up only after a full stop:

```bash
sudo systemctl stop agent-pools-service
sudo systemctl kill --kill-whom=all agent-pools-service   # the proxy it left running
sudo systemctl start agent-pools-service
```

### Operating the install

`ops/` holds the scripts that change the install or this machine's clients, each with `-Root`
(default: the live install, `deploy/common.ps1`'s `$LiveRoot`):

| Script | Does |
|---|---|
| `Set-Pool-Secret.ps1 -Name <key>` | one named secret into `state/secrets.json`, from hidden input |
| `Remote-Client.ps1 -Add <name> \| -Remove <name> \| -List` | machines allowed through the public gateway (`state/remote-clients.json`, key hashes only; the new key goes to the clipboard) |
| `remote-client.sh add <name> <sha256> [--replace] \| remove \| disable \| enable <name> \| list` | the same registry on a Linux pool host (bash and `jq`; `AGENT_POOLS_ROOT` or `--root`), from the hash a machine's `Connect-Machine` printed: its key never leaves it. Runs piped: `ssh <pool-host> 'bash -s' -- list < ops/remote-client.sh`; see [remote-client/CONNECT.md](remote-client/CONNECT.md) |
| `Protect-Pool-Files.ps1 [-Report]` | `auth`, `profiles`, `state`, `logs` and `proxy.yaml` readable by this account, SYSTEM and Administrators only |
| `Set-Public-Gateway.ps1 [-Hostname <h>] [-Remove]` | the Cloudflare tunnel, its DNS route and `state/cloudflared/config.yml`, `install.json`'s `publicGateway`, and the gateway and tunnel tasks |
| `Invoke-PooledLane.ps1 ...` | one chase-sets lane (`.orchestrator/dispatch-lane.ps1`) with the pool's key and the install's `profiles` |
| `Start-Claude-Browser.ps1` | `claude --chrome` signed in as itself, with the pool's variables unset |

`remote-client/Connect-AgentPools.ps1 -Url https://<public hostname>` runs on a remote machine: it
points Claude Desktop there at the gateway with the key `Remote-Client.ps1 -Add` issued.

### The proxy build

The pool proxy is the `pool-proxy` crate, on the same Corten revision as the gateway and shadow
binaries. It is a workspace of its own, since it replaces rustls: build it with
`cargo build --release --manifest-path pool-proxy/Cargo.toml --target-dir target`.
The installer copies it beside `pools-rs.exe` but does not change
the selected `state/install.json` `proxyBinary`. Use the explicit cutover command only after the
canary and token-refresh ownership checks pass.

1. It replaced a patched Go proxy, CLIProxyAPI, whose patch (`proxy-build/pool.patch`) is in this
   repository's history up to `109c22a`. [PORTING.md](PORTING.md) says what was ported and what was
   not. What the later Go versions changed, and why: the 7.2.158-pool.32 Claude Responses message
   phase fix (2026-11-02): completed answers carry `final_answer`; intermediate, tool-use and
   truncated messages carry `commentary`, in both streaming and non-streaming output.
   Regression tests also ensure an earlier text block is not labeled as the final answer.
   7.2.158-pool.33 (2026-11-03) re-reads an installed client's version a minute after a failed
   `--version`, not six hours later: one failed read at start had kept Codex at the compiled
   0.154.0, whose model list hides gpt-6.1-sol, gpt-6-sol and gpt-6-luna.
   7.2.158-pool.34 (2026-11-10) retains exact tool-name mappings across Claude Message
   Thread continuations in a bounded caller/account/upstream/model-scoped memory cache.
   Missing state, account rotation and continuation tool-set changes request the API's
   full-history replay instead of leaking internal MCP aliases. Upstream thread replay
   error codes are preserved. Regression tests cover streamed and non-streamed tool calls,
   repeated continuations, rotation/replay, caller isolation, expiry and cache limits.
   7.2.158-pool.35 (2026-11-15) drops empty and whitespace-only text parts when translating a
   Responses request to Claude: Codex sends an uncaptioned image as an empty `input_text`,
   which Anthropic refused with 400 on that turn and every later one in the thread.
   7.2.158-pool.36 (2026-11-22) keeps a Fable-only 429 (`7d_oi` rejected, shared 7d allowed)
   model-scoped when Anthropic sends no 5h headers, as it does for some subscriptions; the
   5h window still has to be allowed when it is reported. Requiring the 5h header had turned
   every Fable limit on those accounts into a credential-wide block of all models until the
   weekly reset. The proxy restores a saved credential-wide block on restart, so an account
   blocked before pool.36 needed one `POST /v0/management/recover-quota` after the deploy.
   7.2.158-pool.37 (2026-11-23) applies that to every model family's window (`7d_oi`, which
   is Fable's, and an `opus`, `sonnet`, `haiku` or `fable` scope), not Fable's alone; a window
   of another scope (`oauth_apps`, `cowork`) still blocks the credential, also when it is
   rejected alongside a model window (overage, rejected on every subscription without extra
   usage, does not count). `recover-quota` takes `keep_models`: those models keep their
   blocks while every other block it may clear is cleared, and a credential's `quota` reason
   that only sums its models' blocks is no longer cleared (it reported a change on every
   call). A single Claude model's limit never blocks the whole account: the service sends
   `keep_models` for the models a spent (or unread) model window covers, matched by the
   window's scope, instead of skipping recovery for the whole account. It still waits when a
   spent window names no model the proxy routes (it cannot tell which models to keep), and for
   Codex, whose model limits are also flagged by status and whose usage-limit 429 blocks the
   credential.
   7.2.158-pool.38 (2026-11-23) marks each model in the routing view with `quota`: whether
   its block is a quota failure `recover-quota` clears. `quota_blocked`, the routing view's
   flag, and `recover-quota` itself now use those same tests, so `quota_blocked` means there
   is something to clear. A model blocked for another reason (a 404's model-support cooldown,
   an auth error, a 500 after its 429) no longer makes the service ask, every cycle, for a
   recovery that changes nothing. When a credential-wide 429 sweeps the other models into
   its block, each keeps its own last error (a 529, say); recovery used to read that error
   and leave the model blocked until the weekly reset, and now clears it with the
   credential's block. The service counts a model without the field (an older proxy) as
   quota.
   7.2.158-pool.39 (2026-11-23) keeps a swept model's own cooldown when recovery clears the
   credential's block over it: a model that a 404 or an unsupported-model error had blocked
   for 12 hours, or an auth error for 30 minutes, stays blocked until that cooldown ends
   instead of being tried again at once. The sweep leaves the model's error and its time
   alone, so the cooldown is the one the error set (one function now gives those lengths to
   both). A credential-wide block is the quota's whatever the credential's last error says:
   a request already running on another model that failed afterwards (a 529, say) overwrote
   that error, recovery then left every model blocked until the weekly reset, and pool.38
   also stopped reporting the block as one to clear. Two gate tests that raced their own
   channels are fixed: a Responses stream test closed its data before queuing the error the
   forwarder checks for once data closes, and a publisher test counted a payload the old
   publisher queued before it stopped. The session
   cache's refresh test runs on a 1 s TTL instead of 100 ms, so a loaded machine oversleeping
   by 40 ms no longer expires the entry it checks.
   7.2.158-pool.40 adds the short-lived, model-specific refill routing preference described
   under Reset and refill guidance. The proxy applies it only to eligible Claude accounts.
   7.2.158-pool.54 (2026-12-07) treats Claude Code started by the Claude desktop app
   (`claude-cli/<version> (external, claude-desktop, ...)`) as native Claude Code, like `cli`,
   `sdk-cli` and `claude-vscode`; every other native signal is still required. Upstream counted
   it as a foreign client and cloaked it, replacing its system prompt. For a side query whose
   only message is a growing transcript, such as the auto-mode permission classifier, that put
   the fixed monitor rules after the transcript, so no prefix repeated: measured on 2026-12-07,
   one desktop session's classifier calls since 2026-12-04 numbered 23,029, wrote 1.93B cache
   tokens (84k each) and read none, against 49M written by its main loop.
   7.2.158-pool.55 (2026-12-07) accepts any patch release of the baseline's minor line as
   native Claude Code; upstream required the exact installed version. The desktop app ships
   its own build, and clients update on their own schedule, so on the day pool.54 shipped the
   desktop sessions ran 2.1.335 and the CLI 2.1.339 against the pool host's 2.1.337, and all of
   them stayed cloaked. Another minor (2.2.x) is still unmeasured and stays cloaked. Forwarding
   a confirmed client's own User-Agent still needs the exact version.
   7.2.158-pool.56 (2026-12-08) stops comparing native Claude Code with the installed version at
   all, since Claude Code updates several times a week. A request is native when its User-Agent
   is a well-formed `claude-cli/x.y.z (external, <entrypoint>)` with every other native signal,
   Haiku helpers included. Without device-profile stabilization (the pool's setting), Anthropic
   now sees the User-Agent, `X-Stainless-Package-Version` and `X-Stainless-Runtime-Version` the
   client sent, which match the `cc_version` its billing header signs. Before, the proxy sent
   the installed version's User-Agent with the SDK and Node versions compiled for 2.1.280, or
   the whole baseline profile when the versions differed. A malformed value still falls back to the
   baseline. The installed version now only shapes cloaked requests.
   7.2.158-pool.57 (2026-12-10) sends a tool output that arrives after the conversation moved
   on to Claude as text. A message that lands while a parallel tool batch runs leaves Codex's
   history with the calls, then other turns, then the outputs; Anthropic accepts a
   `tool_result` only in the message right after its `tool_use`, so a Codex thread switched to
   Claude was refused with 400 on that turn and every later one. Such a result now becomes text
   naming its call where it arrived, and the call is answered with an error result that says
   its output came later.
   7.2.158-pool.58 (2026-12-10, rolled back after a minute) kept a Codex developer message
   that arrives mid-thread (a `<command_sessions>` update whenever a background command starts
   or exits) where it arrived, as a `role=system` turn, instead of moving it into the top-level
   system, which cloaking places after the first user turn. Moved there, each new one shifted
   every later message, so a thread running background commands on Opus rewrote its prompt
   cache from that point on almost every request. Anthropic takes a system turn only right
   before an assistant message or at the end, so pool.58's turns followed by a user message got
   400s. 7.2.158-pool.59 (2026-12-10) puts each such turn right before the next assistant
   message, or last; leading developer messages, non-text ones, and models that reject a
   mid-conversation system turn keep the top-level placement.
   7.2.158-pool.61 (2026-12-21) routes Codex's Persistent mode. Codex 0.151.0 and later keep the
   mode as the effort `persistent` in their own settings and send `reasoning.effort` `"disabled"`.
   The proxy admitted only the ordinary efforts a model's live template lists, so it refused such
   a request itself with 400 (`level "disabled" not supported`), and its Codex catalog removed
   `persistent`, which hid the mode from clients reading it. A model whose template offers
   `persistent` (gpt-6.3-astra on 2026-12-21) now also admits `"disabled"`, after its ordinary
   efforts, so a `none` request still falls back to the lowest of those. The catalog keeps
   `persistent` for clients from 0.151.0 on; an older one would send `"persistent"` itself. The
   request log and the ledger record these turns at effort `disabled`, and quota fallback never
   moves one to Claude, since no Claude model admits that effort.
   7.2.158-pool.62 (2026-12-23) shrinks an image with a side over 3000 px to fit when translating
   a Responses request to Claude, compaction's summary requests included. Anthropic refuses such
   an image once a request holds more than 20 images, counting earlier turns' and those in tool
   results, so a Codex thread that had read a few full-page screenshots got 400 on every later
   turn. The limit applies whatever the number of images, so the 21st does not change earlier
   ones and lose the prompt cache; Claude downsizes images to at most 2576 px itself. Shrunk
   images are kept in a 64 MB cache, since Codex resends the history every turn. An image that
   cannot be read is sent as it is. Claude's own clients are not affected.
   7.2.158-pool.63 (2026-12-25) lets Claude models in Codex load MCP and app tools on demand, as
   GPT models do. Codex defers those tools only for a model whose catalog entry has
   `supports_search_tool`, which the proxy's Codex catalog now sets when every provider of the
   model is Claude. Codex then declares a client-run `tool_search`; the proxy gives Claude a tool
   of that name, returns a call to it as `tool_search_call`, and sends the tools a
   `tool_search_output` found as deferred tools with `tool_reference` blocks in the result.
   Anthropic adds text to the tools section once any tool is deferred, so a request that declares
   the search always carries one deferred placeholder (`tool_search_placeholder`) that nothing
   refers to; without it the first search lost the whole prompt cache. A tool result whose call
   is no longer in the history is sent as text. Quota fallback accepts requests with a
   client-run search. Tools found before a compaction have to be searched for again.
   7.2.158-pool.64 (2026-12-26) also fits an image that is over Anthropic's 10 MB (base64) but within
   3000 px, as a dense PNG sheet can be: pool.62 passed it on, and every later turn of the Codex
   thread got 400, compaction included. It is re-encoded at its size, as JPEG on white when PNG
   stays too large. An image that cannot be fitted is replaced by a note to the model.
   Since 2026-12-29 a thread whose images are together too large for one request goes on. The Rust
   proxy had refused every body over 100 MiB with 413, compaction's too, so such a thread was stuck
   (the Go proxy had no limit). It now takes 512 MiB, as OpenAI does. For Claude, which refuses more
   than 128 MB, the oldest images of a Codex thread are replaced by notes, in steps of 40 MiB so that
   most turns keep the prompt cache.
   Since the same day `codex.optimize-multi-agent-v2` in `proxy.yaml`, which keeps what Codex agents
   write to each other readable for Claude, applies to every request with Codex's
   `x-codex-turn-metadata` header. It had gone by the names of three clients, as in Go, but Codex takes
   the name of the app that started it: a GPT thread under a server started from a phone, or in
   `codex exec`, could not start a Claude subagent (`translation_failed`, "an encrypted agent message is
   not translated").
2. `Build-Pool-Proxy.ps1 -Version <v>` runs the `pool-proxy` test gate and release build.
3. `Deploy-Pool-Proxy.ps1 -Root <install> -Live -Version <v>` builds and installs the pool
   binaries without changing the running proxy. Add `-Cutover -CanarySha256 <hash>` only after the
   canary to select `pool-rs/<v>/pool-proxy.exe` and restart safely. `-Rollback` returns to the
   recorded proxy before it.

### The tailnet view

`shadow/src/tailnet.rs` is tailnet-dashboard-proxy.mjs without a proxy. Agent Pools runs a
proxy on 127.0.0.1:8327 behind `tailscale serve` that rewrites `Host` and `Origin`, forwards
the dashboard's reads, and forwards `login`, `callback` and `refresh` only from the tailnet
page's origin and the owner's `Tailscale-User-Login`. Here `SHADOW_TAILNET_ORIGIN`
(`https://<machine>.<tailnet>.ts.net:8443`) and `SHADOW_TAILNET_OWNER` make the app answer the
tailnet name itself (`Policy::host`, `Policy::allow_origin`), and every write the dashboard
makes (the refresh and sign-in forms, and `/api/refresh`, `/api/login`, `/api/callback`) takes a
`Caller<Owner>`: anyone on this PC, and from the tailnet only the owner's login (403 "Owner
tailnet identity required" otherwise). A request carrying a Tailscale identity when no tailnet is
set is refused a write. `tailscale serve` would point at the app's port instead of 8327; that
change is part of cutover and was not made. Differences: every read the pages use is served on
the tailnet (their live updates, assets and the JSON reads), where the proxy forwards a fixed
list; a refused write is Corten's error page (JSON for a JSON client), where the proxy answers
JSON. `the_tailnet_reads_and_only_its_owner_writes` holds the rules through the router; an
`Owner` that is always local fails it.

Not ported from pool-service.mjs, and why:

1. Starting, adopting and restarting the proxy child (`child`, `adopt`, `planTakeover`) and
   `processes` on `/api/status`: the copy's proxy is the in-process stand-in. Live mode has
   them (below).

Measured on 2026-10-27: a POST at 13:11:12.40Z started a cycle at 13:11:12.58Z; cycles saved the
copy's pool state and forecast, and appended usage samples only for windows whose use changed.

Ledger rows are held to Agent Pools' own functions over 230 queue records, 18 configs and 7 user
agents (`golden/outputs/ledger/cases.json`, `cargo test -p pool-core --test ledger_rows`); the drain
to usage-ledger.test.mjs's three drain tests (`writer::ledger::tests`). A drain's write error
text is Rust's, not Node's.

### The public gateway

`gateway/` (`pools-gateway`; `run-copy` serves it in front of the stand-in) is public-gateway.mjs on Corten (`ae83e0cf`, with
[corten#162 Upgrade and Relay](https://github.com/todd-skelton/corten/pull/162)). Inference routes
take a machine key and relay the pool's answer as it streams, sent with the pool's key. The
dashboard routes take a session cookie signed as Agent Pools signs it (the same secret keeps
today's cookies valid; a test holds the token to Agent Pools' bytes). Since the dashboard became
several pages, they are all the gateway's dashboard routes, so a remote machine signed in at
`https://<hostname>/login` with its machine key uses the whole dashboard: the four tabs and the
sign-in steps (a page goes to `/login` without a session), their live updates (`/live`), the
stylesheets the gateway does not have itself (`/assets/..`, `/corten/..`, a 404 without a
session), and the dashboard's forms (`/refresh`, `/signin`, `/signin/finish`, `/signin/cancel`):
a form body, from the public origin, sent on to the service from its own origin, so a signed-in
machine can refresh and connect accounts as this PC can. A redirect the service answers goes to
the browser as it is. A machine key alone reads the JSON behind it, at `/v1/agent-pools/dashboard/{name}`. The summary and parity pages and the service's JSON writes stay closed.
Everything else is closed.
An event stream ends with its client, also while it is quiet. At shutdown a stream in progress has
20 seconds to finish (`SHUTDOWN_GRACE`), then is closed.
`cargo test -p pools-gateway` runs Agent Pools' 12 gateway tests over real sockets, plus five of
the port's own and three for the dashboard's pages, files and forms: the session token, a client that leaves a stream, busy or quiet (the upstream request ends
with it), one that holds Corten's own failures under `/v1` to the gateway's shape, and one that holds a
relayed page to its own CSP.

Where it differs, by design or because of Corten:

1. Who is asking is Corten's `ClientIp` (the nearest `X-Forwarded-For` address behind the
   tunnel on loopback), where Agent Pools reads `CF-Connecting-IP`. cloudflared sets both.
2. A name that is not the gateway's gets Corten's 421 before routing (Agent Pools: 404).
   `localhost` and IP addresses, which Corten answers, get the 404.
3. Failures Corten answers itself under `/v1` (unknown URL, wrong method, cross-site write) are
   written in the gateway's Anthropic-style shape by `Api::errors`
   ([corten#171](https://github.com/todd-skelton/corten/pull/171), for
   [corten#163 An API cannot shape the failures Corten answers itself](https://github.com/todd-skelton/corten/issues/163)),
   with Corten's statuses: a wrong method is 405 where Agent Pools answers 404. Outside `/v1` they
   are the pages' (the HTML error page).
4. The machine key is Corten's `Caller<Machine>` (`caller = Machine` on the `/v1` routes, so a
   route without it does not compile), with Agent Pools' words on its refusals
   (`Refused::message`, `Refused::too_many`;
   [corten#177 A Caller refusal cannot say why](https://github.com/todd-skelton/corten/issues/177)):
   401 `Invalid API key`, and 429 `Too many failed attempts; try again later` before the key is
   looked at. Two differences: the 429 also sends `Retry-After` (seconds until the address's
   15-minute window ends), and a malformed `/v1/models/{id}` is a 404 only once the key is good
   (Agent Pools answers it before the key).
5. A relayed page keeps its own Content-Security-Policy
   ([corten#172](https://github.com/todd-skelton/corten/pull/172), for
   [corten#164 A Relay loses the upstream's Content-Security-Policy](https://github.com/todd-skelton/corten/issues/164)).
   With `AP_GATEWAY_LIVE=http://127.0.0.1:8318`, a test signs in to the gateway and reads the live
   service's own dashboard through it (GETs only): the page's 102,700 bytes and its own policy
   arrive unchanged, and `/api/status` lists 7 accounts (measured 2026-10-27). Not loaded in a
   browser: the gateway answers only its public hostname.

### Signed-in Claude Code

`gateway/src/claude_split/` and `shadow/src/claude_client/` provide native Claude Code
inference/control splitting. This is an Agent Pools feature in `pools-rs.exe`, not a Node
service or a custom Claude build. Local Code keeps its normal first-party login for sessions,
policy and Remote Control; only Messages, token counting and model discovery use the pool.
The pool still owns account selection, session affinity and quota failover. The splitter never
replays a turn or falls back to inference on the control account.

The authenticated proxy binds IPv4 loopback (default 8326). Corten serves the CONNECT surface
and the decrypted HTTP API, with rustls between them.
Only `api.anthropic.com:443` is TLS-intercepted. Every other `host:port` is tunneled blind,
because a session's own tools (git, gh, doctl, MCP servers) inherit the same `HTTPS_PROXY`;
the local proxy credential is still required for every CONNECT. A private profile CA
is trusted through Claude's settings only, never the OS certificate store. The native runtime
renews the 30-day leaf hourly when fewer than seven days remain, retaining the CA and key.
An expiring five-year CA requires explicit replacement and client restart, not silent rotation.

On a Windows **client** (the pool host or a remote workstation), build the normal binaries and
install the signed-in Code connection instead of Desktop gateway mode:

```powershell
cargo build --release -p pools-shadow --bins
.\remote-client\Connect-AgentPools.ps1 -SignedInCode `
  -Exe .\target\release\pools-rs.exe -Url 'https://pool.example.com'
claude auth login --claudeai  # only when the default CLI profile needs a first-party login
claude
```

A machine that cannot build (no admin for the MSVC tools) or should not get files copied to it
installs from a clone of this repo instead. `.github/workflows/client-release.yml` publishes
`pools-rs.exe` and its SHA-256 as the latest `client-<sha>` release on every push to `main`
that touches the Rust crates. `remote-client/Bootstrap-SignedInCode.ps1` downloads the release the
pool approved ([Client updates](#client-updates)), or the latest when it approved none,
checks the hash, runs the installer above, then `Register-ClaudeModels.ps1`. On a machine
already in Desktop gateway mode it takes the pool URL and machine key from the `Agent Pools`
gateway entry, so it runs unattended (the key is never printed):

```powershell
git clone https://github.com/todd-skelton/agent-pools
pwsh -NoProfile -ExecutionPolicy Bypass -File .\agent-pools\remote-client\Bootstrap-SignedInCode.ps1
```

[Client updates](#client-updates) covers upgrades. It needs no admin rights; signing in to Claude.ai, switching
Desktop out of gateway mode and Remote Control consent stay with the user.

The splitter does not need Claude Code or Codex: install it on every Windows machine of the pool, and an app
added later finds it. On a machine that reaches the pool over the tailnet instead, create its key first with
`remote-client/Connect-Machine.ps1 -Action Init` ([remote-client/CONNECT.md](remote-client/CONNECT.md));
the bootstrap then takes the pool URL and key from `~/.agent-pools` and runs unattended.

On **Linux** (x86-64, with a systemd user session), `remote-client/connect-client.sh install` does the same
from a key made with `connect-machine.sh init --store file`. It gets the release the pool approved from the
pool itself and checks its signature with the public key in the clone. `agent-pools-client.service`, a user
unit, runs the client; restarting it leaves the managed Claude servers running. The key stays in
`~/.agent-pools/machine-key`, protected by its file permissions only. `connect-client.sh uninstall` gives
Claude's settings back and removes the unit. Notifications and Claude Desktop's picker are Windows only.

Provisioning uses PowerShell 7.2+, Windows DPAPI and Task Scheduler. After provisioning, the
task starts the native executable directly, without Node or a PowerShell watchdog. Each client
gets its own registered pool machine key, protected client directory, local proxy credential
and CA. Keys are prompted securely, DPAPI-encrypted for that user/machine, and never put in task
arguments or passed to Claude. The existing first-party Claude login is not copied or replaced.
Do not transfer a configured directory between machines. The default client directory is
`$HOME/.agent-pools/claude-split`; `-ClientRoot` selects another. Claude uses its existing
`CLAUDE_CONFIG_DIR`, or `$HOME/.claude`; preferences, permission rules and histories are retained.
Project/environment/CLI overrides keep their normal precedence. This configures local **Code**,
not Desktop Chat/Cowork or cloud Code environments. The phone needs the same first-party
control login, not a proxy or pool key.

If Desktop already has an applied gateway entry from the older installer, switch Desktop to
`Sign in with Claude.ai` and select local Code after quitting/reopening it. Gateway-library
entries are not silently removed, and the installer does not bypass first-party sign-in or
Remote Control consent. Enable Remote Control in Claude when desired (and its startup option
for subsequent plain `claude` launches). A working CLI proxy check alone is not proof that a
Desktop window has left gateway mode.

The same feature can run **inside the pool service**, with no separate task/process. First
stage its private client files with `Connect-ClaudeCode.ps1 -StageOnly -ClientRoot <pool>/state/claude-split`
(also pass `-Exe` and `-Url`; a host may use its loopback pool origin). Then explicitly enable
`"claudeCode": { "enabled": true, "clientRoot": "state/claude-split" }` in `state/install.json`.
The existing `serve-service` supervises it as a Corten task, retrying failures after 15 seconds.
The feature is disabled unless explicitly enabled. Its client directory still needs its own
`splitter.json`, `pool-key.dpapi`, local key and certificates; it never reuses control-account
credentials or silently reads shared pool secrets. Restart/configuration and Claude settings
cutover are operator actions. Do not run embedded and standalone listeners on the same port.

To migrate the earlier Node prototype, use `Connect-ClaudeCode.ps1 -Exe <pools-rs.exe>
-ClientRoot <existing-profile> -MigrateNode`. Its encrypted `pool-key.clixml` is imported locally
into native DPAPI storage, and its existing RSA CA, local proxy key and port are reused. This
explicit switch stops only the prototype's matching watchdog/authenticated instance, validates
the native listener and pool model discovery, then applies Claude settings. Backups and task
definitions are kept under the protected client directory; failed cutover restores backed-up
settings/tasks. No unrelated process or port owner is killed. Live migration, reboot and
Desktop/mobile acceptance must be checked separately from offline tests.

`Connect-AgentPools.ps1 -SignedInCode -Uninstall` (with the same `-ClientRoot`, when custom)
restores settings managed by the installer, refusing to overwrite a later edit to those keys.
Its startup task is disabled, but the listener remains available for existing sessions. A
migrated prototype's archived task remains disabled until an operator explicitly restores it.
For diagnostics, `pools-shadow.exe check-claude-split <client-dir>` checks native identity,
authenticated CONNECT, verified TLS and pool Models, without inference. The other commands are
`init-claude-split` (private directory/certificate initialization) and `serve-claude-split`.

Unknown API routes, Files API handles, server containers/thread IDs and hosted code-execution
tools fail closed. Local tool schemas/arguments and inline image/PDF content are supported.
A file or image attached to a Remote Control message is fetched with the session's own login
(`GET /api/oauth/files/<id>/content`) and read from disk, and a file the session sends back is
uploaded the same way (`POST /api/oauth/file_upload`, at most the splitter's 32 MiB body limit);
every other Files route stays closed.
Compaction in Messages, signed context, beta headers and tool IDs pass unchanged. WebSocket
control traffic is bidirectional; cancellation closes the pool stream. SSE errors/truncation
are recorded as incomplete, not successful responses. Logs contain metadata, never prompts,
credentials, session URLs or query strings. Image-generation endpoints and other unclassified APIs on
`api.anthropic.com` stay closed: blind tunnels never reach the decrypted router.

### Hard-quota fallback

While every account for a model is out of quota, the proxy can send a Messages or Responses
request (including Responses compaction, not token counting) to the other provider's model of
the same tier, so that the session is not blocked.
This is off by default. It applies to inference sent through Agent Pools, not to hosted
desktop chats that bypass it. The client keeps its requested model selection.

Enable same-tier fallback in the proxy YAML for each authenticated ingress key allowed
to send conversations to the other provider:

```yaml
quota-fallback:
  model-registry: /path/to/install/state/model-registry.json
  tier-scopes:
    "<caller-scope>": true
```

The pairs work in both directions: **Fable / Astra**, **Opus / Sol**, **Sonnet / Terra**,
and **Haiku / Luna**. Each side resolves through its family's current registry entry.
While there is no current Terra, Sonnet goes to Sol. An effort the other model is not admitted
for becomes the nearest one that is, rather less than more, and an older model goes where its
family goes. A promoted successor in the same family needs no configuration change.

Use the actual proxy key's caller scope (lowercase hex SHA-256 of
`cli-proxy-api:caller-scope:v1`, one NUL byte, then the key), **not** the API key in this
mapping. An ingress relay that replaces clients' keys with one shared key opts in **all**
clients of that relay: do not enable that scope for callers with different data-sharing
requirements. Do not change a client's sign-in.
The local Claude splitter can use a dedicated key in its DPAPI store. Opt in that ingress key
instead of the general API or public gateway key. To retain earlier portable checkpoints, alias the new caller scope to the old effective
checkpoint scope; tier opt-in itself uses the unaliased ingress scope.
Remove the scope to disable tier fallback. The proxy refuses to start with the older exact-ID
mappings under `scopes`.

The decision uses the accounts' own refusals, not a forecast or the pool's measurements: a
request moves when none of the enabled accounts for its model can take it and at least one of
them is at a quota limit, of the whole account or of that model. A limit that ends within a minute
is waited for instead. Every request asks for its own model first, so a session returns to it as
soon as one account recovers. If the other provider cannot answer either, the client gets the
quota error of its own model, with the reason. When Codex compacts with a model it is about to
leave, that request does not move.

No partial reply or issued tool call is replayed. A continued Claude message thread that has to
move is answered with `thread_not_found`, which makes Claude Code send the whole conversation.
Provider-owned resources and unsupported tools cannot be handed off. Reasoning of one provider is
left out for the other. For an
existing Claude Messages conversation falling back to Codex, the proxy builds a temporary
visible-history copy. It omits assistant thinking and signatures, keeps visible text and
completed direct client tool calls/results in order, and renders deferred tool references inside those
results as names, not callable capabilities. On resumed Claude Code turns it applies
system-message tool additions/removals to the request's client-tool definitions,
without fetching missing definitions. Expired one-turn reminders are omitted; current
reminders stay at their original position. A declaration of Claude's optional hosted
advisor is omitted on Sol when unused, and the routing note says it is unavailable.
Required advisor calls and provider-owned advisor results are not transferable, and
unknown provider-owned blocks still stop the handoff. The proxy never edits the original
thread, repeats a tool execution, or uses a generated summary for this conversion. A checkpoint
still requires the normal portable-compaction configuration and caller scope. Proxy logs
record the requested and routed model; routed HTTP responses carry
`X-Agent-Pools-Effective-Model` at the proxy. On Claude-to-Codex handoff the Messages
response retains the original selection in its `model` field (including streaming
`message_start`), so Claude Desktop does not adopt an unsupported picker ID. The
effective-model header and usage ledger, not the picker, identify the serving model.
On a hard-quota handoff the outgoing system/developer instructions also name the selected
model, the model serving this turn, and the pool whose quota was exhausted. The proxy
generates this note per request, including resumed turns; it is not a persistent instruction
and is not added on ordinary turns after recovery. It contains no account details.
The note is identical for the same route: no timestamps, turn IDs, or quota counters.
It does not rotate prompt-cache keys or replace explicit Claude cache breakpoints.
Cache reuse is provider-local; a handoff or compaction can still start cold.
On Claude, a portable compaction continues the thread's own request (same instructions,
tools, settings and history) with one closing request for the summary, so it reads the
prefix the previous Claude turn cached. If Claude rejects that request, overflows the
context window, calls a tool or returns no usable summary, the proxy summarizes a quoted
transcript without tools instead. A thread that just moved to Claude has no Claude cache
yet, so its first compaction writes the history once either way. GPT compaction is unchanged.

### When a model declines

A model's safeguards can decline a request, also a harmless one about bugs or security. Codex then
ends the turn with an error and marks the thread's goal `blocked`. Three things keep it going, each
for what the one before leaves:

1. **Claude's own fallback.** The proxy sends Codex's requests to Fable 5, Opus 5 and Sonnet 5.5 or
   later with `fallbacks: "default"` (beta `server-side-fallback-2026-07-01`), so that Anthropic
   answers a declined request with the model it recommends for the category, in the same stream.
2. **The other provider, once** (`pool-proxy/src/service/refusal.rs`). Opus and Astra stand in for
   each other; other families go where quota fallback sends them. Claude's categories `cyber`,
   `cryptanalysis`, `bio` and `frontier_llm`, and a refusal without a category, move, and so do
   OpenAI's `cyber_policy` and `bio_policy`. The session stays with the other model for six hours,
   since the history that was declined goes along with every request, or until the proxy restarts.
   The second refusal is final. A refusal in the middle of an answer ends that response with
   `end_turn: false`, after which Codex asks again in the same turn; a tool call it cut off is
   dropped. Only callers in `quota-fallback.tier-scopes` move, and only Codex sessions.
3. **One restart** (`shadow/src/claude_client/bridge/refused.rs`), by the client's splitter, of a
   thread that stopped nevertheless: it sets a goal that the refusal blocked going again and queues a
   message that tells the agent to leave the declined step for the user and do the rest. Once per
   thread in six hours; if it stops again, the user gets a notification. `"codexRefusals": false` in
   `splitter.json` turns it off. Each case is a `codex-refusal` line in `splitter-events.jsonl`.

Never retried, moved or restarted: OpenAI's `misalignment_policy_violation`, and Claude's
`reasoning_extraction`, `general_harms` and any category not named above. They wait for the user.

The user sees each change of model as a message that begins with `[Agent Pools]`. Claude is not sent
these back. A ledger row has the category of a refusal in `ref`, and in `by` the Claude model that
answered instead within the same request; a request that moved to the other provider has a row of its
own there.

Claude Code falls back by itself, but only to a model on `availableModels`, and may ask first. So the
client puts the fallbacks of the shown models on that list, and sets `switchModelsOnFlag` to `true`
where the user has not set it.

### Mixed-provider Claude sessions

The existing pool translates Claude Messages to the selected provider. OpenAI inference still
runs inside Claude Code's tool/permission runtime; selecting OpenAI does not launch Codex.
The same signed-in Claude control identity owns the remote session regardless of the inference
account chosen by the pool. This feature does not change provider account rotation or quotas.

An opt-in native command installs provider/model/effort picker entries and named subagents:

```powershell
pools-shadow claude-models preview <client-dir> <Claude-config-dir>
pools-shadow claude-models configure <client-dir> <Claude-config-dir>
pools-shadow claude-models disable <client-dir> <Claude-config-dir>
```

Alternatively use `remote-client/Register-ClaudeModels.ps1 -Exe <pools-rs.exe>` with optional
`-ClientRoot`, `-ClaudeProfile`, and `-Action preview|disable`. No PowerShell runs afterward.
The pool gateway must expose authenticated `GET /v1/agent-pools/models`; old gateways return
an error before settings are changed. The catalog is read from `poolOrigin`, or from
`splitter.json`'s `catalogOrigin` when inference goes to the proxy and the gateway is served
elsewhere (for example `https://<host>.<tailnet>.ts.net:8330`, served with
`tailscale serve --bg --https=8330 http://127.0.0.1:8330` and the tailnet name listed in
`install.json`'s `publicGateway.machineHosts`, which serve the `/v1` machine API only). On a
machine host the catalog also accepts the pool proxy's own key (the splitter's DPAPI key):
the gateway checks it against the proxy's `/v1/models` and serves only the catalog for it, so
a client that already reaches inference over the tailnet needs no machine registration, and
public hosts still require a registered machine key. An optional final native argument, or helper `-Catalog`,
accepts a local sanitized catalog or model registry for offline provisioning. Never transfer
the private registry, account files, configured client directory or DPAPI key between machines.

The catalog projects only current model IDs, providers and supported/admitted effort levels.
Historical and not-yet-promoted versions never become picker choices or subagents, even when
there are still recent probes for them. Only admitted Claude-compatible model/effort pairs
become choices. Desktop gateway setup (`Connect-AgentPools.ps1`) takes its model list from
the same catalog; rerun it when the pool promotes a new version. A picker entry such as
`OpenAI / gpt-example / high` selects both model and effort. Its local
`pool--gpt-example--high` ID is resolved by the splitter before any upstream call, overriding
the host's effort default for that explicit choice. The lists only decide what is offered: a
selection whose model or effort is no longer listed (a superseded version, a hidden family) is
sent on by its plain ID, and the pool answers for it. Only a malformed selection, or an effort a
listed model does not support, is refused locally. No `behavesAs` capability impersonation is used. Raw provider model IDs also work,
with the effort requested by Claude. The native client must be restarted after configuration;
new sessions then load the picker and user agents. Existing sessions may cache their picker.
A running `serve-claude-split` re-runs it on its own, a minute after start and hourly at :25,
whenever the pool's current models change, for a profile configure already manages. The same
fetch keeps a Codex model catalog current when `splitter.json` names one in `codexCatalog`
(an absolute path, the file Codex's `model_catalog_json` points at; see below). The cached catalog is not a live admission
or capacity guarantee; provider errors never trigger fallback to the control account.

Generated agents are named by family without a version, `pool-<family>-<effort>` (for example
`pool-astra-high` for `gpt-6.3-astra`, `pool-opus-high` for `claude-opus-5-5`), and pin the
real model ID and effort in frontmatter. A promotion rewrites the same file, so prompts and
skills that name an agent survive version bumps. A model ID without a version, or two current
models that would share a family name, keep the full ID. An existing agent file byte-identical
to the generated one is taken over; any other existing file stops provisioning untouched. Ask the parent to use those named agents without model/effort overrides to
mix providers within one session. They inherit normal tool permissions. Each pooled request
gets current provider/model/requested-effort identity in an appended system block; conversation
messages, signed thinking and tool IDs are preserved. A provider default is reported as such,
not guessed. Logging records that requested identity, never account selection or prompt text.

Provisioning preserves login, workspace trust, permissions, default model/effort and unrelated
settings/agents. It keeps a protected backup and ownership manifest, refuses edited/colliding
managed files, and rolls back on write failure. Disable restores the previous picker and
removes only unchanged generated files. It does not stop the native listener automatically.

Remote Control model controls use the same running Claude runtime, but mobile UI availability
of custom picker entries is a separate acceptance check. On a phone, create a session on a
registered local project, select an explicit pooled choice, ask its identity, switch providers,
and ask for a previously supplied marker. Then request two differently named provider agents.
Cloud-created Code environments do not use this machine's splitter. Native CLI/SDK success
alone does not establish first-party mobile picker support.

Offline checks: `cargo test --workspace` (and `--manifest-path pool-proxy/Cargo.toml`), `ops/tests/ClaudeSplitConfig.Tests.ps1`, and
`remote-client/Test-ClaudeCode.ps1 -Exe <built-pools-rs.exe>`. The Windows lifecycle test uses
only a fake loopback pool, temporary profiles and a uniquely named fixture task. It verifies
legacy RSA trust retention, DPAPI migration, native TLS/model checks, duplicate-instance
refusal, authenticated shutdown, stable restart, task installation/upgrade/disable and rollback
of Claude-only settings. It does not alter the installed pool or real Claude configuration.
`remote-client/Test-ClaudeModels.ps1 -Exe <built-pools-rs.exe>` also verifies authenticated
catalog fetch/redirect refusal, preview, idempotent model provisioning and ownership-aware
disable against temporary profiles and a fake loopback catalog, with no real pool credential.

#### The desktop Code picker

The signed-in desktop app takes its Code model list from claude.ai, not from Claude Code
settings, so the picker entries above do not appear there. The splitter can run an optional
second loopback listener that adds them. It is off unless `splitter.json` has
`"desktopPicker": {"port": 8327}` (optionally `"surfaces"`, default `["code", "ccd"]`), and
the desktop app uses it only when started with `--proxy-pac-url=http://127.0.0.1:<port>/proxy.pac`.

```powershell
.\remote-client\Set-ClaudeDesktopPicker.ps1 -Exe <pools-rs.exe> -Enable   # then restart the splitter
.\remote-client\Set-ClaudeDesktopPicker.ps1 -Launch                       # after quitting Claude Desktop
```

The PAC script sends only claude.ai to the listener; everything else connects directly. The
listener accepts CONNECT for claude.ai:443 only and terminates TLS with a leaf from its own CA in
`desktop-picker-certs`, name-constrained to claude.ai, so trusting it vouches for no other host.
`-Enable` trusts that CA for the current user. Requests and responses pass through unchanged,
with the browser's own cookies, except that JSON carrying `model_selector_config` gains one row
per current OpenAI model in the client's `model-catalog.json` on the Code surfaces. Each row is
a copy of a current Claude row with the raw model ID (`gpt-example`), a display name, and
Claude's effort options narrowed to the model's admitted efforts, so the desktop's own Effort
control chooses the effort. Events in `splitter-events.jsonl` (`desktop-picker-*`) record the
rewrite and claude.ai's answer to saving a selection, never cookies or bodies.

Limits: claude.ai refuses to save a pool model as the remembered selection, so new sessions
start on the account default. The phone's picker does not list the rows, though a session
started on one keeps its model under Remote Control. Cloud sessions never reach the splitter.
The rewrite depends on claude.ai's internal response shape; when that changes the rows
disappear and Claude models keep working. If the listener is down, the desktop connects
directly and sets the proxy aside for about five minutes. Restart the splitter after the catalog
changes. `-Disable` removes the setting, the CA's trust and its files.


### Codex model catalog

Codex's picker lists the models in the file `model_catalog_json` names. `codex-models` keeps that
file on the pool's current models without rewriting it by hand:

```powershell
pools-shadow codex-models preview <models-catalog.json> <pool-catalog-or-registry.json>
pools-shadow codex-models sync <models-catalog.json> <pool-catalog-or-registry.json>
```

For each current model with an admitted effort whose family the file already lists, the listed
predecessor's entry is copied under the new ID (its display name's version changed, every other
field kept) and inserted in its place, and the predecessor is hidden, so threads pinned to it
keep their metadata. A family the file never listed is a new model, not a version bump, and is
left to the file's owner. The file is written only when something changed, through a temporary
file, with the previous copy kept as `<file>.bak` and its line endings preserved. On a pool host,
run `sync` against `state/model-registry.json` after the hourly refresh (for example from cron
at :20); on a client, set `splitter.json` `codexCatalog` and the splitter's hourly catalog
refresh runs it. Codex reads the file at startup, so restart it to see a new entry.

`sync` never adds an effort, so a file offers only the efforts its owner listed. Codex's
Persistent mode needs `persistent` in the model's `supported_reasoning_levels` and, for its
24-hour deadline, `model_messages.persistent_turn_budget`; the pool's own list
(`GET /v1/models?client_version=`) carries both for a model that offers the mode.

### Auto-compact windows

Pooled sessions compact on one policy per provider, whichever client runs them. The defaults
follow the providers: 272,000 tokens for OpenAI models (Codex's context window for most of them)
and 400,000 for Claude models (Claude Code's own default on current 1M-context models since
v2.1.334). Override them on the pool host in `state/install.json`, read on every request:

```json
"autoCompactWindows": { "openai": 272000, "anthropic": 400000 }
```

A value under 100,000 or over 10,000,000 keeps its default. Update these when a provider changes
its own; nothing else needs to change.

1. Codex: the gateway's `GET /v1/models?client_version=` (Codex's model list) sets
   `auto_compact_token_limit` on each model the pool's list leaves without one, `claude-*` from
   `anthropic` and `gpt-*` and `codex-*` from `openai`. Codex compacts at the smaller of that and
   90% of the model's context window, so a 272K GPT model still compacts at 244,800, a 500K one
   at 272,000, and a 1M Claude model at 400,000. A `model_catalog_json` file or a
   `model_auto_compact_token_limit` in `config.toml` replaces the pool's list or limit. The
   proxy's own port (8317) does not add the limits; machines reach them through the gateway.
2. Claude Code: `GET /v1/agent-pools/models?autoCompact=1` gives each model its window
   (without the query the catalog is unchanged, so older clients still read it).
   `claude-models configure` and the splitter's hourly refresh write it into each generated
   agent's frontmatter (`autoCompactWindow`) and, for OpenAI choices, into `settings.json`
   `modelSettings["pool--<model>--<effort>"].autoCompactWindow` and the plain
   `modelSettings["<model>"]` (for `--model gpt-…` and `/model gpt-…`); Claude Code otherwise
   assumes 1M, or the profile's own `autoCompactWindow`, for a model id it does not know.
   Claude choices keep Claude Code's own default, because
   Claude Code reads a `pool--claude-…` entry as that Claude model's own and it would also change
   the model used directly. A window the user changes with `/autocompact` is theirs from then on,
   and disable removes only the windows provisioning wrote. A gateway without the field leaves
   the client on the defaults above.

### Visible models

The pool host can limit which models clients offer with `state/install.json`
`"visibleModelFamilies": ["gpt-astra", "claude-opus", "claude-fable"]`. A family is a model id
without its version (`gpt-6.3-astra` is `gpt-astra`, `claude-opus-5-6` is `claude-opus`), and
only the pool's current version of each listed family is shown, so a promoted version replaces
its predecessor without a settings change. The setting is read on every request. Without it,
or when it would hide every model, everything is shown as before.

Hidden models are kept out of lists only. Nothing refuses them: requests that name one by id
(image generation, Codex's auto-review, the splitter's GPT classifier, a pinned thread) are
served as before.

1. Codex: the gateway's model list marks every other entry `"visibility": "hide"` (older
   versions, image and review models included) and lists the shown current models, so the
   picker and subagent list show only those. A `codexCatalog` file kept by the splitter gets the
   same visibility on its hourly refresh.
2. Claude Code: `GET /v1/agent-pools/models?visibility=1` marks hidden models (`"hidden": true`;
   without the query the catalog is unchanged). `claude-models configure` and the splitter's
   refresh then write picker entries and agents for the shown models only, and set
   `availableModels` to the shown ids, the models Claude Code falls back to from them after a refusal
   and their picker entries, which also limits Claude Code's built-in lineup. The user's previous list is kept and comes back on disable or when the pool
   drops the setting; a list the user edits after it was applied is theirs from then on.

### Client updates

Client updates need nobody: a push to `main` that passes the tests becomes a signed release, the pool
host approves it within about 10 minutes, and each machine installs the approved build within about 15
minutes of being online, also while Claude sessions work. By hand:

| Step | Where | Command |
|---|---|---|
| Mirror a release to try it | pool host | `pools-rs client-release fetch <root> latest --live` |
| Try it on one machine | that machine | `update.cmd --version client-<sha>` |
| Offer it to every machine | pool host | `pools-rs client-release approve <root> client-<sha> --live` |
| Install the approved build now | a machine | `update.cmd` (`--check` only reports) |
| Roll back every machine | pool host | `approve` the older release; it stays until a newer one is out |
| Approve by hand only | pool host | `sudo systemctl disable --now agent-pools-client-release.timer` |
| Install by hand only | a machine | `"autoUpdate": false` in `splitter.json`, then restart the splitter |

On a Linux pool host, `pools-rs` is `<root>/pool-rs/current/pools-rs`, and these commands need
`AGENT_POOLS_ROOT=<root>` in the environment, as the systemd units set it; without it `--live`
is refused.

`update.cmd` is in the client directory (`~/.agent-pools/claude-split` by default); the splitter
writes it at startup and it runs `pools-rs update` for that directory. On Linux it is `update.sh`. `client-release list` shows
what is mirrored under `<root>/client-releases/`. The approved version is `clientRelease` in
`state/install.json`; the gateway reads it on every request and serves it at
`GET /v1/agent-pools/client` with a machine key.

**Trust.** The release workflow signs each release's `client-manifest.json` (version, and each
platform's file, size and SHA-256) with an Ed25519 key held only as the repository secret
`CLIENT_SIGNING_KEY`. The public half, `shadow/src/client_release/release-key.pem`, is compiled
into the client, which refuses a manifest without a valid signature and a file that does not match
it. A compromised gateway can therefore withhold an update or offer an older signed release, but
cannot supply its own build. A compromised repository or its CI can, and with automatic updates its
build reaches every machine without anyone's approval. To rotate the key, publish and
install a release signed with the old key that carries the new public key, then replace the secret.

**Installing.** `update` downloads the build into `bin/<sha256>/`, points the splitter's scheduled
task (on Linux its systemd unit) at it, restarts it, and checks that the new program is the one listening and that it
reaches the pool. If not, the task goes back to the previous build, which stays on disk. It then
reruns `claude-models configure` where that is managed, and removes older builds that no process runs.

**By itself.** On the pool host, `agent-pools-client-release.timer` runs `client-release follow` every 10
minutes: it approves GitHub's latest release unless it was mirrored before, so one that was only tried, or
rolled back, is not approved again. `install-pool-rs.sh --units` writes the timer; enable it once with
`sudo systemctl enable --now agent-pools-client-release.timer`. A Windows pool host has no such task.

The splitter looks for an approved build a minute after it starts and every 15 minutes. It downloads and
checks it, then starts `update --auto` as a process of its own. That waits up to 5 minutes for a moment
without a model request and then restarts the splitter in any case. Claude sessions reconnect by
themselves and send a request that was cut again; a download or push that a session's tool runs through
the splitter at that moment is cut. Codex does not use the splitter.

- A build that does not start gives way to the previous one, with a notification, and is tried again after
  a day or when another is approved.
- After `update.cmd --version`, that build stays until the pool approves another release than it did then.
- `splitter-events.jsonl` has each change under `client-update-check` and `client-update`.
- Builds before this feature do not update themselves: run `update.cmd` once.

The manifest lists builds by platform (`windows-x64`, `linux-x64`), so others can be added.
This does not update the pool host's own services, which still install with `deploy/`.

### Upkeep of the apps

The client also does the upkeep that would otherwise need a scheduled task on each machine. `maintenance` in
`splitter.json` sets it, read again every five minutes:

| Setting | Default | Does |
|---|---|---|
| `updateApps` | `true` | once a day, `codex update` and `claude update` for the commands installed on the machine, and removes all but the three newest Claude versions, never one in use. The desktop apps update themselves |
| `keepChatGpt` | `false` | on Windows, opens the ChatGPT app again within about five minutes of it being closed or crashing, at most three times an hour. A phone reaches Codex on Windows only while that app runs |

```json
"maintenance": { "updateApps": true, "keepChatGpt": true }
```

`pools-rs maintenance run <client-dir>` updates the apps at once, and `maintenance status` shows the last updates.
A new version or a failure is logged once as `app-update` in `splitter-events.jsonl`; a failed update is tried again
after four hours. Only the client of the user's own Claude profile does this.

### Shared instructions

The pool's owner can keep the instructions that hold on all their machines in one place: a new machine gets
them from the pool, and a change reaches every machine within about 15 minutes. They are the owner's own
words, so they live only on the pool host, in `shared-instructions.json`, never in this repository or a release.
Record the files of a directory, any of these, `AGENTS.md` always:

| File | On each machine |
|---|---|
| `AGENTS.md`, the working rules (at most 20 KiB) | a marked block at the top of Codex's `AGENTS.md`, which Claude's `CLAUDE.md` then imports |
| `codex-instructions.md` | Codex's `model_instructions_file`, unless the user has set one |
| `output-style.md` | a Claude output style, selected unless the user has chosen one |

```
pools-rs shared-instructions set <root> <directory> "<approved by>" --live
pools-rs shared-instructions check <root> --live
```

Only the machines `state/install.json` names get them, since a pool may serve other people's machines too:

```json
"instructionMachines": ["my-desktop"]
```

The names are those in `state/remote-clients.json`; `"*"` names all of them. What only one machine needs goes
below the block in its own `AGENTS.md`, and stays as it is. Each new revision keeps the one before in
`state/shared-instructions-history`. `"instructions": false` in a machine's `splitter.json` takes everything
out again; `pools-rs instructions sync <client-dir>` does a pass at once. When the pool does not answer, or
stops sharing, what is there stays.

### Alerts

The service raises an alert when an account needs a new sign-in, every account of a provider is at its
limit, a provider is down, or a reset is about to lapse. It writes each one to `logs/toasts.jsonl`,
and on a Windows pool host also shows it there. To see them on another machine, name it, as
registered in `state/remote-clients.json`, in the pool's `state/install.json`:

```json
"alertMachines": ["my-desktop"]
```

The splitter on that machine (Windows) asks `GET /v1/agent-pools/alerts?after=<time>` once a minute
with the machine's key and shows each new alert as a notification. It starts with the alerts raised
after its first answer, keeps its place in `alerts.json` in the client directory, and after a long
absence shows the newest 10. Alerts name accounts, so any other machine gets a 404 and asks again an
hour later, which is also how long a newly named machine can take to start.

### Quota news in running conversations

Agents read the pool's advice before large work ([the agents' guide](#the-agents-guide)), so one that is
hours into a run would not hear of a reset announced meanwhile. The splitter reads the dashboard's
`/api/work` every five minutes and keeps the part worth interrupting for in `quota-notice.json` in the
client directory: whether to use quota up, keep pace or save, whether use is under or over the pace, a
reset the plan uses quota up before, and a running promotion. The apps' hook, `bridge-hook.cmd`, gives
each conversation one line for each provider whose part changed since it was last told, with what to do.

| News | What it asks for |
|---|---|
| Under pace: use (with declared work it does not show yet) below 75% of the target, until it is back at 90% | more ready work in parallel, by target / use, at most 3 times |
| Over pace: use above 125% of the target, until it is back at 110% | less in parallel as running work finishes |
| A reset is ahead, or quota would be left over (`burn`) | as much ready work in parallel as can be checked |
| Quota is short (`idle`) | nothing new that can wait |
| A reset or promotion is over, or use is on pace again | go by the pace again |

- It wakes no idle conversation. It asks only for work the user already asked for, and says that the
  user's instructions come first. The skill's "How much to run in parallel" has the rules.
- A conversation hears at most one note an hour, except that a reset announced or over is told at once.
  While a provider is under pace or to be used up, it hears so again every 6 hours. It hears nothing while
  nothing is out of the ordinary. Changes of the target alone are not told, subagents are not told, and
  advice over an hour old is not told.
- Use is the forecast's average with a half-life of 12 hours, so added work shows slowly. The note says so,
  to keep conversations from adding more each time.
- The splitter writes the text itself. The pool sends modes, times and numbers.
- **Claude:** the splitter adds the hook to `~/.claude/settings.json` (`PostToolUse` and
  `UserPromptSubmit`) once, with the file from before in `backups`. Running sessions pick it up. One you
  remove stays removed, and `claude-models disable` takes it out.
- **Codex:** the hook for [messages](#messages-between-conversations) brings the news too. Without
  that hook, Codex threads only hear of it when they read the advice.
- A machine that reaches the pool by its public name reads the advice with its key, at the gateway's
  `GET /v1/agent-pools/dashboard/work`, as the dashboard there asks for a sign-in.

### Codex turns that wait for work

Claude Code starts a new turn by itself when a background command or a subagent ends. Codex 0.180.0 does
neither by default, so a thread that ends its turn early stops there. The splitter sets up the same in the
user's Codex, 30 s after it starts and again every 6 hours:

| Setting in `config.toml` | What it does |
|---|---|
| `features.wake_on_agent_messages = true` | the end of a subagent starts its parent's next turn. OpenAI marks the feature as under development. It is set only where Codex knows it and the user has not set it, and once: taken out, it stays out |
| `thread_unload_delay_secs = 14400` | a thread that no app has open stays loaded for four hours. By default Codex closes it after about a minute and ends its commands, so nothing is left to wake it. Set as the feature is |
| `approvals_reviewer = "auto_review"` | Codex's own reviewer model decides on approval requests instead of the user, also in a thread nobody watches, where they were refused. It can approve what the user would not have. The sandbox and the approval policy stay as they are. Set as the feature is, so `"user"` there keeps asking |
| a marked block in `developer_instructions` | tells the agents when they may end a turn, and to run a long command in a line with `bridge-wake`; the user's own text there stays |

`bridge-wake.sh` (`bridge-wake.cmd` on Windows), in the client directory, queues a message for the thread
whose shell it runs in (`CODEX_THREAD_ID`) with `codex queue`. The message starts the next turn, or waits
for the running one to end, and says that it is not from the user.

- **Linux:** `bridge-wake.sh after $$ '<what>'; <command>` starts a process of its own that waits for the shell
  to end in any way. It then has Codex's daemon open the thread if it is closed (`codex queue --resume`), and
  waits up to 10 minutes for a daemon that restarts. So the thread goes on after it was closed or Codex was
  updated. The command itself is lost then, and the message tells the agent to check what it did. An archived
  thread stays closed. Each wake-up is a `codex-wake-up` line in `splitter-events.jsonl`.
- **Windows:** `bridge-wake.cmd <exit code> '<what>'` runs in a `finally` after the command. The message
  names the command's exit code; the launcher itself ends with 0 or 1, so Codex shows 1 for any failure. A
  command that is killed with its shell sends nothing. Codex ran no daemon on the Windows machine where this
  was tried, so nothing there could open a closed thread.
- A restart of the computer ends the commands, subagents and wake-ups that run. A message that was queued is
  read when the thread is next opened.
- Codex's sandbox does not let the command write Codex's queue, so there it needs escalated permissions.
  The text tells agents to wait in the turn otherwise.
- Threads get the settings when they start. Restart the ChatGPT app if new ones do not have them.
- `"codexWake": false` in `splitter.json` takes them out at the next pass, and so does
  `claude-models disable`. A machine without the client (macOS) has none of them; `codex features enable
  wake_on_agent_messages` there turns on the part for subagents.

### The agents' guide

Agents learn how to use the pool from three places, so that no user has to write it down:

| What | Who sees it | Where it comes from |
|---|---|---|
| The message tool's own lines: which tool to use for which conversation, and when to load the skill | Claude always; Codex with the tool's name, cut at about 245 characters | `INSTRUCTIONS` in `shadow/src/claude_client/bridge/mcp.rs` |
| The `agent-pools` skill: models and quota, large work, messages, failures, what to leave to the user | an agent that loads it | [remote-client/skill/agent-pools](remote-client/skill/agent-pools/SKILL.md) |
| Its `capacity.md`: declaring work, forecasts, resets | a dispatcher, or an agent writing a report | the same directory |

The client carries the skill and writes it to the Claude profile it manages and to the user's
Codex (`skills/agent-pools`), when it is configured and at each start, so an update brings the new text.
`Connect-Machine` writes the same files for Codex on a machine without that client. Both put in the
dashboard's address, and leave a skill of that name alone when it lacks their marker line. On a machine
that reaches the pool by its public name, where the dashboard asks for a sign-in, the client's text names
`pool.cmd` (`pool.sh`) in the client directory instead: `pool.cmd work` prints `/api/work`, read with the
machine's key from `GET /v1/agent-pools/dashboard/{name}`. It reads `work`, `model-guide`, `summary`,
`status`, `capacity` and `value`. Declaring work stays with machines that reach the dashboard.

Current models, quotas and prices do not belong in it: it says where to read them.

### Which model for which task

`model-guide.json` in the install is the only place this is written down, so there is nothing for it to
disagree with. Agents on every machine read `GET /api/model-guide` when the choice of model is theirs,
and a change reaches them all at once, without an update of any machine.

```json
{
  "format": "model-guide/v1",
  "default": "claude-opus/medium",
  "tasks": [
    { "task": "Hard features", "first": "claude-opus/high", "backup": "gpt-astra/high" },
    { "task": "Routine code", "first": "claude-opus/medium", "backup": "gpt-astra/high", "backupWhenShort": true }
  ],
  "onlyWhenAsked": ["claude-fable"]
}
```

- Families are named as in `visibleModelFamilies`. The answer names each family's current version, so a new
  version needs no edit, and the model refresh keeps the efforts the guide names admitted.
- `use` is the first choice. With `backupWhenShort` it is the backup while `/api/work` shows nothing to spare at
  the first choice's provider and something at the other's.
- What the pool stops offering is left out of the answer and named in `problems`.
- Record a change with `pools-rs model-guide set <root> <file> <approved by> --live` on the pool host. It refuses
  a family the picker hides, an effort that is not admitted, a task listed twice, and a model that is both a
  choice and `onlyWhenAsked`. The one before is kept in `state/model-guide-history`. `model-guide check <root>
  --live` checks the recorded one.

### Messages between conversations

An agent in the Claude or ChatGPT (Codex) app can list the conversations in either app, send one a
message, and start a new one, on its own machine or on another machine of the pool. Both apps run the
same MCP server, `pools-rs bridge mcp <client-dir>`, which has five tools: `list_conversations`,
`send_message`, `start_conversation`, `archive_conversation`, `restart_chatgpt` and `transfer_conversation`.

| Part | Where | What |
|---|---|---|
| `shadow/src/claude_client/bridge/` | each Windows client | the MCP server, and the splitter's receiver for requests from other machines |
| `gateway/src/bridge.rs` | the pool's gateway | passes a request to the machine it names and its answer back |

**Set up.** Nothing to do on a Windows machine with the splitter installed and its own registered key
([CONNECT.md](remote-client/CONNECT.md)): it accepts messages from every machine registered with the
pool, and at startup the splitter adds the MCP server to Claude and Codex. Restart both apps once to
load it. It does this once for each app, keeps an entry that was already there, and records it in
`bridge-tools.json`, so an entry you remove stays removed; `claude-models disable` takes out what it
added. An app installed after the splitter gets the entry at the splitter's next start. The app's command,
`claude` or `codex`, may be on `PATH`, where its installer puts it, or the desktop app's own copy: the
newest under `%APPDATA%\Claude\claude-code` or `%LOCALAPPDATA%\OpenAI\Codex\bin`. A Claude profile other
than `~/.claude` needs the commands by hand:

```powershell
$bridge = "$HOME\.agent-pools\claude-split\bridge.cmd"
claude mcp add --scope user agent-pools -- cmd /d /c $bridge
codex mcp add agent-pools -- cmd /d /c $bridge
```

A message to a ChatGPT thread that is busy waits for its turn to end, which can take hours. To have
the running turn read it after its current tool call instead, add this hook to `~/.codex/hooks.json`
on the machine that has the thread, with the client directory's full path. Codex does not run it until
you trust it (**Settings > Hooks** in the app, `/hooks` in the CLI), and again after each change to it:

```json
{ "hooks": { "PostToolUse": [ { "hooks": [
  { "type": "command", "command": "C:\\Users\\me\\.agent-pools\\claude-split\\bridge-hook.cmd", "timeout": 30, "additionalContextLimit": 0 }
] } ] } }
```

Between two Codex threads on one computer, the ChatGPT app's own `send_message_to_thread` is better:
it joins the running turn at once, without a hook. The tool's text says so.

To receive from some machines only, name them in `splitter.json` as they are registered; `[]` turns
receiving off, and `["*"]`, the default, is every registered machine:

```json
"bridge": { "acceptFrom": ["work-laptop"] }
```

The splitter reads this again within a minute, without a restart. Optional: `keyFile` (this machine's
registered key, sealed with DPAPI, when `pool-key.dpapi` is the proxy's own key, which names no
machine), and `claude` and `codex` (the programs, when they are somewhere else). `pools-shadow bridge
status <client-dir>` shows the machine's registered name and which machines accept it now.

**Trust.** A message starts work in an agent that has the user's access, and a machine that may send
can also list this one's conversation titles and folders and start new conversations in any folder.
A new conversation has the receiving machine's own permission settings, so on one that is set to skip
permission prompts it does what it is asked without any. Registering a machine with the pool
therefore lets its agents do all of this on every machine that has not narrowed `acceptFrom`: register only
machines you trust that far, and `remove` or `disable` one that is lost. The gateway takes the sender's name from the key it
presented, and the receiving machine checks that name again. A message says which agent sent it and
that it carries no approval from the user; ChatGPT has no other way to show that, since a queued
message looks like the user's own. When the user asked for it in the sender's conversation, the sender
puts their words in `user_said`, and the message quotes them as the user's approval for what they cover, so
the user is not asked again on each machine. The sending agent vouches for the quote and nothing checks it,
so this too rests on trusting the registered machines; the quote stands in the receiving conversation for
the user to read. It changes no permission setting: a prompt from the app itself still comes. A client from
before `user_said` drops it, and says the message carries no approval. The gateway keeps a request in memory while its caller waits (60 s
at most) and logs who asked whom, never what.

**Delivery.** To ChatGPT with `codex queue`: `delivered` when the thread took the message within eight
seconds, else `queued`. The hook takes the bridge's messages off the queue of a running turn and hands
them to it with the tool's result; what the user queued stays there. Without the hook, or in a turn
that calls no more tools, a message starts when the turn ends, or when the thread is opened. A tool
call that is still running is not interrupted. The hook's text reaches the model as developer
context, not as a user message, so the text itself says which agent it is from. The command waits
while Codex is busy; after 30 s the answer is `pending`, and it goes on delivering.

To Claude with `$.session.send` from a mod in a one-shot `claude -p`, which drops its own prompt, so
no model runs: `delivered` once the session has it. The session must be running, and one that bypasses permission prompts holds the
message for its user unless its `crossSessionInbound` setting is `accept`.

**New conversations.** `start_conversation` takes the app, the full path of an existing folder on that
machine (not a network path), a title and the first message. It answers with the new conversation's id
once the work has begun, about 2 s for Claude and 10 to 30 s for Codex, or `starting` after 40 s. For a report at the end, ask with
`expects_reply`. A Codex thread's report that cannot reach the machine is tried again for about 40 minutes.

A Claude session starts with `claude --bg`: Claude Code's own background service runs it, `claude agents`
lists it, and a question or permission prompt waits there. Claude refuses a folder whose trust prompt
nobody has accepted. The session stays open, so `send_message` can go on with it.

A Codex thread needs a process that has it open. The splitter runs `bridge hold` for that, on this
machine too (through the gateway, so a narrowed `acceptFrom` must name the machine itself), because
Claude Code ends what its MCP servers started when it closes. It outlives a restart of the splitter,
starts the thread in a `codex app-server`, waits until it has been idle for 15 s and ends; the ChatGPT
app lists the thread like any other. Nobody is there to approve anything, so an approval that reaches
the user under that machine's settings is declined, and the agent is told. Codex asks before
`send_message` too, so when a report is wanted the same process sends the first turn's final message
back. After that, a message waits until the thread is opened there.

**Archiving.** `codex archive` fails while a process has the thread open, as the app does for up to four hours
after it last showed it, and only the app itself can archive it then. `archive_conversation` therefore notes the
request in `bridge-archive` in the client directory, and the splitter archives the thread once its turn has ended
and nothing has it open: within about a minute for one that `start_conversation` started, else when the app
closes it. A new turn in the thread cancels the request, and after a day it is dropped. The outcome is a
`bridge-archive` line in `splitter-events.jsonl`.

**Restarting the ChatGPT app on Windows.** Windows downloads the app's updates, but applies one only while the
app is closed, and the app's own updater waits as long as tasks run. `restart_chatgpt` is for a user who asks for
it from elsewhere, such as a phone. A process of its own (`bridge restart`) on that computer:

1. notes the threads whose turn is open, among those that wrote something in the last three hours; if it cannot,
   it closes nothing
2. ends the app, and its Codex if that does not end with it
3. has Windows apply a downloaded update (`Add-AppxPackage -RegisterByFamilyName`)
4. opens the app, again each minute for 20 minutes until the app and its Codex run; this works while the session
   is locked, but not while the user is signed out
5. waits up to five minutes for a new turn in each of those threads, which the app starts by itself, and reports
   those with and without one to the conversation that asked

Commands that ran are cut off. The outcome is also a `chatgpt-restart` line in `splitter-events.jsonl`.

**Copying a conversation to another machine (prototype).** `transfer_conversation` takes a machine, a
folder there and, for another conversation than the one that asks, its app and id. By hand:

```powershell
pools-shadow bridge transfer <client-dir> claude <session-id> <machine> <folder-there> ["what to do now"]
```

It is a copy: the original is only read, and the copy has an id of its own, so go on in only one of them.
The machine that has the conversation sends the part the app still gives the model, from the last
compaction on, compressed and in parts of 180,000 characters through the gateway, which keeps none of it.
The other machine checks the whole against its SHA-256, sets its own folder, model provider and, for
Codex, the permissions a new thread in that folder has, and writes it where the app looks. Without a
message it waits there: `claude --resume <id>` in that folder, or `codex resume <id>`. With one it starts
at once, as `start_conversation` does, and is first told that it moved, and what git had there that was
not pushed or committed.

- Files, uncommitted changes, processes, subagents and rewind points do not go along. Push first.
- The pool's own Codex compaction summaries open only with the key of the machine that made them. The
  source has the model write such a summary out and sends the text. Its length is checked against the
  sealed one, its wording is not. This takes a request to the model and up to some minutes.
- Both machines need a client that knows the request; an older one refuses it before anything is sent.
- A Codex subagent's thread is refused. So is a conversation with over 128 MB since its last compaction.
- Both apps' files are undocumented. This was tried with Claude Code 2.1.358 and Codex 0.180.0.

**Limits.** A machine that is off is an error for the sender, not a queue. macOS clients
have no splitter, so they can neither send nor receive. Regular chats, outside Claude's Code tab and
Codex threads, are not reached. Both machines need a client that knows a request, so `start_conversation`
to one that was not updated is refused. Nothing but `expects_reply` being off by default stops two agents
from answering each other.

`cargo test -p pools-gateway --test gateway` covers the gateway's part and `cargo test -p pools-shadow
--lib claude_client::bridge` the client's, with a request between two made-up machines
through a real gateway. Neither starts a model.

### Managed Claude projects

On Windows and Linux, the native Claude client can also own persistent Remote Control servers.
This is opt-in: without `claude-projects.json` in the protected client directory, none
start. The pool service supervises them when its embedded Claude client is enabled;
remote workstations use their existing native Claude client task. No Node or PowerShell
process is involved at runtime.

```powershell
pools-shadow claude-projects <client-dir> init <absolute-claude.exe> <absolute-Claude-config-dir>
pools-shadow claude-projects <client-dir> discover-root <absolute-repository-parent>
pools-shadow claude-projects <client-dir> add <absolute-repository> [display-name]
pools-shadow claude-projects <client-dir> add-dir <absolute-directory> [display-name]
pools-shadow claude-projects <client-dir> list
pools-shadow claude-projects <client-dir> status
pools-shadow claude-projects <client-dir> disable <project-id>
pools-shadow claude-projects <client-dir> remove <project-id>
```

The provisioning helper `remote-client/Register-ClaudeProjects.ps1 -Exe <pools-shadow.exe>
-ProjectRoot <absolute-repository-parent>` initializes this registry for an installed remote
client. Its default client directory and Claude profile match `Connect-ClaudeCode.ps1`;
pass `-ClientRoot` or `-ClaudeProfile` when using custom locations.

Discovery considers only main Git roots already trusted in that Claude profile and inside
explicit discovery roots. It does not scan arbitrary directories, discover linked worktrees,
copy trust from another profile or answer consent prompts. Removal keeps a disabled entry
so discovery cannot silently re-enable it. Registry changes apply within three seconds.
The registry supports at most 16 projects, each defaulting to four concurrent sessions and
`worktree` isolation for new sessions. Explicit entries can select `same-dir` and capacity
1-16. Project directories must be absolute local paths. `add-dir` explicitly registers a
shared-folder server, including non-Git orchestration containers; it does not create a Git
repository or grant workspace trust. Its sessions share the original working directory.
Automatic discovery remains limited to trusted main Git roots.

Sign in to Claude normally and accept its one-time Remote Control confirmation. A newly
registered, untrusted repository needs its normal interactive workspace-trust setup once.
Status reports `needs-consent`, `needs-trust`, `needs-login`, `needs-git` or `needs-configuration` rather
than bypassing setup. Conflicting auth/proxy settings are refused without rewriting them.
Tool permission mode remains `default`; browser integration is off. The computer must stay
awake and online. In the phone's Code tab, select this computer/project and start a local
session, not a cloud session. The phone uses the signed-in Claude account for session
visibility; inference goes through the native splitter and the pool's existing rotation.

Local RC bridge registration, deregistration, offline/reconnect signals, work polling and
acknowledgment/stop/heartbeat requests have method- and path-scoped first-party routes.
Other environment APIs and managed-agent session inference are not implicitly allowed.
The CLI's notice configuration and metrics export, read-only session history, and legacy
session archival also have explicit method-scoped control routes; session creation/events
on the managed-agent API remain denied.
The user's claude.ai artifacts (the `claude-artifacts` MCP server and the built-in Artifact tool's
`/api/frame/` services, by name, and its read and delete of one artifact by ID) go to the signed-in account that owns them; an
unnamed service there is refused.
The frame-contract lookup, plugin directory and MCP server catalog are read-only control routes. The exact
session MCP endpoint permits its HTTP discovery/tool calls, event stream and teardown with
the original first-party identity, not the pool key; neighboring session/agent-proxy paths
are not admitted by this rule.
Splitter events identify these routes with static templates, never environment/work IDs
or query strings. Rejected routes use a bounded static vocabulary with unknown components
redacted. An unclassified API still fails closed with 501, without control-account inference
fallback.
Rejected path components also carry bounded, domain-separated HMAC tags keyed by the private
local proxy credential, allowing local code-vocabulary comparison without logging raw handles.

Each project's `claude-rc-worker` is started detached, outside any job of the service's, and
puts itself in its own kill-on-close Windows Job Object before it launches Claude; the server
and its sessions end with their worker, never orphaned, and no other Claude process is touched.
On Linux the worker adopts what its descendants leave behind and ends it with them.
A service restart leaves the workers running: `claude-rc-workers.json` records each one's pid,
creation date and launch configuration, and the next service adopts a worker only while it is
still that process, launched for the same project, Claude binary and config directory. A
removed or reconfigured project's worker is ended (adopted or not); a recorded pid that is
now another process is left alone. Workers report state in `claude-rc-<id>.json`. Crashed
workers restart with bounded backoff; setup failures retry once per minute. During the
restart itself the splitter is briefly unavailable, so a session's requests retry until the
new service answers. Status is metadata only, with a stale indicator after 20 seconds, available
through the local CLI or the pool service's `GET /api/claude/projects`. No session URLs,
prompts or CLI output are persisted by the supervisor.

`cargo test -p pools-shadow --lib claude_client::projects` covers registry validation,
trust-scoped discovery, disabled overrides, routing conflicts, streamed consent detection,
normal permissions, backoff, crash recovery, handover to the next supervisor, refusal to
adopt a reconfigured or reused process, project removal and owned descendant cleanup.
Phone login and creating a real mobile session remain interactive acceptance checks.

### Codex Remote Control

On Linux the client also keeps Codex reachable from its user's phone, by keeping Codex's own daemon running
with remote control on. `"codexRemote": true` in `splitter.json` turns it on; `connect-client.sh install` sets
it on a new machine, and a client installed before it needs `codex-remote on` once. On Windows a phone connects
to the ChatGPT app instead, which has to be running; the client does nothing there.

```bash
pools-rs codex-remote on <client-dir>     # sets it, and does a pass at once
pools-rs codex-remote off <client-dir>
pools-rs codex-remote sync <client-dir>   # a pass now; prints the state
codex remote-control pair                 # the code for the phone, once Codex is signed in
```

A pass runs every five minutes and logs a change of state as `codex-remote` in `splitter-events.jsonl`:

| State | Meaning |
|---|---|
| `connected`, `connecting` | the daemon runs; the word is Codex's own |
| `needs-login` | Codex is not signed in with ChatGPT; nothing was started |
| `off: ... not this pool` | Codex's default provider has another address than `poolOrigin` and `catalogOrigin`, so remote control is not turned on, and is turned off again if the client had turned it on |
| `off: ... requirements` | an administrator's `requirements.toml` does not allow remote control |

The check covers the default provider, which a thread uses unless it asks for another. A thread can ask for
one, and the state says so, unless Codex's `requirements.toml` names the providers allowed
(`allowed_model_providers`). The client does not write that file: it is the administrator's and applies to
every user. Turning remote control off restarts Codex's daemon, which ends the turns running in it.

## Golden outputs

The outputs are recordings of the JavaScript at Agent Pools commit `5c696f6` (later
`usage-value.mjs` and `pool-summary.mjs` with actual cost, for the value and summary outputs),
made by recorders run over that code. The JavaScript and the recorders were removed on
2026-12-09 and are in git history before then; the outputs are now fixed test data.

`golden/inputs/` is a scrubbed snapshot of the live install, taken once (read-only; see
`manifest.json` for when and how much), with `model-families.json` for the shadow's tests:

| File | What |
|---|---|
| `pool-state.json` | accounts, windows, banks, reset journal |
| `install.json` | only `capacityForecast`, `resetPolicy`, `expectedAccounts`, `usageLedger` |
| `capacity-forecast.json` | the last published forecast (the forecast's hysteresis memory) |
| `usage-samples.jsonl.gz` | every usage sample up to the snapshot |
| `usage-ledger.jsonl.gz` | five days of ledger rows, without `ep`, `st`, `lat`, `q` (never read by the value report) |
| `model-prices.json`, `model-registry.json` | as deployed |
| `provider/*.json` | Agent Pools' recorded, scrubbed provider payloads |

Scrubbing: each account email is `userN@example.invalid` everywhere it appears (account ids
included, so ids still join across files), each banked credit id is `fixture-credit-N`, and
credit profile fields are fixture values. The snapshot fails if any original value is left.

The outputs were written by running the reference over these inputs, deterministically (the
reference never read the clock; `Date.now` threw while it ran), on Node 24.

| Output | Function | Cases |
|---|---|---|
| `forecast/now.json` | `buildForecast` at the snapshot, with the published forecast as memory | 1 |
| `forecast/replay.json` | `buildForecast` hourly for 72 hours, each hour's output the next one's memory | 72 |
| `forecast/variants.json` | `buildForecast` over edited snapshot accounts: banked Claude refills (redeem now, drain first, kept plans), unlisted and unmodeled credits, policies and automation off, stale hold and expiry, pace reuse, no history, settings and rejected settings; with `forecastConfig` problems and `resetPolicies` | 19 |
| `value/deployed.json`, `value/deployed-session-usage.json` | `buildUsageReports`, deployed config | 1 |
| `value/short-windows.json` | the same with 3/2/5-day windows and 6-hour buckets | 1 |
| `value/quota-increments.json`, `value/cost.json`, `value/config.json` | `quotaIncrements` at the refill and jitter edges, `costOf` on name variants and price shapes, `valueConfig` on valid and rejected settings | 9 / 12 / 9 |
| `summary/now.json` | `buildSummary` (`GET /api/summary`) from the two above | 1 |
| `summary/cases.json` | the same 4 and 10 minutes on (freshness), and without the forecast, the value report or both | 5 |
| `routing/choose-reset.json` | `chooseReset`: times, all-out/one-short, bank unknown, synthetic credits, skips, before-lapse sets, refill demand, both triggers | 1,512 (562 choose a credit, 130 before lapse) |
| `routing/rank-accounts.json` | `rankAccounts`, with and without drain-first | 16 |
| `quota/usage.json` | `quotaWindows` and `normalizeUsage` on payloads and edge cases | 33 |
| `quota/banks.json` | `availableCredits` (Codex) and `claudeBank` | 42 |
| `registry/cases.json` | every `model-registry.mjs` call in `model-registry.test.mjs`, recorded under `TZ=UTC` (Sets as arrays) | 50 |
| `js/semantics.json` | `localeCompare`, `Date.parse` (every timestamp shape in the inputs) and number-to-string, as Node 24 answers them | 13,074 / 1,597 / 520 |

Case files hold `input` and `result` per case. In them, a non-finite number is
`{"$number": "Infinity"}` (or `-Infinity`, `NaN`), and the function's `Set` and `Map`
arguments are arrays. The documents (`forecast`, `value`, `summary`) are plain
`JSON.stringify` output, as they are published.

## Matching them in Rust

1. Compare parsed values, not bytes: objects by key, arrays in order, numbers as `f64` with
   exact equality. Key order and number spelling (`1e21`, `5e-7`) differ between serializers
   and do not matter to readers.
2. Except digests. `decisionDigest` and the pace key are the first 16 hex digits of
   SHA-256 over `JSON.stringify(value)`, so for the digested values the port needs JavaScript's
   exact text: insertion key order and ECMAScript number-to-string. A digest mismatch with
   matching values means the serializer, not the logic.
3. `Math.exp`, `Math.pow` and similar appear in the forecast and value report (7 places).
   V8's are fdlibm ports; use the `libm` crate (also fdlibm-derived) rather than the platform's
   so the last bit agrees. If a value still differs in the last place, record which and why
   before accepting a tolerance for it. The forecast has one, `Math.pow(0.5, 1 / halfLifeHours)`;
   `f64::powf` matches it bit for bit here (Windows, MSVC runtime), and every forecast output
   matches with no tolerance.
4. Sorting: the JavaScript sorts are stable and break ties with `localeCompare` on ids. The ids
   here are ASCII, where `localeCompare` and byte order agree except for case and punctuation
   (ICU orders `-` and `_` differently from bytes); match it on these ids, not in general.
