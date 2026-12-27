//! Usage promotions: for a while, what an account uses counts for less against its limits
//! ("2x usage over the holidays"). The owner records them; nothing here guesses one.
//!
//! Every quota unit stays a normal-rate unit. While a promotion of factor 2 runs, a percent of a
//! window is worth twice the units: a measured increase counts double, so demand reads the same
//! before, during and after it, and an account's weight is doubled, so the quota left does too.
//! When it ends, what is still left is worth its usual amount again; the simulations lose the
//! difference then, which is why the forecast has the quota used before that.

use super::*;

/// The furthest ahead a promotion may end.
pub const MAX_AHEAD_MS: f64 = 90.0 * 24.0 * HOUR;
/// The largest factor taken for a promotion rather than a slip of the pen.
pub const MAX_FACTOR: f64 = 10.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Promotion {
    pub id: String,
    pub provider: String,
    pub from: f64,
    pub until: f64,
    /// How many times the usual use the limits hold while it runs.
    pub factor: f64,
    pub added_at: f64,
    pub note: Option<String>,
}

impl Promotion {
    pub fn to_value(&self) -> Value {
        json!({ "id": self.id, "provider": self.provider, "from": js::iso(self.from), "until": js::iso(self.until),
            "factor": js::number_value(self.factor), "addedAt": js::iso(self.added_at), "note": self.note })
    }

    fn read(v: &Value) -> Option<Promotion> {
        let time = |k: &str| Some(js::date_parse_value(Some(v.get(k)?))).filter(|t| t.is_finite());
        Some(Promotion {
            id: v["id"].as_str()?.into(),
            provider: v["provider"].as_str().filter(|p| providers::provider(p).is_some())?.into(),
            from: time("from")?,
            until: time("until")?,
            factor: valid_factor(v.get("factor"))?,
            added_at: time("addedAt")?,
            note: v["note"].as_str().map(str::to_string),
        }).filter(|p| p.from < p.until)
    }

    pub fn status(&self, now: f64) -> &'static str {
        if now < self.from { "ahead" } else if now < self.until { "running" } else { "ended" }
    }
}

fn valid_factor(v: Option<&Value>) -> Option<f64> {
    js::finite(v).filter(|f| *f > 1.0 && *f <= MAX_FACTOR)
}

fn sort(list: &mut [Promotion]) {
    list.sort_by(|a, b| a.from.total_cmp(&b.from).then_with(|| a.id.cmp(&b.id)));
}

/// The recorded list, in time order; an entry that does not read is left out.
pub fn list(doc: &Value) -> Vec<Promotion> {
    let mut out: Vec<_> = js::values(doc.get("promotions")).into_iter().filter_map(Promotion::read).collect();
    sort(&mut out);
    out
}

pub fn document(list: &[Promotion]) -> Value {
    json!({ "format": "usage-promotions/v1", "promotions": list.iter().map(Promotion::to_value).collect::<Vec<_>>() })
}

/// Checks `{ provider, from, until, factor, note? }`. Both times need their offset from UTC. They
/// may be past: usage measured under a promotion is read with it as long as it is in the record.
pub fn entry(input: &Value, now: f64) -> Result<Promotion, String> {
    let provider = input["provider"].as_str().filter(|p| providers::provider(p).is_some()).ok_or("provider must be claude or codex")?;
    let time = |k: &str| known::zoned(&input[k]).ok_or(format!("{k} must be a date and time with its UTC offset, such as 2027-01-03T16:00:00-08:00"));
    let (from, until) = (time("from")?, time("until")?);
    if until <= from { return Err("until must be after from".into()); }
    if until > now + MAX_AHEAD_MS { return Err("until must be within 90 days".into()); }
    let factor = valid_factor(input.get("factor")).ok_or("factor must be a number above 1 and at most 10, such as 2 for double usage")?;
    Ok(Promotion { id: format!("{provider}@{}", js::iso(from)), provider: provider.into(), from, until, factor, added_at: now, note: known::note(input)? })
}

/// The list with `new` added. One recorded with the same start is replaced, so a promotion that
/// ends early or is extended is recorded again with its new end. Two may not run at once.
pub fn add(mut list: Vec<Promotion>, mut new: Promotion) -> Result<Vec<Promotion>, String> {
    if let Some(i) = list.iter().position(|p| p.id == new.id) { new.added_at = list.remove(i).added_at; }
    if let Some(p) = list.iter().find(|p| p.provider == new.provider && p.from < new.until && new.from < p.until) {
        return Err(format!("it overlaps the one from {} to {}; remove that one first", js::iso(p.from), js::iso(p.until)));
    }
    list.push(new);
    sort(&mut list);
    Ok(list)
}

/// What a percent of a provider's quota is worth at `at`, as a multiple of its usual units.
pub fn factor(list: &[Promotion], provider: &str, at: f64) -> f64 {
    list.iter().find(|p| p.provider == provider && p.from <= at && at < p.until).map_or(1.0, |p| p.factor)
}

/// The changes of [`factor`] after `now`, soonest first, each as a multiple of the one before.
pub(super) fn changes(list: &[Promotion], provider: &str, now: f64) -> Vec<(f64, f64)> {
    let mut times: Vec<f64> = list.iter().filter(|p| p.provider == provider).flat_map(|p| [p.from, p.until]).filter(|t| *t > now).collect();
    times.sort_by(f64::total_cmp);
    times.dedup();
    let mut before = factor(list, provider, now);
    times.into_iter().filter_map(|t| {
        let after = factor(list, provider, t);
        let change = after / before;
        before = after;
        (change != 1.0).then_some((t, change))
    }).collect()
}

/// The promotion a provider's published forecast has running at `now`.
pub fn current(provider: &Value, now: f64) -> Option<&Value> {
    let time = |p: &Value, k| js::date_parse_value(p.get(k));
    js::values(provider.get("promotions")).into_iter().find(|p| time(p, "from") <= now && now < time(p, "until"))
}

/// Lists those running or ahead on their providers in a built forecast.
pub(super) fn publish(doc: &mut Value, list: &[Promotion], now: f64) {
    for p in list.iter().filter(|p| p.until > now) {
        let Some(f) = doc["providers"].get_mut(&p.provider).and_then(Value::as_object_mut) else { continue };
        let mut row = p.to_value();
        row["status"] = json!(p.status(now));
        f.entry("promotions").or_insert_with(|| json!([])).as_array_mut().unwrap().push(row);
    }
}
