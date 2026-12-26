//! Announced provider-wide resets: "everyone's usage is reset tomorrow by 4 pm". The owner
//! records them; nothing here guesses one. Quota left at that moment is lost, so the forecast
//! recommends using it first, and a banked reset is not spent shortly before a free one.

use super::*;

/// How close a known reset is when quota is simply used as fast as useful work allows, a
/// shortage before it no longer calls for saving, and banked resets that outlive it are held.
pub const NEAR_MS: f64 = 24.0 * HOUR;
/// The furthest ahead one may be recorded.
pub const MAX_AHEAD_MS: f64 = 35.0 * 24.0 * HOUR;
/// How long one stays listed after its time.
const KEEP_MS: f64 = 7.0 * 24.0 * HOUR;
/// A fall in used percent that no rounding explains.
const FELL_PERCENT: f64 = 5.0;

#[derive(Clone, Debug, PartialEq)]
pub struct KnownReset {
    pub id: String,
    pub provider: String,
    /// The latest time it was announced for.
    pub at: f64,
    pub added_at: f64,
    pub note: Option<String>,
}

impl KnownReset {
    pub fn to_value(&self) -> Value {
        json!({ "id": self.id, "provider": self.provider, "at": js::iso(self.at), "addedAt": js::iso(self.added_at), "note": self.note })
    }

    fn read(v: &Value) -> Option<KnownReset> {
        let time = |k: &str| Some(js::date_parse_value(Some(v.get(k)?))).filter(|t| t.is_finite());
        Some(KnownReset {
            id: v["id"].as_str()?.into(),
            provider: v["provider"].as_str().filter(|p| providers::provider(p).is_some())?.into(),
            at: time("at")?,
            added_at: time("addedAt")?,
            note: v["note"].as_str().map(str::to_string),
        })
    }
}

/// The recorded list, in time order; an entry that does not read is left out.
pub fn list(doc: &Value) -> Vec<KnownReset> {
    let mut out: Vec<_> = js::values(doc.get("resets")).into_iter().filter_map(KnownReset::read).collect();
    out.sort_by(|a, b| a.at.total_cmp(&b.at).then_with(|| a.id.cmp(&b.id)));
    out
}

pub fn document(list: &[KnownReset]) -> Value {
    json!({ "format": "known-resets/v1", "resets": list.iter().map(KnownReset::to_value).collect::<Vec<_>>() })
}

/// Checks `{ provider, at, note? }`. `at` needs its offset from UTC, so nobody's zone is guessed.
pub fn entry(input: &Value, now: f64) -> Result<KnownReset, String> {
    let provider = input["provider"].as_str().filter(|p| providers::provider(p).is_some()).ok_or("provider must be claude or codex")?;
    let at = zoned(&input["at"]).ok_or("at must be a date and time with its UTC offset, such as 2026-12-26T16:00:00-08:00")?;
    if at <= now { return Err("at must be in the future".into()); }
    if at > now + MAX_AHEAD_MS { return Err("at must be within 35 days".into()); }
    Ok(KnownReset { id: format!("{provider}@{}", js::iso(at)), provider: provider.into(), at, added_at: now, note: note(input)? })
}

/// A date and time that carries its offset from UTC.
pub(super) fn zoned(v: &Value) -> Option<f64> {
    let text = v.as_str()?.trim();
    let zoned = text.ends_with('Z') || text.len() > 19 && text.is_char_boundary(16) && text[16..].contains(['+', '-']);
    js::date_parse(text).filter(|t| zoned && t.is_finite())
}

pub(super) fn note(input: &Value) -> Result<Option<String>, String> {
    match input.get("note") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.chars().count() <= 200 => Ok(Some(s.trim().to_string()).filter(|s| !s.is_empty())),
        Some(_) => Err("note must be text of at most 200 characters".into()),
    }
}

/// The list with `new` added. One already recorded for that time keeps when it was added.
pub fn add(mut list: Vec<KnownReset>, mut new: KnownReset, now: f64) -> Vec<KnownReset> {
    list.retain(|r| r.at > now - KEEP_MS);
    if let Some(i) = list.iter().position(|r| r.id == new.id) { new.added_at = list.remove(i).added_at; }
    list.push(new);
    list.sort_by(|a, b| a.at.total_cmp(&b.at).then_with(|| a.id.cmp(&b.id)));
    list
}

