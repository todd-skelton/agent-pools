//! Owner-only page for what a provider announced: resets of everyone's usage, and usage
//! promotions. It lists what is recorded, with a form to add one of each.
use std::path::Path;
use corten::{axum::http::StatusCode, prelude::*};
use pool_core::js;
use serde_json::{Value, json};
use crate::{app::url, known_resets::{self, Refusal}, promotions, tailnet::Owner, watch::{Shared, now_ms}};
use crate::ui::button::{Button, ButtonSize, ButtonVariant};
use crate::ui::card::{Card, CardContent, CardHeader};
use crate::ui::input::Input;
use super::{fmt::Zone, views::{Dash, Header}};

/// The zones announcements are made in: value, label, standard hours from UTC (`None`: UTC).
const ZONES: [(&str, &str, Option<i32>); 5] = [
    ("pacific", "Pacific (PST/PDT)", Some(-8)),
    ("mountain", "Mountain", Some(-7)),
    ("central", "Central", Some(-6)),
    ("eastern", "Eastern", Some(-5)),
    ("utc", "UTC", None),
];

fn fail(status: StatusCode, message: &str) -> corten::Error {
    corten::Error::new(message.to_owned()).with_status(status)
}

fn writer(shadow: &Shared) -> corten::Result<&std::sync::Arc<crate::writer::Copy>> {
    let copy = shadow.copy.get().ok_or_else(|| fail(StatusCode::NOT_FOUND, "This dashboard is read-only"))?;
    if copy.closing() { return Err(fail(StatusCode::SERVICE_UNAVAILABLE, "Service stopping")); }
    Ok(copy)
}

/// A `datetime-local` value in a zone, as an instant.
pub fn instant(local: &str, zone: &str) -> Option<f64> {
    let l = js::date_parse(&format!("{}:00Z", local.get(..16)?))?;
    let hours = 3_600_000.0;
    match ZONES.iter().find(|z| z.0 == zone)?.2 {
        None => Some(l),
        Some(standard) => {
            let z = Zone { standard };
            Some(l - f64::from(z.offset_hours(l - f64::from(standard) * hours)) * hours)
        }
    }
}

#[derive(serde::Deserialize)]
pub struct AddInput { provider: String, at: String, zone: String, #[serde(default)] note: String }

#[derive(serde::Deserialize)]
pub struct PromotionInput { provider: String, from: String, until: String, zone: String, factor: String, #[serde(default)] note: String }

#[derive(serde::Deserialize)]
pub struct RemoveInput { id: String }

pub async fn page(req: Req, State(shadow): State<Shared>, _owner: Caller<Owner>) -> HtmlResult {
    show(req, &shadow, None).await
}

pub async fn add(req: Req, State(shadow): State<Shared>, _owner: Caller<Owner>, Form(f): Form<AddInput>) -> HtmlResult {
    let at = instant(&f.at, &f.zone).map(js::iso).unwrap_or_default();
    write(req, &shadow, json!({ "provider": f.provider, "at": at, "note": f.note }), record_reset).await
}

pub async fn remove(req: Req, State(shadow): State<Shared>, _owner: Caller<Owner>, Form(f): Form<RemoveInput>) -> HtmlResult {
    write(req, &shadow, json!({ "id": f.id, "remove": true }), record_reset).await
}

pub async fn promotion_add(req: Req, State(shadow): State<Shared>, _owner: Caller<Owner>, Form(f): Form<PromotionInput>) -> HtmlResult {
    let time = |local: &str| instant(local, &f.zone).map(js::iso).unwrap_or_default();
    let factor = f.factor.trim().parse::<f64>().ok();
    write(req, &shadow, json!({ "provider": f.provider, "from": time(&f.from), "until": time(&f.until), "factor": factor, "note": f.note }), record_promotion).await
}

pub async fn promotion_remove(req: Req, State(shadow): State<Shared>, _owner: Caller<Owner>, Form(f): Form<RemoveInput>) -> HtmlResult {
    write(req, &shadow, json!({ "id": f.id, "remove": true }), record_promotion).await
}

type Record = fn(&Path, &Value, f64) -> Result<(), Refusal>;

fn record_reset(root: &Path, input: &Value, now: f64) -> Result<(), Refusal> {
    known_resets::write(root, input, now).map(drop)
}

fn record_promotion(root: &Path, input: &Value, now: f64) -> Result<(), Refusal> {
    promotions::write(root, input, now).map(drop)
}

async fn write(req: Req, shadow: &Shared, input: Value, record: Record) -> HtmlResult {
    let copy = writer(shadow)?;
    let root = copy.io.root.clone();
    let done = tokio::task::spawn_blocking(move || record(&root, &input, now_ms())).await
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    match done {
        Ok(()) => {
            // The next cycle rebuilds the forecast with it.
            copy.trigger.request();
            req.redirect(&url::KnownResets)
        }
        Err(Refusal::Invalid(m)) => show(req, shadow, Some(m)).await,
        Err(Refusal::Io(m)) => Err(fail(StatusCode::INTERNAL_SERVER_ERROR, &m)),
    }
}

/// One recorded entry, with its button to take it off.
struct Row<'a> { title: String, status: &'static str, id: &'a str, note: Option<&'a str> }

#[component]
fn Recorded<'a>(r: &'a Row<'a>) -> impl Render {
    html! {
        <p>
            <strong>{&r.title}</strong>" ("{r.status}")"
            if let Some(note) = r.note { " "{note} }
            " "
            <input type="hidden" name="id" value={r.id}>
            <Button variant={ButtonVariant::Outline} size={ButtonSize::Sm}><button type="submit">"Remove"</button></Button>
        </p>
    }
}

