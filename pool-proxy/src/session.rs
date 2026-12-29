//! Which conversation a request belongs to, from what Claude Code and Codex send.
//!
//! Ported from CLIProxyAPI `5b27856` (`sdk/cliproxy/session/info.go`). The identities of other
//! clients, body fields besides Claude's `metadata.user_id`, and identities worked out from the
//! prompt are not ported: such a request has no session and goes to the preferred account.

use http::HeaderMap;
use pool_proxy::account_runtime::{SessionIdentity, SessionKind};
use pool_proxy::service::Protocol;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

const MAX_ID: usize = 256;

pub fn identify(protocol: Protocol, headers: &HeaderMap, body: &[u8]) -> Option<SessionIdentity> {
    // Codex does not send `metadata.user_id`, so its bodies are not read for one.
    let user = if protocol == Protocol::Claude {
        ClaudeUser::read(body)
    } else {
        ClaudeUser::default()
    };
    let (id, parent, kind) = claude(headers, user).or_else(|| codex(headers))?;
    let (id, parent) = (bound(id), parent.map(bound));
    Some(SessionIdentity {
        parent: parent.filter(|parent| *parent != id),
        id,
        kind,
    })
}

type Found = (String, Option<String>, SessionKind);

fn claude(headers: &HeaderMap, user: ClaudeUser) -> Option<Found> {
    let session = header(headers, "x-claude-code-session-id").or(user.session)?;
    let agent = header(headers, "x-claude-code-agent-id")
        .or(user.agent)
        .filter(|agent| agent != "main");
    let other = user
        .parent
        .filter(|parent| *parent != session)
        .map(|parent| format!("claude:{parent}"));
    let Some(agent) = agent else {
        let kind = if other.is_some() {
            SessionKind::Subagent
        } else {
            SessionKind::Main
        };
        return Some((format!("claude:{session}"), other, kind));
    };
    let parent = header(headers, "x-claude-code-parent-agent-id")
        .filter(|parent| parent != "main" && *parent != agent)
        .map(|parent| format!("claude:{session}:agent:{parent}"))
        .or(other)
        .unwrap_or_else(|| format!("claude:{session}"));
    Some((
        format!("claude:{session}:agent:{agent}"),
        Some(parent),
        SessionKind::Subagent,
    ))
}

/// Claude Code's `metadata.user_id`: a JSON object, or in older versions `.._session_<id>`.
#[derive(Default)]
struct ClaudeUser {
    session: Option<String>,
    parent: Option<String>,
    agent: Option<String>,
}

impl ClaudeUser {
    fn read(body: &[u8]) -> ClaudeUser {
        #[derive(Deserialize)]
        struct Request {
            #[serde(default)]
            metadata: Value,
        }
        let Ok(request) = serde_json::from_slice::<Request>(body) else {
            return ClaudeUser::default();
        };
        let id = request.metadata["user_id"]
            .as_str()
            .unwrap_or_default()
            .trim();
        if id.starts_with('{') {
            let fields: Value = serde_json::from_str(id).unwrap_or_default();
            return ClaudeUser {
                session: field(&fields, &["session_id"]),
                parent: field(
                    &fields,
                    &["parent_session_id", "parent_agent_id", "parent_id"],
                ),
                agent: field(&fields, &["agent_id", "subagent_id"]),
            };
        }
        let session = id.rsplit_once("_session_").map(|(_, session)| session);
        let session = session.filter(|s| {
            s.bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
        });
        ClaudeUser {
            session: session.and_then(clean),
            ..ClaudeUser::default()
        }
    }
}

fn codex(headers: &HeaderMap) -> Option<Found> {
    let turn = headers
        .get("x-codex-turn-metadata")
        .and_then(|value| serde_json::from_slice(value.as_bytes()).ok());
    let turn: Value = turn.unwrap_or_default();
    let either = |names: [&str; 2], key: &str| {
        names
            .into_iter()
            .find_map(|name| header(headers, name))
            .or_else(|| field(&turn, &[key]))
    };
    let session = either(["session-id", "session_id"], "session_id");
    let thread = either(["thread-id", "thread_id"], "thread_id");
    let own = thread.clone().or(session.clone())?;

    if let Some(from) = field(&turn, &["forked_from_thread_id", "forked_from_id"]) {
        let own = if own == from {
            session.unwrap_or(own)
        } else {
            own
        };
        return Some((
            format!("codex:{own}"),
            Some(format!("codex:{from}")),
            SessionKind::Fork,
        ));
    }

    let parent =
        header(headers, "x-codex-parent-thread-id").or_else(|| field(&turn, &["parent_thread_id"]));
    let named = header(headers, "x-openai-subagent")
        .is_some_and(|v| v != "0" && !v.eq_ignore_ascii_case("false"));
    let is_subagent = named
        || turn["subagent_kind"] == "thread_spawn"
        || (thread.is_some() && session.is_some() && thread != session)
        || (parent.is_some() && parent != thread && parent != session);
    if !is_subagent {
        return Some((format!("codex:{own}"), None, SessionKind::Main));
    }
    let name = turn["agent_name"].as_str().unwrap_or_default();
    let name = name.strip_prefix("/root/").unwrap_or(name);
    let name = clean(name.strip_prefix('/').unwrap_or(name))
        .filter(|name| name != "root" && name != "main");
    let id = match (name, &session) {
        (Some(name), Some(session)) => format!("codex:{session}:agent:{name}"),
        _ => format!("codex:{own}"),
    };
    Some((
        id,
        parent.or(session).map(|parent| format!("codex:{parent}")),
        SessionKind::Subagent,
    ))
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(name)
        .iter()
        .find_map(|value| clean(value.to_str().ok()?))
}