/// When the reset landed early ("by 4 pm" may be noon), else `None`: in its last 24 hours, most
/// running weekly windows started again before they were due. One account doing so is its own
/// banked reset, not everyone's. Without this the fresh quota would be burned until `at`.
fn landed(r: &KnownReset, samples: &[Value], now: f64) -> Option<f64> {
    let from = r.added_at.max(r.at - NEAR_MS);
    let mut last: HashMap<&str, (f64, f64, f64)> = HashMap::new();
    let mut running: HashSet<&str> = HashSet::new();
    let mut restarted: HashMap<&str, f64> = HashMap::new();
    for s in samples.iter().filter(|s| s["provider"] == r.provider.as_str() && is_main_window(s)) {
        let at = js::date_parse_value(s.get("at"));
        let (Some(id), Some(used), Some(reset)) = (s["accountId"].as_str(), js::finite(s.get("used")), js::finite(s.get("resetAt"))) else { continue };
        if !at.is_finite() || at > now.min(r.at) { continue; }
        let period = js::finite(s.get("durationSeconds")).map_or(WEEK_SECONDS * 1000.0, |d| d * 1000.0);
        if let Some((prev_at, prev_used, prev_reset)) = last.insert(id, (at, used, reset)) {
            // An unused first-use window has no clock yet: its reset floats a period ahead.
            let ran = prev_used > 0.0 || prev_reset - prev_at < period - RESET_JITTER_MS;
            if at > from && ran && prev_reset > at + RESET_JITTER_MS {
                running.insert(id);
                if prev_used - used >= FELL_PERCENT || reset - prev_reset > RESET_JITTER_MS { restarted.entry(id).or_insert(at); }
            }
        }
    }
    // An account without a new reading since is still running on its old window.
    running.extend(last.iter().filter(|(_, (_, used, reset))| *used > 0.0 && *reset > now).map(|(id, _)| *id));
    (!restarted.is_empty() && restarted.len() * 2 > running.len()).then(|| restarted.values().copied().fold(INF, f64::min))
}

/// Splits the list into those still ahead at `now` and those that landed early.
pub(super) fn split(list: &[KnownReset], samples: &[Value], now: f64) -> (Vec<KnownReset>, Vec<(KnownReset, f64)>) {
    let (mut ahead, mut done) = (Vec::new(), Vec::new());
    for r in list.iter().filter(|r| r.at > now) {
        match landed(r, samples, now) {
            Some(at) => done.push((r.clone(), at)),
            None => ahead.push(r.clone()),
        }
    }
    (ahead, done)
}

/// Lists them on their providers in a built forecast.
pub(super) fn publish(doc: &mut Value, ahead: &[KnownReset], done: &[(KnownReset, f64)]) {
    let rows = ahead.iter().map(|r| (r, None)).chain(done.iter().map(|(r, at)| (r, Some(*at))));
    for (r, landed_at) in rows {
        let Some(f) = doc["providers"].get_mut(&r.provider).and_then(Value::as_object_mut) else { continue };
        let mut row = r.to_value();
        row["status"] = json!(if landed_at.is_some() { "landed" } else { "ahead" });
        if let Some(at) = landed_at { row["landedAt"] = json!(js::iso(at)); }
        f.entry("knownResets").or_insert_with(|| json!([])).as_array_mut().unwrap().push(row);
    }
}

/// The provider's next known reset in a published forecast, whatever its age: a time the owner
/// recorded does not go stale with the readings.
pub fn next(forecast: Option<&Value>, provider: &str, now: f64) -> Option<f64> {
    js::values(js::get(js::get(js::get(forecast, "providers"), provider), "knownResets"))
        .into_iter()
        .filter(|r| r["status"] == "ahead")
        .map(|r| js::date_parse_value(r.get("at")))
        .filter(|t| *t > now)
        .reduce(f64::min)
}

/// Whether a banked reset expiring at `expiry` waits at `now` for the free one at `known`.
pub fn holds(known: Option<f64>, expiry: f64, now: f64) -> bool {
    known.is_some_and(|k| k > now && k - now <= NEAR_MS && expiry > k)
}

/// While the plan is to burn a provider's quota before its known reset, dispatchers are sent
/// there with every step, without waiting for the balance to ramp.
pub(super) fn favor(doc: &mut Value, now: f64) {
    let burning: Vec<(String, f64)> = doc["providers"].as_object().into_iter().flatten().filter_map(|(p, f)| {
        let until = next(Some(doc), p, now)?;
        let burn = js::values(f["guidance"]["recommended"].get("segments")).into_iter().any(|s| {
            s["uncapped"] == true && js::date_parse_value(s.get("from")) <= now && js::date_parse_value(s.get("until")) == until
        });
        (burn && f["stale"] != true && matches!(f["state"].as_str(), Some("normal" | "spend"))).then(|| (p.clone(), until))
    }).collect();
    let [(provider, until)] = burning.as_slice() else { return };
    let steps = doc["balance"]["maxSteps"].as_f64().unwrap_or(0.0).floor() as u64;
    if steps == 0 || doc["balance"].get("withoutResetDispatch").is_some() { return; }
    let base = doc["balance"].clone();
    let b = &mut doc["balance"];
    b["withoutResetDispatch"] = base;
    b["toward"] = json!(provider);
    b["target"] = json!(provider);
    b["steps"] = json!(steps);
    b["reason"] = json!(format!("known-{provider}-reset"));
    b["until"] = json!(js::iso(*until));
    if js::date_parse_value(doc.get("staleAfter")) > *until { doc["staleAfter"] = json!(js::iso(*until)); }
    doc["decision"]["balance"]["toward"] = json!(provider);
    doc["decision"]["balance"]["steps"] = json!(steps);
    doc["decision"]["knownReset"] = json!({ "provider": provider, "at": js::iso(*until) });
    doc["decisionDigest"] = json!(js::digest(&doc["decision"]));
}
