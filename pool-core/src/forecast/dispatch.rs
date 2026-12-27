use super::*;
use crate::routing::{live_reset_expiry, reset_dispatch_ready};

/// At most one holder at a time. A reset credit belongs to its account, not to
/// the provider as a whole. Never interpret a future grant or a scheduled
/// redemption as headroom for a request.
pub(super) fn apply(doc: &mut Value, accounts: &[Value], now: f64) {
    let f = &doc["providers"]["codex"];
    let g = &f["guidance"];
    let risk = g["currentPolicy"]["creditsLapsing"].as_f64().unwrap_or(0.0);
    if g["creditsModeled"] != true || risk < 1.0 || f["state"] == "unknown" || f["stale"] == true {
        return;
    }

    let active_segment = js::values(g["recommended"].get("segments"))
        .into_iter()
        .find(|s| {
            js::date_parse_value(s.get("from")) <= now
                && now < js::date_parse_value(s.get("until"))
                && s["unitsPerHour"].as_f64().is_some_and(|r| r > 0.0)
        });
    let horizon = now + doc["config"]["planWindowDays"].as_f64().unwrap_or(0.0) * 24.0 * HOUR;
    // Guidance plans on with a stale account's last reading; this can spend a credit, so it waits
    // until every account is read again.
    let all_read = !accounts.iter().any(|a| a["provider"] == "codex" && a["disabled"] != true && (a["usageStale"] == true || a["status"] == "unknown"));
    let choice = active_segment.filter(|_| all_read).and_then(|segment| {
        let segment_end = js::date_parse_value(segment.get("until"));
        js::values(g.get("accounts"))
            .into_iter()
            .filter_map(|row| {
                let id = row["accountId"].as_str()?;
                if row["action"] != "drain-now"
                    || row["baselineLapses"].as_u64()? <= row["recommendedLapses"].as_u64()?
                {
                    return None;
                }
                let a = accounts
                    .iter()
                    .find(|a| a["provider"] == "codex" && a["id"] == id && reset_dispatch_ready(a))?;
                let expiry = live_reset_expiry(a)?;
                let deadline = js::date_parse_value(row.get("deadline"));
                let modeled_expiry = js::date_parse_value(row["credits"].get(0)?.get("expiresAt"));
                if expiry != modeled_expiry
                    || !deadline.is_finite()
                    || !(now < expiry && expiry <= horizon)
                {
                    return None;
                }
                // Forecast events name hourly buckets. Even a redemption in the
                // current bucket can still need real work before the account is out.
                let until = expiry.min(deadline + HOUR).min(segment_end);
                (now < until).then_some((expiry, until, id))
            })
            .min_by(|a, b| {
                a.0.total_cmp(&b.0)
                    .then_with(|| a.1.total_cmp(&b.1))
                    .then_with(|| a.2.cmp(b.2))
            })
    });
    let Some((expiry, until, id)) = choice else {
        doc["providers"]["codex"]["resetDispatch"] =
            json!({"action":"report-lapse-risk","baselineLapses":risk});
        return;
    };
    let id = id.to_owned();
    let action = json!({
        "action":"route-eligible-work","accountId":id,"until":js::iso(until),
        "creditExpiresAt":js::iso(expiry),"baselineLapses":risk,"mode":doc["mode"]
    });
    doc["providers"]["codex"]["resetDispatch"] = action;

    // Preserve the ordinary balance's dwell/ramp history. Existing dispatchers
    // already validate freshness, shadow mode, admission and the eligible rows.
    let steps = doc["balance"]["maxSteps"]
        .as_f64()
        .unwrap_or(0.0)
        .min(4.0)
        .floor() as u64;
    if steps == 0
        || !["codex", "claude"].iter().all(|p| {
            let p = &doc["providers"][p];
            matches!(p["state"].as_str(), Some("normal" | "conserve" | "spend"))
                && p["stale"] != true
        })
    {
        return;
    }
    let base = doc["balance"].clone();
    let b = &mut doc["balance"];
    b["withoutResetDispatch"] = base;
    b["toward"] = json!("codex");
    b["target"] = json!("codex");
    b["steps"] = json!(steps);
    b["reason"] = json!("expiring-codex-reset");
    b["until"] = json!(js::iso(until));
    // Older readers only check staleAfter, not the action deadline.
    if js::date_parse_value(doc.get("staleAfter")) > until {
        doc["staleAfter"] = json!(js::iso(until));
    }
    let decision = &mut doc["decision"];
    decision["balance"]["toward"] = json!("codex");
    decision["balance"]["steps"] = json!(steps);
    decision["resetDispatch"] = json!({"accountId":id,"creditExpiresAt":js::iso(expiry)});
    doc["decisionDigest"] = json!(js::digest(decision));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refresh::live_drain_first;
    use crate::routing::{rank_new_sessions, Account};

    const NOW: f64 = 1700000000000.0;
    fn fixture() -> (Value, Vec<Value>) {
        let expires = js::iso(NOW + 10.0 * 60000.0);
        let base = json!({"toward":"claude","target":"claude","steps":3,"maxSteps":4,"conserve":["codex"]});
        let doc = json!({"mode":"active","config":{"planWindowDays":14},"staleAfter":js::iso(NOW + HOUR),
            "decision":{"balance":base},"balance":base,"providers":{"claude":{"state":"normal"},"codex":{
            "state":"conserve","projection":{"firstOutageAt":js::iso(NOW + 100.0 * HOUR)},
            "guidance":{"creditsModeled":true,"currentPolicy":{"creditsLapsing":1},
            "recommended":{"segments":[{"from":js::iso(NOW),"until":js::iso(NOW + HOUR),"unitsPerHour":0.1}]},
            "accounts":[{"accountId":"holder","baselineLapses":1,"recommendedLapses":0,"action":"drain-now",
                "deadline":js::iso(NOW),"credits":[{"expiresAt":expires}]}]}}}});
        let holder = json!({"id":"holder","provider":"codex","creditsKnown":true,"credits":[{"expiresAt":expires}],
            "status":"available","routingStatus":"ready","remaining":50,"rankReset":NOW + 99.0 * HOUR});
        let other =
            json!({"id":"other","provider":"codex","status":"available","rankReset":NOW + 1.0});
        (doc, vec![other, holder])
    }

    #[test]
    fn avoidable_lapse_overrides_dispatch_not_shortage_or_redemption() {
        let (mut doc, accounts) = fixture();
        let before = doc.clone();
        apply(&mut doc, &accounts, NOW);
        let f = &doc["providers"]["codex"];
        assert_eq!(f["state"], "conserve");
        assert_eq!(f["projection"], before["providers"]["codex"]["projection"]);
        assert_eq!(doc["balance"]["withoutResetDispatch"], before["balance"]);
        assert_eq!(doc["balance"]["toward"], "codex");
        assert_eq!(doc["balance"]["steps"], 4);
        assert_eq!(doc["decisionDigest"], js::digest(&doc["decision"]));
        assert_eq!(doc["staleAfter"], f["resetDispatch"]["creditExpiresAt"]);
        let plan = drain_first_of(Some(&doc), "codex", NOW).unwrap();
        let refs = accounts.iter().collect::<Vec<_>>();
        let checked = live_drain_first(Some(&plan), &refs, NOW).unwrap();
        let rows = accounts.iter().map(Account::from_value).collect::<Vec<_>>();
        assert_eq!(rank_new_sessions(&rows, None, NOW)[0].id, "other");
        assert_eq!(rank_new_sessions(&rows, Some(&checked), NOW)[0].id, "holder");
        assert!(lapsing_holders(Some(&doc), "codex", NOW).is_none());
        let mut live = accounts.clone();
        live[1]["windows"] = json!([{"common":true,"durationSeconds":604800,"used":50}]);
        assert!(live_lapsing_holders(Some(&doc), "codex", NOW, &live, 1.0).is_none());
        live[1]["windows"][0]["used"] = json!(100);
        assert!(live_lapsing_holders(Some(&doc), "codex", NOW, &live, 1.0).unwrap().contains("holder"));
        live[1]["credits"] = json!([]);
        assert!(live_lapsing_holders(Some(&doc), "codex", NOW, &live, 1.0).is_none());
        assert!(drain_first_of(Some(&doc), "codex", NOW + 600000.0).is_none());
        doc["mode"] = json!("shadow");
        assert!(drain_first_of(Some(&doc), "codex", NOW).is_none());
        let mut consumed = accounts[1].clone();
        consumed["credits"] = json!([]);
        assert!(live_drain_first(Some(&plan), &[&consumed], NOW).is_none());
    }

    #[test]
    fn no_usable_holder_or_positive_segment_reports_risk_only() {
        for case in [
            "blocked",
            "unknown credits",
            "out",
            "stale",
            "another stale",
            "expired",
            "hold",
            "pause",
            "unavoidable",
            "disabled",
        ] {
            let (mut doc, mut accounts) = fixture();
            let g = &mut doc["providers"]["codex"]["guidance"];
            match case {
                "blocked" => accounts[1]["routingStatus"] = json!("blocked"),
                "unknown credits" => accounts[1]["creditsKnown"] = json!(false),
                "out" => accounts[1]["remaining"] = json!(0),
                "stale" => accounts[1]["usageStale"] = json!(true),
                "another stale" => accounts[0]["usageStale"] = json!(true),
                "expired" => accounts[1]["credits"][0]["expiresAt"] = json!(js::iso(NOW - 1.0)),
                "hold" => g["accounts"][0]["action"] = json!("hold-until-reset"),
                "pause" => g["recommended"]["segments"][0]["unitsPerHour"] = json!(0),
                "unavoidable" => g["accounts"][0]["recommendedLapses"] = json!(1),
                "disabled" => g["creditsModeled"] = json!(false),
                _ => unreachable!(),
            }
            let base = doc["balance"].clone();
            apply(&mut doc, &accounts, NOW);
            assert_eq!(doc["balance"], base, "{case}");
            if case != "disabled" {
                assert_eq!(
                    doc["providers"]["codex"]["resetDispatch"]["action"], "report-lapse-risk",
                    "{case}"
                );
            }
            assert!(drain_first_of(Some(&doc), "codex", NOW).is_none(), "{case}");
        }
    }
}
