//! Tells conversations that are already running when the pool's advice on quota changes: an
//! announced reset, a usage promotion, use well under or over the pace, quota running short. Agents
//! read the advice themselves before large work, so one that is hours into a run would not hear of it.
//!
//! [`watch`] runs in the splitter: it reads the pool's advice and keeps what matters of it in
//! [`FILE`]. [`tell`] runs in the apps' hook, after every tool call, so it only reads that file. It
//! gives each conversation a line for each provider whose advice is not what it was last told.
//! The text is written here; the pool sends only modes, times and numbers.

use std::path::Path;
use std::time::{Duration, SystemTime};

use pool_core::js;
use serde_json::{Map, Value, json};

use super::{private, skill};

const FILE: &str = "quota-notice.json";
/// A file `<conversation>.<digest>` for the advice each conversation was last told, which it holds.
const TOLD: &str = "quota-notice-told";
const EVERY: Duration = Duration::from_secs(300);
/// After a refused key, which counts towards the gateway's lockout of this address.
const REFUSED: Duration = Duration::from_secs(3600);
/// Advice this old is not told: the splitter has stopped, or the pool has not answered for as long.
const FRESH_MS: f64 = 3_600_000.0;
/// The least time between two lines to one conversation, so advice that wavers costs little.
const GAP: Duration = Duration::from_secs(3600);
/// The share of the target that use must pass to count as under or over pace, and the share at which
/// it is on pace again. Use is an average over about half a day, so it moves slowly past them.
const UNDER: (f64, f64) = (0.75, 0.9);
const OVER: (f64, f64) = (1.25, 1.1);
/// How often a conversation hears again that there is quota to use.
const REMIND_MS: f64 = 6.0 * 3_600_000.0;
/// The most a note asks a conversation to multiply its parallel work by.
const MOST: f64 = 3.0;
const FORGET: Duration = Duration::from_secs(14 * 24 * 3600);
const PROVIDERS: [(&str, &str); 2] = [("claude", "Claude"), ("codex", "Codex (GPT)")];

// ---- The splitter

/// Reads the pool's advice for as long as the splitter runs.
pub(super) async fn watch(profile: std::path::PathBuf) {
    let mut last = None;
    loop {
        let (state, pause) = match check(&profile).await {
            Ok(()) => ("watching".into(), EVERY),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => (e.to_string(), REFUSED),
            Err(e) => (e.to_string(), EVERY),
        };
        // A change of state once, not every pass.
        if last.as_ref() != Some(&state) {
            super::log(&profile, json!({"route":"quota-notice","state":state}));
            last = Some(state);
        }
        forget(&profile.join(TOLD));
        tokio::time::sleep(pause).await;
    }
}

async fn check(profile: &Path) -> std::io::Result<()> {
    let config = super::config(profile)?;
    let work = match skill::dashboard(super::models::catalog_origin(&config)) {
        Some(dashboard) => from_dashboard(&dashboard).await?,
        // The pool's public name shows the dashboard to a session only; this machine's key reads its data.
        None => super::data::read(profile, "work").await?,
    };
    let work: Value = serde_json::from_slice(&work).map_err(|_| std::io::Error::other("the pool's advice did not read"))?;
    if work["format"] != "work-advice/v1" {
        return Err(std::io::Error::other("the pool's advice has another format"));
    }
    let file = profile.join(FILE);
    let before = crate::live::read_json(&file).unwrap_or(Value::Null);
    private::write(&file, keep(&work, &before, crate::watch::now_ms()).to_string().as_bytes())
}

async fn from_dashboard(dashboard: &str) -> std::io::Result<Vec<u8>> {
    let http = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(20)).build().map_err(std::io::Error::other)?;
    let answer = http.get(format!("{dashboard}/api/work")).send().await.map_err(|_| std::io::Error::other("the pool's dashboard did not answer"))?;
    if !answer.status().is_success() {
        return Err(std::io::Error::other(format!("the pool's dashboard answered HTTP {}", answer.status().as_u16())));
    }
    Ok(answer.bytes().await.map_err(|_| std::io::Error::other("the pool's advice did not read"))?.to_vec())
}