/// The first of `keys` that holds a usable id.
fn field(object: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| clean(object[*key].as_str()?))
}

fn clean(id: &str) -> Option<String> {
    let trimmed = id.trim();
    let usable =
        !trimmed.is_empty() && trimmed.len() <= MAX_ID && !id.chars().any(char::is_control);
    usable.then(|| trimmed.to_string())
}

/// Shortens an id made of several, keeping it distinct.
fn bound(id: String) -> String {
    if id.len() <= MAX_ID {
        return id;
    }
    let hash = format!("{:x}", Sha256::digest(&id));
    let mut end = MAX_ID - 2 - hash.len();
    while !id.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}#{hash}", &id[..end])
}

#[cfg(test)]
mod tests {
    use http::{HeaderName, HeaderValue};
    use serde_json::json;

    use super::*;

    fn found(protocol: Protocol, headers: &[(&str, &str)], body: Value) -> Option<Found> {
        let headers = headers.iter().map(|(name, value)| {
            (
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            )
        });
        identify(protocol, &headers.collect(), body.to_string().as_bytes())
            .map(|s| (s.id, s.parent, s.kind))
    }

    fn main(id: &str) -> Option<Found> {
        Some((id.into(), None, SessionKind::Main))
    }

    fn child(id: &str, parent: &str, kind: SessionKind) -> Option<Found> {
        Some((id.into(), Some(parent.into()), kind))
    }

    #[test]
    fn claude_code_is_known_by_its_headers_or_its_user_id() {
        let by_header = |headers: &[(&str, &str)]| found(Protocol::Claude, headers, json!({}));
        let sid = ("x-claude-code-session-id", "s1");
        assert_eq!(by_header(&[sid]), main("claude:s1"));
        assert_eq!(
            by_header(&[sid, ("x-claude-code-agent-id", "main")]),
            main("claude:s1")
        );
        let agent = ("x-claude-code-agent-id", "a1");
        assert_eq!(
            by_header(&[sid, agent]),
            child("claude:s1:agent:a1", "claude:s1", SessionKind::Subagent)
        );
        assert_eq!(
            by_header(&[sid, agent, ("x-claude-code-parent-agent-id", "a0")]),
            child(
                "claude:s1:agent:a1",
                "claude:s1:agent:a0",
                SessionKind::Subagent
            )
        );

        let by_user =
            |id: String| found(Protocol::Claude, &[], json!({"metadata": {"user_id": id}}));
        assert_eq!(
            by_user(json!({"session_id": "s2"}).to_string()),
            main("claude:s2")
        );
        assert_eq!(
            by_user(json!({"session_id": "s2", "parent_session_id": "s1"}).to_string()),
            child("claude:s2", "claude:s1", SessionKind::Subagent)
        );
        assert_eq!(
            by_user("user_ab_account__session_0f-1a".into()),
            main("claude:0f-1a")
        );
        assert_eq!(by_user("someone".into()), None);
    }

    #[test]
    fn codex_threads_forks_and_subagents_are_told_apart() {
        let codex = |headers: &[(&str, &str)]| found(Protocol::Codex, headers, json!({}));
        let (sid, tid) = (("session-id", "s"), ("thread-id", "t"));
        assert_eq!(codex(&[sid]), main("codex:s"));
        assert_eq!(codex(&[sid, ("thread-id", "s")]), main("codex:s"));
        assert_eq!(
            codex(&[sid, tid]),
            child("codex:t", "codex:s", SessionKind::Subagent)
        );
        let named =
            json!({"session_id": "s", "thread_id": "t", "agent_name": "/root/build"}).to_string();
        assert_eq!(
            codex(&[("x-codex-turn-metadata", &named)]),
            child("codex:s:agent:build", "codex:s", SessionKind::Subagent)
        );
        let fork = json!({"forked_from_thread_id": "p"}).to_string();
        assert_eq!(
            codex(&[tid, ("x-codex-turn-metadata", &fork)]),
            child("codex:t", "codex:p", SessionKind::Fork)
        );
        assert_eq!(
            codex(&[tid, ("x-codex-parent-thread-id", "p")]),
            child("codex:t", "codex:p", SessionKind::Subagent)
        );
        assert_eq!(codex(&[("x-codex-turn-metadata", "not json")]), None);
    }

    #[test]
    fn long_ids_are_dropped_and_joined_ones_shortened() {
        let session = |id: &str| found(Protocol::Codex, &[("session-id", id)], json!({}));
        assert_eq!(session(&"x".repeat(MAX_ID + 1)), None);
        let fits = "x".repeat(MAX_ID);
        let (a, _, _) = session(&fits).unwrap();
        let (b, _, _) = session(&format!("{}y", &fits[1..])).unwrap();
        assert!(a.len() <= MAX_ID && b.len() <= MAX_ID && a != b);
    }
}