async fn show(req: Req, shadow: &Shared, problem: Option<String>) -> HtmlResult {
    let root = &writer(shadow)?.io.root;
    let unread = |e: String| fail(StatusCode::INTERNAL_SERVER_ERROR, &e);
    let list = known_resets::read(root).map_err(unread)?;
    let promotions = promotions::read(root).map_err(unread)?;
    let d = super::load(shadow).await?;
    let c = d.ctx();
    let (fresh, bad) = c.freshness();
    let header = Header { count: c.attention_count(&c.attention_items()), fresh, bad, finish: d.signin.clone() };
    let now = now_ms();
    let time = |t: f64| c.dt(Some(&json!(js::iso(t))));
    let rows: Vec<Row> = list.iter().map(|r| Row {
        title: format!("{} {}", c.pname(&r.provider), time(r.at)), status: c.known_reset_status(r, now), id: &r.id, note: r.note.as_deref(),
    }).collect();
    let running: Vec<Row> = promotions.iter().map(|p| Row {
        title: format!("{} {}x, {} to {}", c.pname(&p.provider), p.factor, time(p.from), time(p.until)), status: p.status(now), id: &p.id, note: p.note.as_deref(),
    }).collect();
    req.page(html! {
        <Dash req={&req} title="Known resets and promotions" header={&header} writable={true} service={d.service}>
            if let Some(m) = &problem { <p role="alert">"Not saved: "{m}</p> }
            <Card>
                <CardHeader><h2>"Known resets"</h2></CardHeader>
                <CardContent>
                    <p>"When a provider announces that it will reset everyone's usage, record it here. Quota left at that time is lost, so the forecast then recommends using it first."</p>
                    if rows.is_empty() { <p>"None recorded."</p> }
                    for r in &rows {
                        <form method="post" action={url::KnownResetRemove}><Recorded r={r} /></form>
                    }
                    <h3>"Add one"</h3>
                    <form method="post" action={url::KnownResets}>
                        <p><label>"Provider "<select name="provider"><option value="codex">"Codex"</option><option value="claude">"Claude"</option></select></label></p>
                        <p><label>"Latest time announced "<Input><input type="datetime-local" name="at" required></Input></label></p>
                        <p><label>"Time zone "<select name="zone">for z in ZONES { <option value={z.0}>{z.1}</option> }</select></label></p>
                        <p><label>"Note (optional) "<Input><input name="note" maxlength="200" autocomplete="off"></Input></label></p>
                        <Button variant={ButtonVariant::Primary} size={ButtonSize::Md}><button type="submit">"Add"</button></Button>
                    </form>
                </CardContent>
            </Card>
            <Card>
                <CardHeader><h2>"Promotions"</h2></CardHeader>
                <CardContent>
                    <p>"When a provider gives more usage for a while, record it here with the time it started. The forecast then reads what was used at its usual rate, and has the extra quota used before the promotion ends. If it ends early, add it again with the same start and the new end."</p>
                    if running.is_empty() { <p>"None recorded."</p> }
                    for r in &running {
                        <form method="post" action={url::PromotionRemove}><Recorded r={r} /></form>
                    }
                    <h3>"Add one"</h3>
                    <form method="post" action={url::PromotionAdd}>
                        <p><label>"Provider "<select name="provider"><option value="claude">"Claude"</option><option value="codex">"Codex"</option></select></label></p>
                        <p><label>"Started or starts "<Input><input type="datetime-local" name="from" required></Input></label></p>
                        <p><label>"Ends "<Input><input type="datetime-local" name="until" required></Input></label></p>
                        <p><label>"Time zone "<select name="zone">for z in ZONES { <option value={z.0}>{z.1}</option> }</select></label></p>
                        <p><label>"Times the usual usage "<Input><input type="number" name="factor" value="2" min="1.1" max="10" step="0.1" required></Input></label></p>
                        <p><label>"Note (optional) "<Input><input name="note" maxlength="200" autocomplete="off"></Input></label></p>
                        <Button variant={ButtonVariant::Primary} size={ButtonSize::Md}><button type="submit">"Add"</button></Button>
                    </form>
                </CardContent>
            </Card>
        </Dash>
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_time_is_read_in_its_zone_with_daylight_saving() {
        let iso = |l, z| instant(l, z).map(js::iso);
        assert_eq!(iso("2026-12-26T16:00", "pacific").as_deref(), Some("2026-12-27T00:00:00.000Z"));
        assert_eq!(iso("2026-07-01T16:00", "pacific").as_deref(), Some("2026-07-01T23:00:00.000Z"));
        assert_eq!(iso("2026-12-26T16:00", "utc").as_deref(), Some("2026-12-26T16:00:00.000Z"));
        assert_eq!(iso("", "pacific"), None);
        assert_eq!(iso("2026-12-26T16:00", "mars"), None);
    }
}