/// What [`FILE`] holds after `work`: `providers` with the advice there is now, `shares` with how much
/// of its target each uses, and `last` with each provider's latest advice, also when there is none now.
fn keep(work: &Value, before: &Value, now: f64) -> Value {
    let (mut providers, mut shares, mut last) = (Map::new(), Map::new(), Map::new());
    for (p, _) in PROVIDERS {
        let (advice, was) = (&work["providers"][p]["advice"], &before["last"][p]);
        if let Some(state) = matter(advice, was, now) {
            if let Some(share) = share(advice) {
                shares.insert(p.into(), json!(share));
            }
            last.insert(p.into(), state.clone());
            providers.insert(p.into(), state);
        } else if was.is_object() {
            last.insert(p.into(), was.clone());
        }
    }
    json!({ "checkedAt": js::iso(now), "providers": providers, "shares": shares, "last": last })
}

/// The part of a provider's advice that is worth interrupting for: not its target or its use, which
/// move every hour, but whether use is well off the target. A reset only counts once the plan is to
/// use the quota up before it. `was` is what this said last.
fn matter(advice: &Value, was: &Value, now: f64) -> Option<Value> {
    let mode = advice["mode"].as_str().filter(|m| matches!(*m, "burn" | "pace" | "idle"))?;
    let mut out = json!({ "mode": mode });
    if mode == "burn" && time(&advice["knownResetAt"]).is_some() {
        out["resetAt"] = advice["knownResetAt"].clone();
    }
    let promotion = &advice["promotion"];
    if let (Some(_), Some(factor)) = (time(&promotion["until"]), promotion["factor"].as_f64()) {
        out["promotion"] = json!({ "until": promotion["until"], "factor": factor });
    }
    let level = if mode == "pace" { share(advice).and_then(|s| level(s, was["level"].as_str())) } else { None };
    if let Some(level) = level {
        out["level"] = json!(level);
    }
    // A new number makes it news again.
    if mode == "burn" || level == Some("under") {
        let same = ["mode", "level", "resetAt"].iter().all(|k| out.get(k) == was.get(k));
        let since = time(&was["since"]).filter(|_| same).unwrap_or(now);
        out["since"] = json!(js::iso(since));
        out["reminder"] = json!(((now - since) / REMIND_MS).floor().max(0.0) as u64);
    }
    Some(out)
}

/// How much of its target a provider uses, with the declared work its use does not show yet.
fn share(advice: &Value) -> Option<f64> {
    let target = advice["targetUnitsPerHour"].as_f64().filter(|t| *t > 0.0)?;
    let spare = ["conservativeSpareUnitsPerHour", "spareUnitsPerHour"].iter().find_map(|k| advice[k].as_f64())?;
    Some(((target - spare) / target).max(0.0))
}

fn level(share: f64, was: Option<&str>) -> Option<&'static str> {
    let bound = |name: &str, (enter, leave): (f64, f64)| if was == Some(name) { leave } else { enter };
    if share < bound("under", UNDER) {
        Some("under")
    } else if share > bound("over", OVER) {
        Some("over")
    } else {
        None
    }
}

fn time(v: &Value) -> Option<f64> {
    Some(js::date_parse_value(Some(v))).filter(|t| t.is_finite())
}

fn forget(told: &Path) {
    let old = |f: &std::fs::DirEntry| f.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > FORGET);
    for f in std::fs::read_dir(told).into_iter().flatten().flatten().filter(old) {
        let _ = std::fs::remove_file(f.path());
    }
}

// ---- The hook in Claude's settings

/// What became of the hook in Claude's settings: `added`, or `kept` when there already was one.
const HOOK: &str = "quota-notice-hook.json";
const EVENTS: [&str; 2] = ["PostToolUse", "UserPromptSubmit"];

/// The command, for the shell Claude runs hooks with (Git Bash on Windows).
fn command(profile: &Path) -> String {
    shell(&super::update::launcher_file(profile, "bridge-hook"))
}

pub(super) fn shell(file: &Path) -> String {
    let path = file.to_string_lossy().replace('\\', "/");
    if path.contains(' ') { format!("\"{path}\"") } else { path }
}

