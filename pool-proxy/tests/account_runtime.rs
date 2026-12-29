//! The account runtime, held to the cases the Go proxy's own tests cover.
//! The module is included by path because `lib.rs` does not export it yet.

#[allow(dead_code)]
#[path = "../src/account_runtime.rs"]
mod account_runtime;

use account_runtime::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const NOW: Millis = 1_794_000_000_000;
const SECOND: Millis = 1_000;
const MINUTE: Millis = 60 * SECOND;
const HOUR: Millis = 60 * MINUTE;
const OPUS: &str = "claude-opus-5-5";
const FABLE: &str = "claude-fable-5-2";

fn credential(v: Value) -> Credential {
    Credential::from_metadata(v.as_object().cloned().unwrap())
}

fn profile(id: &str, priority: i64) -> AccountProfile {
    AccountProfile {
        id: id.into(),
        auth_index: format!("ix-{id}"),
        provider: "claude".into(),
        priority,
        models: [OPUS, FABLE].map(String::from).into(),
        credential: credential(json!({ "access_token": "tok", "refresh_token": "ref" })),
        ..Default::default()
    }
}

fn config() -> RuntimeConfig {
    RuntimeConfig {
        transient_cooldown_seconds: 10,
        request_retry: 1,
        max_retry_interval: 15 * SECOND,
        hold: HoldConfig {
            enabled: true,
            client_max_wait: BTreeMap::from([("Claude-Cli".into(), 8 * MINUTE)]),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn pool(profiles: Vec<AccountProfile>) -> AccountRuntime {
    let mut rt = AccountRuntime::new(config());
    for p in profiles {
        rt.upsert(p, NOW - HOUR);
    }
    rt
}

fn route(model: &str) -> RouteQuery {
    RouteQuery {
        providers: vec!["claude".into()],
        model: model.into(),
        ..Default::default()
    }
}

fn session(model: &str, id: &str) -> RouteQuery {
    RouteQuery {
        session: Some(SessionIdentity {
            id: id.into(),
            ..Default::default()
        }),
        ..route(model)
    }
}

fn tried(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

fn pick(rt: &mut AccountRuntime, q: &RouteQuery, now: Millis) -> String {
    rt.select(q, &tried(&[]), now).unwrap().account_id
}

fn http(status: u16) -> Failure {
    Failure {
        error: RuntimeError::http(status, "upstream"),
        ..Default::default()
    }
}

fn limit(wait: Millis, credential_scope: bool) -> Failure {
    Failure {
        retry_after: Some(wait),
        credential_scope,
        ..http(429)
    }
}

fn fail(rt: &mut AccountRuntime, id: &str, model: &str, f: &Failure, now: Millis) {
    rt.record_result(id, &route(model), Err(f), now).unwrap();
}

fn until(rt: &AccountRuntime, id: &str, model: &str, now: Millis) -> Option<Millis> {
    rt.account(id)
        .unwrap()
        .block(model, now)
        .and_then(|b| b.until)
}

fn recovery(rt: &AccountRuntime, id: &str, cutoff: Millis) -> RecoverQuotaRequest {
    RecoverQuotaRequest {
        auth_index: format!("ix-{id}"),
        generation: rt.account(id).unwrap().generation.to_string(),
        observed_after: Some(cutoff),
        keep_models: vec![],
    }
}

// --- Time and credentials ---

#[test]
fn times_read_and_write_as_go_does() {
    for (text, ms) in [
        ("1970-01-01T00:00:00Z", 0),
        ("2024-02-29T23:59:59.5Z", 1_709_251_199_500),
        (
            "2026-11-06T18:40:00-06:00",
            parse_time("2026-11-07T00:40:00Z").unwrap(),
        ),
        (
            "2026-11-07 00:40",
            parse_time("2026-11-07T00:40:00Z").unwrap(),
        ),
        (
            "2026-11-07T00:40:00.123456789Z",
            parse_time("2026-11-07T00:40:00.123Z").unwrap(),
        ),
    ] {
        assert_eq!(parse_time(text), Some(ms), "{text}");
    }
    assert_eq!(format_time(1_709_251_199_500), "2024-02-29T23:59:59.5Z");
    for ms in [-1, 0, 951_782_400_000, NOW, 4_102_444_799_999] {
        assert_eq!(parse_time(&format_time(ms)), Some(ms));
    }
    for bad in [
        "2025-02-29T00:00:00Z",
        "2026-11-07T00:40:00",
        "2026-13-01T00:00:00Z",
        "soon",
        "2026-11-07T00:40:00+0600",
    ] {
        assert_eq!(parse_time(bad), None, "{bad}");
    }
}

#[test]
fn tokens_are_found_in_the_proxys_order_and_never_shown() {
    let of = |v: Value| credential(v).token().map(str::to_string);
    assert_eq!(
        of(json!({ "access_token": "a", "accessToken": "b" })).as_deref(),
        Some("b")
    );
    assert_eq!(
        of(json!({ "access_token": " ", "token": { "access_token": "n" }, "id_token": "i" }))
            .as_deref(),
        Some("n")
    );
    assert_eq!(
        of(json!({ "id_token": "i", "cookie": "c" })).as_deref(),
        Some("i")
    );
    assert_eq!(of(json!({ "email": "x" })), None);
    assert_eq!(Credential::from_api_key("k").token(), Some("k"));
    let shown = format!(
        "{:?} {:?}",
        credential(json!({ "access_token": "sekrit" })),
        Credential::from_api_key("sekrit")
    );
    assert!(!shown.contains("sekrit"), "{shown}");
}

#[test]
fn substitution_fills_every_header_or_says_why_not() {
    let mut empty = profile("empty", 0);
    empty.credential = credential(json!({ "email": "x" }));
    let rt = pool(vec![profile("a", 0), empty]);
    let headers = || {
        BTreeMap::from([
            ("Authorization".to_string(), "Bearer $TOKEN$".to_string()),
            ("X".into(), "y".into()),
        ])
    };
    let mut h = headers();
    assert_eq!(rt.substitute_token(" ix-a ", &mut h), Ok(()));
    assert_eq!(
        (h["Authorization"].as_str(), h["X"].as_str()),
        ("Bearer tok", "y")
    );
    assert_eq!(
        rt.substitute_token("ix-empty", &mut headers()),
        Err(TokenNotFound)
    );
    for unknown in ["", "ix-gone"] {
        let mut h = headers();
        assert_eq!(rt.substitute_token(unknown, &mut h), Ok(()));
        assert_eq!(h, headers());
    }
}

#[test]
fn an_expired_access_token_blocks_and_a_jwt_outranks_the_file() {
    // {"exp":1794000100}
    let jwt = "e30.eyJleHAiOjE3OTQwMDAxMDB9.sig";
    let c = credential(json!({ "access_token": jwt, "expired": "2020-01-01T00:00:00Z" }));
    assert_eq!(c.access_token_expires_at(), Some(1_794_000_100_000));
    let c = credential(json!({ "access_token": "t", "expires_in": 60, "timestamp": NOW }));
    assert_eq!(c.access_token_expires_at(), Some(NOW + MINUTE));
    let mut p = profile("a", 0);
    p.credential = c;
    let mut rt = pool(vec![p]);
    assert_eq!(pick(&mut rt, &route(OPUS), NOW), "a");
    assert_eq!(
        rt.select(&route(OPUS), &tried(&[]), NOW + MINUTE),
        Err(SelectError::Unavailable)
    );
}

// --- Selection ---

#[test]
fn the_highest_priority_is_filled_first_and_ties_go_by_id() {
    let mut rt = pool(vec![profile("b", 5), profile("a", 5), profile("c", 1)]);
    assert_eq!(pick(&mut rt, &route(OPUS), NOW), "a");
    let next = |rt: &mut AccountRuntime, t: &[&str]| {
        rt.select(&route(OPUS), &tried(t), NOW)
            .map(|s| s.account_id)
    };
    assert_eq!(next(&mut rt, &["a"]).unwrap(), "b");
    assert_eq!(next(&mut rt, &["a", "b"]).unwrap(), "c");
    assert_eq!(next(&mut rt, &["a", "b", "c"]), Err(SelectError::NotFound));
    let pinned = RouteQuery {
        pinned: Some("c".into()),
        ..route(OPUS)
    };
    assert_eq!(pick(&mut rt, &pinned, NOW), "c");
    assert_eq!(
        rt.select(&route("gpt-9"), &tried(&[]), NOW),
        Err(SelectError::NotFound)
    );
}

#[test]
fn a_tool_route_reaches_signed_in_accounts_and_never_an_api_key() {
    let mut key = profile("a-key", 9);
    key.credential = Credential::from_api_key("k");
    let mut rt = pool(vec![key, profile("b", 0)]);
    let tool = RouteQuery {
        tool_route: true,
        ..route("gpt-image-2")
    };
    assert_eq!(pick(&mut rt, &tool, NOW), "b");
    assert_eq!(
        rt.select(&route("gpt-image-2"), &tried(&[]), NOW),
        Err(SelectError::NotFound)
    );
}

#[test]
fn refill_routes_prefer_and_reserve_without_ever_blocking() {
    let reserve = |id: &str, priority, other: bool| {
        let mut p = profile(id, priority);
        p.credential = credential(json!({ "access_token": "t", "pool_refill_route": {
            "family": "fable", "until": format_time(NOW + HOUR), "allowOther": other } }));
        p
    };
    let mut rt = pool(vec![
        profile("ordinary", 100),
        reserve("reserved", 99, false),
    ]);
    assert_eq!(
        pick(&mut rt, &route("claude-fable-5-2(high)"), NOW),
        "reserved"
    );
    assert_eq!(pick(&mut rt, &route(OPUS), NOW), "ordinary");
    // Alone, the reserved account still serves everything.
    assert_eq!(
        rt.select(&route(OPUS), &tried(&["ordinary"]), NOW)
            .unwrap()
            .account_id,
        "reserved"
    );
    // The lease ends by itself.
    assert_eq!(pick(&mut rt, &route(FABLE), NOW + 2 * HOUR), "ordinary");
    // Two holders: fable drains the first, other work starts from the last.
    let mut rt = pool(vec![reserve("r1", 100, false), reserve("r2", 99, false)]);
    assert_eq!(pick(&mut rt, &route(FABLE), NOW), "r1");
    assert_eq!(pick(&mut rt, &route(OPUS), NOW), "r2");
    // Within the spare share, normal priority decides.
    let mut rt = pool(vec![
        profile("ordinary", 100),
        reserve("reserved", 101, true),
    ]);
    assert_eq!(pick(&mut rt, &route(OPUS), NOW), "reserved");
}

#[test]
fn a_refill_route_moves_a_bound_session() {
    let mut rt = pool(vec![profile("a", 1), profile("b", 0)]);
    assert_eq!(pick(&mut rt, &session(FABLE, "s"), NOW), "a");
    let mut b = profile("b", 0);
    b.credential = credential(
        json!({ "access_token": "tok", "refresh_token": "ref", "pool_refill_route": {
        "family": "fable", "until": format_time(NOW + HOUR) } }),
    );
    rt.upsert(b, NOW);
    assert_eq!(
        rt.select(&session(FABLE, "s"), &tried(&[]), NOW).unwrap(),
        Selection {
            account_id: "b".into(),
            binding: BindingUse::Moved
        }
    );
}

#[test]
fn a_full_pool_says_when_it_is_back() {
    let mut rt = pool(vec![profile("a", 0), profile("b", 0)]);
    fail(&mut rt, "a", OPUS, &limit(HOUR, false), NOW);
    fail(&mut rt, "b", OPUS, &limit(2 * HOUR, false), NOW);
    let e = rt.select(&route(OPUS), &tried(&[]), NOW).unwrap_err();
    assert_eq!(
        (e, e.http_status(), e.code()),
        (
            SelectError::Cooldown { reset_in: HOUR },
            Some(429),
            "model_cooldown"
        )
    );
    assert_eq!(pick(&mut rt, &route(FABLE), NOW), "a");
    assert_eq!(pick(&mut rt, &route(OPUS), NOW + HOUR), "a");
}

// --- Session affinity ---

#[test]
fn a_session_stays_put_when_a_better_account_recovers() {
    let mut rt = pool(vec![profile("a", 9), profile("b", 1)]);
    fail(&mut rt, "a", OPUS, &http(503), NOW);
    let s = session(OPUS, "s");
    assert_eq!(
        rt.select(&s, &tried(&[]), NOW).unwrap(),
        Selection {
            account_id: "b".into(),
            binding: BindingUse::New
        }
    );
    let later = NOW + MINUTE;
    assert_eq!(
        rt.select(&s, &tried(&[]), later).unwrap(),
        Selection {
            account_id: "b".into(),
            binding: BindingUse::Bound
        }
    );
    assert_eq!(pick(&mut rt, &session(OPUS, "other"), later), "a");
    // Each use renews the hour; an idle hour ends it.
    assert_eq!(pick(&mut rt, &s, later + 59 * MINUTE), "b");
    assert_eq!(pick(&mut rt, &s, later + 118 * MINUTE), "b");
    assert_eq!(pick(&mut rt, &s, later + 178 * MINUTE), "a");
}

#[test]
fn an_account_failure_releases_the_session_and_a_request_fault_does_not() {
    let mut rt = pool(vec![profile("a", 9), profile("b", 1)]);
    let s = session(OPUS, "s");
    assert_eq!(pick(&mut rt, &s, NOW), "a");
    for code in [CODE_REQUEST_SCOPED, CODE_CONNECTION_LIFECYCLE] {
        let f = Failure {
            error: RuntimeError::with_code(code, "no"),
            ..Default::default()
        };
        rt.record_result("a", &s, Err(&f), NOW).unwrap();
        assert_eq!(
            rt.select(&s, &tried(&[]), NOW).unwrap().binding,
            BindingUse::Bound
        );
    }
    rt.record_result("a", &s, Err(&http(503)), NOW).unwrap();
    assert_eq!(
        rt.select(&s, &tried(&[]), NOW).unwrap(),
        Selection {
            account_id: "b".into(),
            binding: BindingUse::New
        }
    );
    // A late failure of the old account leaves the new binding alone.
    rt.record_result("a", &s, Err(&http(503)), NOW).unwrap();
    assert_eq!(
        rt.select(&s, &tried(&[]), NOW).unwrap().binding,
        BindingUse::Bound
    );
    rt.remove("b");
    assert_eq!(
        rt.select(&s, &tried(&[]), NOW + MINUTE).unwrap(),
        Selection {
            account_id: "a".into(),
            binding: BindingUse::New
        }
    );
}

#[test]
fn forks_and_renames_follow_their_parent_and_subagents_do_not() {
    let mut rt = pool(vec![profile("a", 9), profile("b", 1)]);
    fail(&mut rt, "a", OPUS, &http(503), NOW);
    assert_eq!(pick(&mut rt, &session(OPUS, "root"), NOW), "b");
    let later = NOW + MINUTE;
    let child = |kind, id: &str| RouteQuery {
        session: Some(SessionIdentity {
            id: id.into(),
            parent: Some("root".into()),
            kind,
        }),
        ..route(OPUS)
    };
    let sel = rt
        .select(&child(SessionKind::Fork, "fork"), &tried(&[]), later)
        .unwrap();
    assert_eq!(
        (sel.account_id.as_str(), sel.binding),
        ("b", BindingUse::FromParent)
    );
    assert_eq!(
        pick(&mut rt, &child(SessionKind::Subagent, "sub"), later),
        "a"
    );
    assert_eq!(
        pick(&mut rt, &child(SessionKind::Main, "renamed"), later),
        "b"
    );
    // A rename shares the binding, so using it keeps the old name alive too.
    assert_eq!(
        pick(
            &mut rt,
            &child(SessionKind::Main, "renamed"),
            later + 50 * MINUTE
        ),
        "b"
    );
    assert_eq!(
        pick(&mut rt, &session(OPUS, "root"), later + 100 * MINUTE),
        "b"
    );
}

#[test]
fn the_least_recently_used_sessions_are_dropped_first() {
    let mut rt = AccountRuntime::new(RuntimeConfig {
        max_session_names: 2,
        ..config()
    });
    rt.upsert(profile("a", 0), NOW);
    for id in ["one", "two", "one", "three"] {
        pick(&mut rt, &session(OPUS, id), NOW);
    }
    let mut binding = |id: &str| {
        rt.select(&session(OPUS, id), &tried(&[]), NOW)
            .unwrap()
            .binding
    };
    assert_eq!(binding("one"), BindingUse::Bound);
    assert_eq!(binding("two"), BindingUse::New);
}
// --- Cooldowns ---

#[test]
fn each_failure_blocks_its_model_for_its_own_time() {
    let said = |status, text: &str| Failure {
        error: RuntimeError::http(status, text),
        ..Default::default()
    };
    for (f, wait) in [
        (http(401), 30 * MINUTE),
        (http(403), 30 * MINUTE),
        (http(404), 12 * HOUR),
        (said(400, "unsupported model"), 12 * HOUR),
        (said(400, "invalid_grant"), 30 * MINUTE),
        (said(403, "Cloudflare challenge"), 10 * SECOND),
        (http(500), 10 * SECOND),
        (http(529), 10 * SECOND),
        (
            Failure {
                retry_after: Some(25 * SECOND),
                ..http(503)
            },
            25 * SECOND,
        ),
        (http(429), SECOND),
        (limit(SECOND, false), 10 * SECOND),
        (limit(HOUR, false), HOUR),
    ] {
        let mut rt = pool(vec![profile("a", 0)]);
        // Another model that works keeps a 401 from condemning the whole account.
        rt.record_result("a", &route(FABLE), Ok(()), NOW).unwrap();
        fail(&mut rt, "a", OPUS, &f, NOW);
        assert_eq!(until(&rt, "a", OPUS, NOW), Some(NOW + wait), "{f:?}");
        assert_eq!(rt.account("a").unwrap().block(FABLE, NOW), None, "{f:?}");
        assert_eq!(
            rt.account("a").unwrap().block(OPUS, NOW + wait),
            None,
            "{f:?}"
        );
    }
}

#[test]
fn backoff_climbs_once_per_window_and_a_success_resets_it() {
    let mut rt = pool(vec![profile("a", 0)]);
    let mut now = NOW;
    for wait in [1, 2, 4, 8] {
        fail(&mut rt, "a", OPUS, &http(429), now);
        fail(&mut rt, "a", OPUS, &http(429), now);
        assert_eq!(until(&rt, "a", OPUS, now), Some(now + wait * SECOND));
        now += wait * SECOND;
    }
    rt.record_result("a", &route(OPUS), Ok(()), now).unwrap();
    fail(&mut rt, "a", OPUS, &http(429), now);
    assert_eq!(until(&rt, "a", OPUS, now), Some(now + SECOND));
}

#[test]
fn a_later_failure_never_shortens_a_cooldown() {
    let mut rt = pool(vec![profile("a", 0)]);
    fail(&mut rt, "a", OPUS, &limit(HOUR, false), NOW);
    fail(&mut rt, "a", OPUS, &http(503), NOW + SECOND);
    assert_eq!(until(&rt, "a", OPUS, NOW + SECOND), Some(NOW + HOUR));
}

#[test]
fn a_credential_limit_covers_every_model_until_it_ends() {
    let mut rt = pool(vec![profile("a", 0)]);
    fail(&mut rt, "a", FABLE, &http(404), NOW);
    fail(&mut rt, "a", OPUS, &limit(HOUR, true), NOW);
    for model in [OPUS, FABLE, "never-used", ""] {
        assert_eq!(until(&rt, "a", model, NOW), Some(NOW + HOUR), "{model}");
    }
    // A request that was already running does not lift it.
    rt.record_result("a", &route(OPUS), Ok(()), NOW + SECOND)
        .unwrap();
    assert_eq!(until(&rt, "a", OPUS, NOW + SECOND), Some(NOW + HOUR));
    assert_eq!(until(&rt, "a", OPUS, NOW + HOUR), None);
    // The 404's own twelve hours outlast it.
    assert_eq!(until(&rt, "a", FABLE, NOW + HOUR), Some(NOW + 12 * HOUR));
}

#[test]
fn cooling_can_be_off() {
    let mut rt = AccountRuntime::new(RuntimeConfig {
        disable_cooling: true,
        ..config()
    });
    rt.upsert(profile("a", 0), NOW);
    for f in [http(429), limit(HOUR, true), http(503), http(404)] {
        fail(&mut rt, "a", OPUS, &f, NOW);
        assert_eq!(rt.account("a").unwrap().block(OPUS, NOW), None, "{f:?}");
    }
    let forced = Failure {
        error: RuntimeError {
            http_status: 503,
            ..RuntimeError::with_code(CODE_FORCE_COOLDOWN, "x")
        },
        ..Default::default()
    };
    fail(&mut rt, "a", OPUS, &forced, NOW);
    assert_eq!(until(&rt, "a", OPUS, NOW), Some(NOW + 10 * SECOND));
}

#[test]
fn results_need_an_account_and_a_model() {
    let mut rt = pool(vec![profile("a", 0)]);
    assert_eq!(
        rt.record_result("gone", &route(OPUS), Ok(()), NOW),
        Err(ResultError::UnknownAccount)
    );
    assert_eq!(
        rt.record_result("a", &route(" "), Ok(()), NOW),
        Err(ResultError::MissingModel)
    );
}

// --- Refresh ---

#[test]
fn a_refused_refresh_needs_a_new_login_and_survives_rewrites() {
    let mut p = profile("a", 0);
    p.credential = credential(
        json!({ "access_token": "old", "refresh_token": "r", "expired": format_time(NOW - MINUTE) }),
    );
    let mut rt = pool(vec![p.clone()]);
    let refused = || RuntimeError::http(401, "status 400: invalid_grant");
    for attempts in 1..=2 {
        rt.record_refresh(
            "a",
            &p.credential,
            Err(refused()),
            NOW + i64::from(attempts),
        )
        .unwrap();
        let f = rt.account("a").unwrap().refresh_failure.clone().unwrap();
        assert_eq!(
            (f.code, f.attempts, f.since),
            (RefreshFailureCode::ReauthRequired, attempts, NOW + 1)
        );
    }
    assert_eq!(
        rt.select(&route(OPUS), &tried(&[]), NOW),
        Err(SelectError::Unauthorized)
    );
    p.priority = 7;
    rt.upsert(p.clone(), NOW);
    assert!(rt.account("a").unwrap().refresh_failure.is_some());
    let old = p.credential.clone();
    p.credential = credential(json!({ "access_token": "new", "refresh_token": "r2" }));
    rt.upsert(p, NOW);
    assert!(rt.account("a").unwrap().refresh_failure.is_none());
    assert_eq!(pick(&mut rt, &route(OPUS), NOW), "a");
    // The old token's late verdict is not the new login's.
    assert_eq!(
        rt.record_refresh("a", &old, Err(refused()), NOW),
        Err(RefreshError::Stale)
    );
    assert_eq!(pick(&mut rt, &route(OPUS), NOW), "a");
}

#[test]
fn a_failed_refresh_with_a_live_token_keeps_serving() {
    let mut p = profile("a", 0);
    p.credential = credential(
        json!({ "access_token": "t", "refresh_token": "r", "expired": format_time(NOW + MINUTE) }),
    );
    let base = p.credential.clone();
    let mut rt = pool(vec![p]);
    rt.record_refresh(
        "a",
        &base,
        Err(RuntimeError::http(0, "x".repeat(511) + "\u{e9}\u{e9}")),
        NOW,
    )
    .unwrap();
    let a = rt.account("a").unwrap();
    let f = a.refresh_failure.as_ref().unwrap();
    // Cut before the character that straddles the limit.
    assert_eq!(
        (f.code, f.message.len()),
        (RefreshFailureCode::RefreshFailed, 514)
    );
    assert_eq!(a.next_refresh_after, Some(NOW + MINUTE));
    assert_eq!(pick(&mut rt, &route(OPUS), NOW), "a");
    rt.record_refresh(
        "a",
        &base,
        Ok(credential(json!({ "access_token": "t2" }))),
        NOW,
    )
    .unwrap();
    assert!(rt.account("a").unwrap().refresh_failure.is_none());
}

#[test]
fn a_401_on_every_model_condemns_the_account_until_a_refresh() {
    let mut rt = pool(vec![profile("a", 0)]);
    fail(&mut rt, "a", FABLE, &limit(HOUR, false), NOW);
    fail(&mut rt, "a", OPUS, &http(401), NOW);
    assert_eq!(
        rt.select(&route(OPUS), &tried(&[]), NOW),
        Err(SelectError::Unauthorized)
    );
    let base = rt.account("a").unwrap().profile.credential.clone();
    rt.record_refresh(
        "a",
        &base,
        Ok(credential(json!({ "access_token": "t2" }))),
        NOW,
    )
    .unwrap();
    assert_eq!(pick(&mut rt, &route(OPUS), NOW), "a");
    // Another model's quota is not the login's business.
    assert_eq!(until(&rt, "a", FABLE, NOW), Some(NOW + HOUR));
}

// --- Quota recovery ---

#[test]
fn recovery_clears_observed_quota_and_nothing_else() {
    let mut p = profile("a", 0);
    p.models.extend(["down", "gone", "late"].map(String::from));
    let mut rt = pool(vec![p]);
    let old = NOW - MINUTE;
    fail(&mut rt, "a", OPUS, &limit(HOUR, false), old);
    fail(
        &mut rt,
        "a",
        "down",
        &Failure {
            retry_after: Some(HOUR),
            ..http(502)
        },
        old,
    );
    fail(&mut rt, "a", "gone", &http(404), old);
    fail(&mut rt, "a", "late", &limit(HOUR, false), NOW);
    let request = recovery(&rt, "a", NOW - SECOND);
    let r = rt.recover_quota(&request, NOW).unwrap();
    assert!(r.changed);
    assert_eq!(r.routing.models[OPUS].status, RoutingStatus::Ready);
    for (model, quota) in [("down", false), ("gone", false), ("late", true)] {
        let m = &r.routing.models[model];
        assert_eq!(
            (m.status, m.quota),
            (RoutingStatus::Blocked, quota),
            "{model}"
        );
    }
}

#[test]
fn recovery_lifts_a_credential_block_and_keeps_spent_models() {
    let mut rt = pool(vec![profile("a", 0)]);
    let old = NOW - MINUTE;
    fail(&mut rt, "a", FABLE, &limit(HOUR, false), old);
    fail(&mut rt, "a", OPUS, &limit(HOUR, true), old);
    let mut request = recovery(&rt, "a", NOW - SECOND);
    request.keep_models = vec![FABLE.into()];
    let r = rt.recover_quota(&request, NOW).unwrap();
    assert!(r.changed);
    assert_eq!(r.routing.status, RoutingStatus::Ready);
    assert_eq!(r.routing.models[OPUS].status, RoutingStatus::Ready);
    assert_eq!(
        (
            r.routing.models[FABLE].status,
            r.routing.models[FABLE].quota
        ),
        (RoutingStatus::Blocked, true)
    );
    // Asked again, there is nothing left to clear.
    let mut again = recovery(&rt, "a", NOW + SECOND);
    again.keep_models = vec![FABLE.into()];
    let r2 = rt.recover_quota(&again, NOW + SECOND).unwrap();
    assert_eq!(
        (r2.changed, r2.routing.generation),
        (false, r.routing.generation)
    );
}

#[test]
fn recovery_leaves_a_models_own_cooldown_under_a_credential_block() {
    let mut rt = pool(vec![profile("a", 0)]);
    let old = NOW - 10 * MINUTE;
    fail(&mut rt, "a", FABLE, &http(404), old);
    fail(&mut rt, "a", OPUS, &limit(24 * HOUR, true), old);
    assert!(rt.account("a").unwrap().routing_observation(NOW).models[FABLE].quota);
    let request = recovery(&rt, "a", NOW - SECOND);
    let r = rt.recover_quota(&request, NOW).unwrap();
    assert_eq!(r.routing.models[OPUS].status, RoutingStatus::Ready);
    let fable = &r.routing.models[FABLE];
    assert_eq!(
        (fable.status, fable.quota, fable.next_retry_after),
        (RoutingStatus::Blocked, false, Some(old + 12 * HOUR))
    );
}

#[test]
fn recovery_refuses_stale_disabled_and_unknown() {
    let mut rt = pool(vec![profile("a", 0)]);
    fail(&mut rt, "a", OPUS, &limit(HOUR, true), NOW - MINUTE);
    let good = recovery(&rt, "a", NOW - SECOND);
    let with = |f: fn(&mut RecoverQuotaRequest)| {
        let mut r = good.clone();
        f(&mut r);
        r
    };
    for (request, error) in [
        (with(|r| r.generation = "1".into()), RecoveryError::Conflict),
        (
            with(|r| r.observed_after = Some(NOW - 2 * MINUTE)),
            RecoveryError::Conflict,
        ),
        (
            with(|r| r.observed_after = Some(NOW + 1)),
            RecoveryError::Conflict,
        ),
        (with(|r| r.observed_after = None), RecoveryError::Invalid),
        (with(|r| r.generation = "x".into()), RecoveryError::Invalid),
        (
            with(|r| r.auth_index = "ix-gone".into()),
            RecoveryError::NotFound,
        ),
    ] {
        assert_eq!(rt.recover_quota(&request, NOW), Err(error), "{request:?}");
    }
    assert_eq!(until(&rt, "a", OPUS, NOW), Some(NOW - MINUTE + HOUR));
    rt.upsert(
        AccountProfile {
            disabled: true,
            ..profile("a", 0)
        },
        NOW,
    );
    let request = recovery(&rt, "a", NOW);
    assert_eq!(
        rt.recover_quota(&request, NOW),
        Err(RecoveryError::Conflict)
    );
    assert_eq!(RecoveryError::Conflict.http_status(), 409);
}

#[test]
fn the_management_documents_keep_their_shape() {
    let mut rt = pool(vec![profile("a", 0)]);
    fail(&mut rt, "a", "gpt-image-2", &limit(HOUR, false), NOW);
    let v = serde_json::to_value(rt.account("a").unwrap().routing_observation(NOW)).unwrap();
    assert_eq!(
        v,
        json!({
            "generation": "2", "checked_at": "2026-11-06T21:20:00Z", "status": "blocked", "quota_blocked": true,
            "models": {
                OPUS: { "status": "ready", "next_retry_after": "0001-01-01T00:00:00Z", "quota": false },
                FABLE: { "status": "ready", "next_retry_after": "0001-01-01T00:00:00Z", "quota": false },
            },
            "unlisted": { "gpt-image-2": { "status": "blocked", "next_retry_after": "2026-11-06T22:20:00Z", "quota": true } },
        })
    );
    // As pool-core's refresh sends it.
    let request: RecoverQuotaRequest = serde_json::from_value(json!({
        "auth_index": "ix-a", "generation": "2", "observed_after": "2026-11-06T21:20:00.000Z", "keep_models": ["m"] })).unwrap();
    assert_eq!(request.observed_after, Some(NOW));
}

// --- Cooldowns across restarts ---

#[test]
fn cooldowns_survive_a_restart() {
    let mut rt = pool(vec![profile("a", 0), profile("b", 0)]);
    fail(&mut rt, "a", FABLE, &http(404), NOW);
    fail(&mut rt, "a", OPUS, &limit(HOUR, true), NOW);
    fail(&mut rt, "b", OPUS, &http(503), NOW);
    let text = serde_json::to_string(&rt.cooldown_records(NOW)).unwrap();
    let records: Vec<CooldownRecord> = serde_json::from_str(&text).unwrap();
    assert_eq!(
        records
            .iter()
            .map(|r| (r.auth_id.as_str(), r.model.as_str()))
            .collect::<Vec<_>>(),
        [("a", ""), ("a", FABLE), ("a", OPUS), ("b", ""), ("b", OPUS)]
    );
    let mut fresh = pool(vec![profile("a", 0), profile("b", 0)]);
    let later = NOW + MINUTE;
    fresh.restore_cooldowns(&records, later);
    for model in [OPUS, FABLE, ""] {
        assert_eq!(until(&fresh, "a", model, later), Some(NOW + HOUR));
    }
    assert_eq!(pick(&mut fresh, &route(OPUS), later), "b");
    // The restored block can still be recovered, and the 404 under it still counts.
    let request = recovery(&fresh, "a", later);
    let r = fresh.recover_quota(&request, later).unwrap();
    assert_eq!(r.routing.models[OPUS].status, RoutingStatus::Ready);
    assert_eq!(
        r.routing.models[FABLE].next_retry_after,
        Some(NOW + 12 * HOUR)
    );
}

#[test]
fn go_cooldown_records_with_signals_still_read() {
    let r: CooldownRecord = serde_json::from_value(json!({
        "auth_id": "a", "model": OPUS, "next_retry_after": "2026-11-06T18:40:00.123456789-06:00",
        "quota": { "exceeded": true, "reason": "quota", "next_recover_at": "0001-01-01T00:00:00Z",
                   "observed_at": "2026-11-06T18:00:00Z", "signals": { "X": "1" } },
        "last_error": { "message": "m", "retryable": false, "http_status": 429 },
        "updated_at": "0001-01-01T00:00:00Z" }))
    .unwrap();
    assert_eq!((r.quota.next_recover_at, r.updated_at), (None, None));
    assert_eq!(r.last_error.unwrap().http_status, 429);
}
// --- Retry rounds and outage holds ---

fn down(status: u16) -> RoundFailure {
    RoundFailure::Upstream(http(status))
}

fn turn(id: &str) -> Option<String> {
    hold_turn_key(Some(&json!({ "turn_id": id }).to_string()), None)
}

#[test]
fn another_round_waits_only_for_a_near_recovery() {
    let mut rt = pool(vec![profile("a", 0)]);
    let none = tried(&[]);
    fail(&mut rt, "a", OPUS, &http(503), NOW);
    assert_eq!(
        rt.retry_wait(&route(OPUS), &down(503), 0, &none, NOW),
        Some(10 * SECOND)
    );
    assert_eq!(rt.retry_wait(&route(OPUS), &down(503), 1, &none, NOW), None);
    let picked = RoundFailure::NoAccount(rt.select(&route(OPUS), &none, NOW).unwrap_err());
    assert_eq!(
        rt.retry_wait(&route(OPUS), &picked, 0, &none, NOW),
        Some(10 * SECOND)
    );
    for status in [400, 401, 404] {
        assert_eq!(
            rt.retry_wait(&route(OPUS), &down(status), 0, &none, NOW),
            None
        );
    }
    // An account that has just answered 429 is left alone for ten seconds.
    let later = NOW + MINUTE;
    fail(&mut rt, "a", OPUS, &http(429), later);
    assert_eq!(
        rt.retry_wait(&route(OPUS), &down(429), 0, &tried(&["a"]), later),
        Some(10 * SECOND)
    );
    fail(&mut rt, "a", OPUS, &limit(HOUR, false), later);
    assert_eq!(
        rt.retry_wait(&route(OPUS), &down(429), 0, &tried(&["a"]), later),
        None
    );
    // Signed out: waiting is no use.
    fail(&mut rt, "a", FABLE, &http(401), later);
    assert_eq!(
        rt.retry_wait(&route(FABLE), &down(503), 0, &none, later),
        None
    );
}

#[test]
fn a_hold_probes_as_an_account_recovers_and_returns_the_budget() {
    let mut rt = pool(vec![profile("a", 0)]);
    fail(&mut rt, "a", OPUS, &http(529), NOW);
    let mut hold = rt
        .begin_hold(&route(OPUS), turn("t"), "codex_cli_rs/1", &down(529), NOW)
        .unwrap();
    assert_eq!(hold.deadline(), NOW + 10 * MINUTE);
    assert_eq!(
        rt.next_hold_step(&mut hold, NOW),
        HoldStep::Sleep(10 * SECOND)
    );
    let t = NOW + 10 * SECOND;
    assert_eq!(rt.next_hold_step(&mut hold, t), HoldStep::Probe);
    fail(&mut rt, "a", OPUS, &http(529), t);
    assert_eq!(rt.hold_probe_failed(&mut hold, &down(529), t), None);
    assert_eq!(
        rt.next_hold_step(&mut hold, t),
        HoldStep::Sleep(10 * SECOND)
    );
    assert_eq!(
        rt.next_hold_step(&mut hold, t + 10 * SECOND),
        HoldStep::Probe
    );
    assert_eq!(
        (hold.probes(), rt.hold_status(t)),
        (
            2,
            HoldStatus {
                enabled: true,
                active: 1,
                turns: 1
            }
        )
    );
    rt.finish_hold(hold, true);
    assert_eq!(
        rt.hold_status(t),
        HoldStatus {
            enabled: true,
            active: 0,
            turns: 0
        }
    );
}

#[test]
fn a_spent_turn_fails_fast_and_others_do_not() {
    let mut rt = pool(vec![profile("a", 0)]);
    let q = route(OPUS);
    fail(&mut rt, "a", OPUS, &limit(HOUR, false), NOW);
    let mut hold = rt.begin_hold(&q, turn("t"), "", &down(429), NOW).unwrap();
    // The quota is back after the budget ends, so there is nothing to wait for.
    assert_eq!(
        rt.next_hold_step(&mut hold, NOW),
        HoldStep::End(HoldOutcome::NoRecovery)
    );
    rt.finish_hold(hold, false);
    assert!(rt
        .begin_hold(&q, turn("t"), "", &down(503), NOW + 90 * SECOND)
        .is_none());
    let other = rt
        .begin_hold(&q, turn("u"), "", &down(503), NOW + 90 * SECOND)
        .unwrap();
    rt.finish_hold(other, false);
    let mut late = rt
        .begin_hold(&q, turn("t"), "", &down(503), NOW + 91 * SECOND)
        .unwrap();
    let end = late.deadline();
    assert_eq!(
        rt.next_hold_step(&mut late, end),
        HoldStep::End(HoldOutcome::Expired)
    );
    rt.finish_hold(late, false);
}

#[test]
fn one_request_probes_a_model_at_a_time() {
    let mut rt = pool(vec![profile("a", 0)]);
    fail(&mut rt, "a", OPUS, &http(503), NOW);
    let mut one = rt
        .begin_hold(&route(OPUS), turn("1"), "", &down(503), NOW)
        .unwrap();
    let mut two = rt
        .begin_hold(
            &route("claude-opus-5-5(high)"),
            turn("2"),
            "",
            &down(503),
            NOW,
        )
        .unwrap();
    let t = NOW + 10 * SECOND;
    assert_eq!(rt.next_hold_step(&mut one, t), HoldStep::Probe);
    assert_eq!(rt.next_hold_step(&mut two, t), HoldStep::Sleep(5 * SECOND));
    // A client that goes away gives the token back.
    rt.finish_hold(one, false);
    assert_eq!(rt.next_hold_step(&mut two, t), HoldStep::Probe);
    // A model that works needs no token.
    rt.note_request_started(OPUS, t);
    let mut three = rt
        .begin_hold(&route(OPUS), turn("3"), "", &down(503), NOW)
        .unwrap();
    assert_eq!(rt.next_hold_step(&mut three, t), HoldStep::Probe);
    rt.finish_hold(two, true);
    rt.finish_hold(three, true);
    assert_eq!(rt.hold_status(t).active, 0);
}

#[test]
fn a_request_that_fails_while_others_succeed_is_let_go() {
    let mut rt = pool(vec![profile("a", 0)]);
    let mut hold = rt
        .begin_hold(&route(OPUS), turn("p"), "", &down(500), NOW)
        .unwrap();
    let t = NOW + 5 * SECOND;
    assert_eq!(
        rt.next_hold_step(&mut hold, NOW),
        HoldStep::Sleep(5 * SECOND)
    );
    rt.note_request_started(OPUS, t);
    assert_eq!(rt.next_hold_step(&mut hold, t), HoldStep::Probe);
    // A rate limit is the account's; the same 500 again is the request's.
    assert_eq!(rt.hold_probe_failed(&mut hold, &down(429), t), None);
    assert_eq!(
        rt.hold_probe_failed(&mut hold, &down(500), t),
        Some(HoldOutcome::Poison)
    );
    assert_eq!(
        rt.hold_probe_failed(&mut hold, &down(400), t),
        Some(HoldOutcome::Ineligible)
    );
    rt.finish_hold(hold, false);
}

#[test]
fn only_outages_are_held_and_clients_get_their_own_budget() {
    let mut rt = pool(vec![profile("a", 0)]);
    let q = route(OPUS);
    let mut held = |f: &RoundFailure| {
        let hold = rt.begin_hold(&q, None, "", f, NOW);
        hold.map(|h| rt.finish_hold(h, false)).is_some()
    };
    for (status, want) in [
        (408, true),
        (500, true),
        (502, true),
        (503, true),
        (504, true),
        (520, true),
        (526, true),
        (529, true),
        (429, true),
        (0, true),
        (400, false),
        (401, false),
        (403, false),
        (404, false),
        (200, false),
    ] {
        assert_eq!(held(&down(status)), want, "{status}");
    }
    assert!(held(&RoundFailure::NoAccount(SelectError::Unavailable)));
    assert!(!held(&RoundFailure::NoAccount(SelectError::NotFound)));
    let own = RuntimeError {
        http_status: 503,
        ..RuntimeError::with_code(CODE_REQUEST_SCOPED, "x")
    };
    assert!(!held(&RoundFailure::Upstream(Failure {
        error: own,
        ..Default::default()
    })));

    let hold = rt
        .begin_hold(
            &q,
            None,
            "claude-cli/2.1.0 (external, cli)",
            &down(503),
            NOW,
        )
        .unwrap();
    assert_eq!(hold.deadline(), NOW + 8 * MINUTE);
    rt.finish_hold(hold, false);
    assert_eq!(turn("abc").as_deref(), Some("turn:abc"));
    assert_eq!(
        hold_turn_key(Some("{}"), Some(" s ")).as_deref(),
        Some("session:s")
    );
    assert_eq!(hold_turn_key(Some("not json"), None), None);
    let mut off = AccountRuntime::new(RuntimeConfig::default());
    assert!(off.begin_hold(&q, None, "", &down(503), NOW).is_none());
}