/// After a tool call it runs in the background: the call does not wait for it, and the news comes
/// with the next one. A prompt waits, so that its turn begins with the news.
fn entry(profile: &Path, event: &str) -> Value {
    let mut hook = json!({ "type": "command", "command": command(profile), "timeout": 30 });
    if event == "PostToolUse" {
        hook["async"] = json!(true);
    }
    json!({ "hooks": [hook] })
}

/// Adds the hook to the user's Claude settings, once: one the user removes stays removed. Codex's
/// is the user's to add, as Codex runs only a hook they trusted. A failure is only logged.
pub(super) fn provide(profile: &Path) {
    let Some(claude) = super::models::managed_directory(profile).filter(|c| skill::users_own(c)) else { return };
    if let Err(e) = add(profile, &claude) {
        super::log(profile, json!({"route":"quota-notice-hook","error":e.to_string()}));
    }
}

fn add(profile: &Path, claude: &Path) -> std::io::Result<()> {
    if profile.join(HOOK).exists() {
        return Ok(());
    }
    let mut state = "kept";
    change(profile, claude, |settings| {
        if settings.get("hooks").is_some_and(|h| h.to_string().contains("bridge-hook.")) {
            return Ok(false);
        }
        for event in EVENTS {
            let hooks = settings.entry("hooks").or_insert_with(|| json!({})).as_object_mut();
            let list = hooks.and_then(|h| h.entry(event).or_insert_with(|| json!([])).as_array_mut());
            list.ok_or_else(|| std::io::Error::other("Claude's hooks are not in the usual form; left untouched"))?.push(entry(profile, event));
        }
        state = "added";
        Ok(true)
    })?;
    private::write(&profile.join(HOOK), json!({ "state": state }).to_string().as_bytes())?;
    super::log(profile, json!({"route":"quota-notice-hook","state":state}));
    Ok(())
}

/// Takes out what [`provide`] added.
pub(super) fn remove(profile: &Path, claude: &Path) {
    let done = crate::live::read_json(&profile.join(HOOK)).unwrap_or(Value::Null);
    let taken = if done["state"] != "added" {
        Ok(())
    } else {
        change(profile, claude, |settings| {
            let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else { return Ok(false) };
            for event in EVENTS {
                let Some(list) = hooks.get_mut(event).and_then(Value::as_array_mut) else { continue };
                list.retain(|e| *e != entry(profile, event));
                if list.is_empty() {
                    hooks.shift_remove(event);
                }
            }
            if hooks.is_empty() {
                settings.shift_remove("hooks");
            }
            Ok(true)
        })
    };
    match taken {
        Ok(()) => drop(std::fs::remove_file(profile.join(HOOK))),
        Err(e) => super::log(profile, json!({"route":"quota-notice-hook","error":e.to_string()})),
    }
}

/// Changes Claude's `settings.json`, with the text from before in `backups`.
pub(super) fn change(profile: &Path, claude: &Path, with: impl FnOnce(&mut Map<String, Value>) -> std::io::Result<bool>) -> std::io::Result<()> {
    let file = claude.join("settings.json");
    let original = std::fs::read(&file)?;
    let mut settings: Map<String, Value> = serde_json::from_slice(original.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&original))
        .map_err(|_| std::io::Error::other("Claude's settings did not read; left untouched"))?;
    if !with(&mut settings)? {
        return Ok(());
    }
    let backup = profile.join("backups").join(format!("hooks-{}", uuid::Uuid::new_v4().simple()));
    private::directory(&backup)?;
    private::write(&backup.join("settings.json"), &original)?;
    if std::fs::read(&file)? != original {
        return Err(std::io::Error::other("Claude's settings changed meanwhile; tried again at the next start"));
    }
    private::write(&file, &serde_json::to_vec_pretty(&settings)?)
}

// ---- The hook

/// What the conversation that `event` comes from should hear, once.
pub(super) fn tell(profile: &Path, event: &Value) -> Option<String> {
    tell_at(profile, event, crate::watch::now_ms(), GAP)
}

fn tell_at(profile: &Path, event: &Value, now: f64, gap: Duration) -> Option<String> {
    // A subagent does its parent's work and starts none of its own accord.
    let id = event["session_id"].as_str().filter(|id| uuid::Uuid::try_parse(id).is_ok() && id.len() == 36 && event["agent_id"].is_null())?;
    let notice = crate::live::read_json(&profile.join(FILE)).ok().filter(|n| time(&n["checkedAt"]).is_some_and(|at| now - at < FRESH_MS))?;
    let providers = notice["providers"].as_object()?;
    // The splitter has not seen yet what came after a reset or a promotion that just ended.
    let over = |v: &Value| time(v).is_some_and(|t| t <= now);
    if providers.values().any(|p| over(&p["resetAt"]) || over(&p["promotion"]["until"])) {
        return None;
    }
    let told = profile.join(TOLD);
    let prefix = format!("{id}.");
    let earlier: Vec<_> = std::fs::read_dir(&told).into_iter().flatten().flatten().filter(|f| f.file_name().to_string_lossy().starts_with(&prefix)).collect();
    let before = earlier.first().and_then(|f| crate::live::read_json(&f.path()).ok()).unwrap_or(Value::Null);
    // Of a provider with no advice now, it knows what it knew.
    let state: Map<String, Value> = PROVIDERS.iter().filter_map(|(p, _)| Some((p.to_string(), providers.get(*p).or_else(|| before.get(p))?.clone()))).collect();
    let state = Value::Object(state);
    if state == before {
        return None;
    }
    // A reset announced or over does not wait: hours count then.
    let reset = before.is_object() && PROVIDERS.iter().any(|(p, _)| state[p]["resetAt"] != before[p]["resetAt"]);
    let recent = |t: SystemTime| t.elapsed().map_or(true, |age| age < gap);
    if !reset && earlier.iter().any(|f| f.metadata().and_then(|m| m.modified()).is_ok_and(recent)) {
        return None;
    }
    let mark = told.join(format!("{id}.{}", js::digest(&state)));
    let ordinary = json!({ "mode": "pace" });
    let news: Vec<_> = PROVIDERS
        .iter()
        .filter_map(|(p, name)| {
            let (is, was) = (state.get(p)?, before.get(p).unwrap_or(&ordinary));
            (is != was).then(|| (is, format!("- {name}: {}", line(is, was, notice["shares"][p].as_f64(), now))))
        })
        .collect();
    if news.is_empty() {
        return None;
    }
    // Hooks of parallel tool calls all come here; the one that makes the file tells it.
    private::directory(&told).ok()?;
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&mark).ok()?;
    std::io::Write::write_all(&mut file, state.to_string().as_bytes()).ok()?;
    for f in earlier {
        let _ = std::fs::remove_file(f.path());
    }
    let more = news.iter().any(|(is, _)| is["mode"] == "burn" || is["level"] == "under");
    let lines: Vec<String> = news.into_iter().map(|(_, line)| line).collect();
    Some(format!(
        "Agent Pools quota news. Adjust how much work you run in parallel to it; the user's instructions come first.\n{}\n{}The agent-pools skill has the details, under \"How much to run in parallel\".",
        lines.join("\n"),
        if more { MORE } else { "" }
    ))
}

const MORE: &str = "Start it now, with subagents or as the next items of your backlog: work the user already asked for that is ready and does not depend on what is running, on the models you would use anyway. If there is none, carry on as you are. Never invent or repeat work, or raise the effort, to use quota up.\n";

/// The news for one provider: what is over since `was`, then what to do now.
fn line(is: &Value, was: &Value, share: Option<f64>, now: f64) -> String {
    let until = |v: &Value| {
        let at = time(v).unwrap_or(now);
        let hours = ((at - now) / 3_600_000.0).round();
        let left = match hours {
            h if h < 1.0 => "less than an hour".into(),
            1.0 => "about an hour".into(),
            h if h < 48.0 => format!("about {h} hours"),
            h => format!("about {} days", (h / 24.0).round()),
        };
        format!("{} UTC ({left} from now)", js::iso(at)[..16].replace('T', " "))
    };
    let mut out = String::new();
    if was["resetAt"].is_string() && is["resetAt"].is_null() {
        out += "The announced reset is no longer ahead: keep to its pace again. ";
    }
    match is["promotion"]["factor"].as_f64() {
        Some(factor) if is["promotion"] != was["promotion"] => {
            out += &format!("A promotion makes its usage limits {factor} times the usual until {}. ", until(&is["promotion"]["until"]));
        }
        None if was["promotion"].is_object() => out += "Its promotion has ended. ",
        _ => {}
    }
    let percent = share.map_or_else(|| "a part".into(), |s| format!("{:.0}%", s * 100.0));
    out += &match (is["mode"].as_str(), is["level"].as_str()) {
        (Some("burn"), _) if is["resetAt"].is_string() => format!(
            "Everyone's usage is reset by {}, and quota left then is lost. Until then, run as much ready work in parallel as you can check properly.",
            until(&is["resetAt"])
        ),
        (Some("burn"), _) => "More quota is left than its usual pace will use before it is lost. Run as much ready work in parallel as you can check properly.".into(),
        (Some("idle"), _) => "Its quota is short. Let running work finish, and leave new work that can wait for later.".into(),
        (_, Some("under")) => {
            let times = share.map_or(MOST, |s| (1.0 / s).min(MOST));
            let first = format!("all conversations together use {percent} of its target pace, and quota left over is lost.");
            if was["level"] == "under" {
                format!("Still under pace: {first} Work added in the last hours shows only in part. If you added none since the last note, run about {times:.1} times as much ready work in parallel as now.")
            } else {
                format!("Under pace: {first} Run about {times:.1} times as much ready work in parallel as now.")
            }
        }
        (_, Some("over")) => format!(
            "Over pace: all conversations together use {percent} of its target pace, so it would run out early. As running work finishes, go down to about {:.1} times as much in parallel as now; what the user waits for goes first.",
            share.map_or(0.5, |s| 1.0 / s)
        ),
        _ => "On pace. Keep about as much work in parallel as now.".into(),
    };
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_798_380_000_000.0;
    const HOUR: f64 = 3_600_000.0;
    const A: &str = "00000000-0000-4000-8000-00000000000a";
    const B: &str = "00000000-0000-4000-8000-00000000000b";

    fn profile() -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("quota-notice-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn advice(claude: Value, codex: Value) -> Value {
        json!({ "format": "work-advice/v1", "providers": { "claude": { "advice": claude }, "codex": { "advice": codex } } })
    }

    fn put(profile: &Path, work: &Value, now: f64) {
        let before = crate::live::read_json(&profile.join(FILE)).unwrap_or(Value::Null);
        std::fs::write(profile.join(FILE), keep(work, &before, now).to_string()).unwrap();
    }

    fn pace() -> Value {
        json!({ "mode": "pace", "targetUnitsPerHour": 1.0, "knownResetAt": null, "promotion": null })
    }

    #[test]
    fn a_conversation_hears_each_change_once() {
        let p = profile();
        let from = |id: &str| json!({ "session_id": id });
        let tell = |id: &str, now: f64| tell_at(&p, &from(id), now, Duration::ZERO);
        assert_eq!(tell(A, NOW), None, "no advice yet");
        put(&p, &advice(pace(), pace()), NOW);
        assert_eq!(tell(A, NOW), None, "nothing out of the ordinary");

        let reset = json!({ "mode": "burn", "until": js::iso(NOW + 9.0 * HOUR), "knownResetAt": js::iso(NOW + 9.0 * HOUR) });
        let mut half = pace();
        half["promotion"] = json!({ "until": js::iso(NOW + 180.0 * HOUR), "factor": 2 });
        put(&p, &advice(half.clone(), reset.clone()), NOW);
        assert_eq!(tell_at(&p, &json!({ "session_id": A, "agent_id": "sub" }), NOW, Duration::ZERO), None, "a subagent");
        let text = tell(A, NOW).unwrap();
        let at = js::iso(NOW + 9.0 * HOUR)[..16].replace('T', " ");
        assert!(text.contains(&format!("- Codex (GPT): Everyone's usage is reset by {at} UTC (about 9 hours from now)")), "{text}");
        assert!(text.contains("- Claude: A promotion makes its usage limits 2 times the usual until") && text.contains("(about 8 days from now)"), "{text}");
        assert_eq!(tell(A, NOW), None, "once");
        let mut moved = half.clone();
        moved["targetUnitsPerHour"] = json!(3.0);
        put(&p, &advice(moved, reset), NOW + HOUR);
        assert_eq!(tell(A, NOW + HOUR), None, "a target moves all the time");
        assert!(tell(B, NOW + HOUR).is_some(), "each conversation");

        // The reset is over: only the provider that changed, and only to those who heard of it.
        assert_eq!(tell(B, NOW + 9.0 * HOUR), None, "the advice is too old");
        put(&p, &advice(half.clone(), json!({ "mode": "unknown" })), NOW + 8.9 * HOUR);
        assert_eq!(tell(A, NOW + 9.0 * HOUR), None, "just over; the next pass knows more");
        put(&p, &advice(half, pace()), NOW + 10.0 * HOUR);
        // Told a moment ago, but the end of a reset does not wait.
        let text = tell_at(&p, &from(A), NOW + 10.0 * HOUR, GAP).unwrap();
        assert!(text.contains("- Codex (GPT): The announced reset is no longer ahead: keep to its pace again. On pace.") && !text.contains("Claude:"), "{text}");
        assert_eq!(std::fs::read_dir(p.join(TOLD)).unwrap().count(), 2, "one file for each conversation");
        std::fs::remove_dir_all(p).unwrap();
    }

    fn using(target: f64, spare: f64) -> Value {
        json!({ "mode": "pace", "targetUnitsPerHour": target, "spareUnitsPerHour": spare, "conservativeSpareUnitsPerHour": spare })
    }

    #[test]
    fn use_off_the_pace_is_told_with_what_to_do() {
        let p = profile();
        let tell = |id: &str, now: f64| tell_at(&p, &json!({ "session_id": id }), now, Duration::ZERO);
        // As the pool read on 2026-12-28: 47% and 52% of the target.
        put(&p, &advice(using(1.279195, 0.672965), using(0.4176, 0.19901)), NOW);
        let text = tell(A, NOW).unwrap();
        assert!(text.contains("- Claude: Under pace: all conversations together use 47% of its target pace") && text.contains("about 2.1 times as much"), "{text}");
        assert!(text.contains("- Codex (GPT): Under pace") && text.contains("about 1.9 times as much") && text.contains(MORE), "{text}");
        put(&p, &advice(using(1.0, 0.45), using(1.0, 0.45)), NOW + HOUR);
        assert_eq!(tell(A, NOW + HOUR), None, "a number moves all the time");

        put(&p, &advice(using(1.0, 0.45), using(1.0, 0.0)), NOW + 6.0 * HOUR);
        let text = tell(A, NOW + 6.0 * HOUR).unwrap();
        assert!(text.contains("- Claude: Still under pace") && text.contains("- Codex (GPT): On pace."), "{text}");
        put(&p, &advice(using(1.0, -1.0), json!({ "mode": "idle" })), NOW + 7.0 * HOUR);
        let text = tell(A, NOW + 7.0 * HOUR).unwrap();
        assert!(text.contains("- Claude: Over pace: all conversations together use 200%") && text.contains("about 0.5 times as much"), "{text}");
        assert!(text.contains("- Codex (GPT): Its quota is short.") && !text.contains(MORE), "{text}");
        std::fs::remove_dir_all(p).unwrap();
    }

    #[test]
    fn use_near_a_bound_does_not_waver() {
        assert_eq!((level(0.74, None), level(0.76, None), level(0.89, Some("under")), level(0.91, Some("under"))), (Some("under"), None, Some("under"), None));
        assert_eq!((level(1.26, None), level(1.24, None), level(1.11, Some("over")), level(1.09, Some("over"))), (Some("over"), None, Some("over"), None));
        assert_eq!(level(1.3, Some("under")), Some("over"));
        assert_eq!((share(&using(0.0, 0.0)), share(&pace())), (None, None), "no target, or no reading of use");
    }

    #[test]
    fn a_reset_is_told_at_once_and_a_gap_in_the_advice_is_not_news() {
        let p = profile();
        let tell = |now: f64| tell_at(&p, &json!({ "session_id": A }), now, GAP);
        put(&p, &advice(pace(), using(1.0, 0.5)), NOW);
        assert!(tell(NOW).unwrap().contains("- Codex (GPT): Under pace"));
        // Everything else waits until an hour has passed since the last note.
        put(&p, &advice(json!({ "mode": "idle" }), using(1.0, 0.5)), NOW + 60_000.0);
        assert_eq!(tell(NOW + 60_000.0), None);
        let reset = json!({ "mode": "burn", "knownResetAt": js::iso(NOW + 3.0 * HOUR) });
        put(&p, &advice(pace(), reset), NOW + 120_000.0);
        assert!(tell(NOW + 120_000.0).unwrap().contains("- Codex (GPT): Everyone's usage is reset by"));
        put(&p, &advice(pace(), json!({ "mode": "unknown" })), NOW + 180_000.0);
        assert_eq!(tell(NOW + 180_000.0), None, "no advice says nothing about the reset");
        put(&p, &advice(pace(), using(1.0, 0.6)), NOW + 240_000.0);
        let text = tell(NOW + 240_000.0).unwrap();
        assert!(text.contains("The announced reset is no longer ahead: keep to its pace again. Under pace"), "{text}");
        std::fs::remove_dir_all(p).unwrap();
    }

    #[test]
    fn claudes_hook_is_added_once_and_only_it_is_taken_out() {
        let (p, claude) = (profile(), profile());
        let file = claude.join("settings.json");
        let read = || crate::live::read_json(&file).unwrap();
        let user = json!({ "model": "opus", "hooks": { "PostToolUse": [{ "matcher": "Edit", "hooks": [{ "type": "command", "command": "fmt" }] }] } });
        std::fs::write(&file, user.to_string()).unwrap();
        add(&p, &claude).unwrap();
        let now = read();
        assert_eq!(now["hooks"]["PostToolUse"][0], user["hooks"]["PostToolUse"][0]);
        assert!(now["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"].as_str().unwrap().contains("/bridge-hook."), "{now}");
        remove(&p, &claude);
        assert_eq!(read(), user);

        // One the user took out stays out; one of the user's own stays in.
        add(&p, &claude).unwrap();
        std::fs::write(&file, "{}").unwrap();
        add(&p, &claude).unwrap();
        assert_eq!(read(), json!({}));
        std::fs::remove_file(p.join(HOOK)).unwrap();
        let own = json!({ "hooks": { "PostToolUse": [{ "hooks": [{ "type": "command", "command": "C:/x/bridge-hook.cmd" }] }] } });
        std::fs::write(&file, own.to_string()).unwrap();
        add(&p, &claude).unwrap();
        remove(&p, &claude);
        assert_eq!(read(), own);
        std::fs::remove_file(p.join(HOOK)).ok();
        std::fs::write(&file, r#"{"hooks":[]}"#).unwrap();
        assert!(add(&p, &claude).is_err() && !p.join(HOOK).exists());
        for d in [p, claude] { std::fs::remove_dir_all(d).unwrap(); }
    }

    #[test]
    fn parallel_hooks_tell_it_once() {
        let p = profile();
        put(&p, &advice(json!({ "mode": "idle" }), pace()), NOW);
        let told = std::thread::scope(|s| {
            let hooks: Vec<_> = (0..8).map(|_| s.spawn(|| tell_at(&p, &json!({ "session_id": A }), NOW, GAP))).collect();
            hooks.into_iter().filter_map(|h| h.join().unwrap()).collect::<Vec<_>>()
        });
        assert_eq!(told.len(), 1);
        assert!(told[0].contains("- Claude: Its quota is short."), "{}", told[0]);
        std::fs::remove_dir_all(p).unwrap();
    }
}
