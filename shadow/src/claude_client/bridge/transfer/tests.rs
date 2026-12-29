use super::*;
use crate::claude_client::bridge::{handle, receive};

const ID: &str = "00000000-0000-4000-8000-000000000001";

fn message(kind: &str, uuid: &str, parent: Option<&str>) -> Value {
    json!({ "type": kind, "uuid": uuid, "parentUuid": parent, "sessionId": ID, "cwd": "D:\\work", "permissionMode": "bypassPermissions", "message": { "content": format!("text of {uuid}") } })
}

fn boundary(kept: &[&str]) -> Value {
    json!({ "type": "system", "subtype": "compact_boundary", "uuid": "b", "parentUuid": null, "sessionId": ID, "compactMetadata": { "preservedMessages": { "uuids": kept, "allUuids": kept } } })
}

fn uuids(records: &[Value]) -> Vec<&str> {
    records.iter().filter_map(|r| r["uuid"].as_str()).collect()
}

#[test]
fn a_claude_session_is_cut_at_its_last_compaction_with_the_messages_that_kept() {
    let before = [message("user", "1", None), message("assistant", "2", Some("1"))];
    let after = [message("user", "s", Some("b")), message("assistant", "3", Some("s"))];
    let all: Vec<Value> = before.iter().cloned().chain([boundary(&["2"])]).chain(after.clone()).collect();
    assert_eq!(uuids(&claude_end(all.clone(), false).unwrap()), ["2", "b", "s", "3"]);
    // The kept message is not in what was read yet.
    assert!(claude_end(all[2..].to_vec(), false).is_none());
    // The user went back to before the compaction and on from there.
    let mut back = all;
    back.push(message("user", "4", Some("1")));
    assert!(claude_end(back, false).is_none());
    assert_eq!(claude_end(before.to_vec(), true).unwrap().len(), 2);
    assert!(claude_end(before.to_vec(), false).is_none());
}

#[test]
fn a_codex_thread_is_cut_at_its_last_compaction_with_its_turns_settings() {
    let r = |kind: &str| json!({ "type": kind, "payload": {} });
    let kinds = |records: Option<Vec<Value>>| records.map(|r| r.iter().map(|r| r["type"].as_str().unwrap().to_string()).collect::<Vec<_>>());
    let turn = [r("turn_context"), r("response_item"), r("compacted"), r("world_state")];
    assert_eq!(kinds(codex_end(turn.to_vec(), false)).unwrap(), ["turn_context", "compacted", "world_state"]);
    assert_eq!(kinds(codex_end(turn[1..].to_vec(), false)), None);
    let next = [turn.to_vec(), vec![r("turn_context")]].concat();
    assert_eq!(kinds(codex_end(next, false)).unwrap(), ["compacted", "world_state", "turn_context"]);
    assert_eq!(kinds(codex_end(vec![r("response_item")], false)), None);
}

#[test]
fn a_record_cut_off_at_either_end_is_left_out() {
    let file = std::env::temp_dir().join(format!("transfer-end-{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&file, "{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n{\"n\":").unwrap();
    assert_eq!(read_end(&file, 1000).unwrap(), (vec![json!({"n":1}), json!({"n":2}), json!({"n":3})], true));
    assert_eq!(read_end(&file, 15).unwrap(), (vec![json!({"n":3})], false));
    std::fs::remove_file(file).unwrap();
}

#[test]
fn a_summary_that_was_not_written_out_whole_is_noticed() {
    let summary = "The build number is 4471.\n".repeat(100);
    let plain = json!({ "summary": summary.trim(), "model": "gpt-6.3-astra", "truncated": false }).to_string();
    let sealed = format!("pool-compact-v1:pool-1:{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(vec![0u8; plain.len() + 28]));
    let length = sealed_length(&sealed).unwrap();
    assert_eq!(length, plain.len());
    assert!(is_whole(summary.trim(), length));
    assert!(!is_whole(&summary[..summary.len() / 2], length));
    assert!(!is_whole("", 0));
    assert_eq!(sealed_length("gAAAAABrMz7C"), None);
}

#[test]
fn the_copy_hears_what_changed_around_it() {
    let status = "# branch.oid 0123456789abcdef\n# branch.head main\n# branch.upstream origin/main\n# branch.ab +2 -0\n1 .M N... a\n? b\n";
    let left = describe("D:\\work", status);
    assert_eq!(left, "D:\\work was on main at 0123456789ab: 2 commits not pushed, 2 uncommitted files.");
    assert!(describe("D:\\work", "# branch.oid 01\n# branch.head x\n").contains("no upstream"));
    let text = arrival("desktop", "/work", Some(&left), Some("move \"it\""), "Go on.");
    assert!(text.starts_with("[Agent Pools copied this conversation here from desktop; this message is not from the user]"), "{text}");
    assert!(text.contains("in /work.") && text.contains("2 commits not pushed") && text.contains("\n\nGo on.\n\n") && text.contains("\"move 'it'\""), "{text}");
    assert!(arrival("desktop", "/work", None, None, "Go on.").contains("no new approval"));
}

#[test]
fn a_transfers_requests_are_checked() {
    let offer = |transfer: &str, folder: &str| Request::Offer { transfer: transfer.into(), app: App::Claude, folder: folder.into() }.check();
    assert!(offer(ID, "/work").is_ok());
    assert!(offer("../../x", "/work").is_err());
    assert!(offer(ID, "\\\\host\\share").unwrap_err().contains("network path"));
    let part = |index: usize, size: usize| Request::Part { transfer: ID.into(), index, data: "a".repeat(size) }.check();
    assert!(part(0, PART).is_ok() && part(0, PART + 1).is_err() && part(MAX_PARTS, 1).is_err());
    // With its envelope a part fits in what the gateway takes.
    let body = json!({ "to": "x".repeat(200), "request": Request::Part { transfer: ID.into(), index: MAX_PARTS, data: "a".repeat(PART) } }).to_string();
    assert!(body.len() < pools_gateway::bridge::MAX_BODY);
    let import = |parts: usize| Request::Import { transfer: ID.into(), title: "t".into(), parts, sha256: String::new() }.check();
    assert!(import(1).is_ok() && import(0).is_err() && import(MAX_PARTS + 1).is_err());
}

/// A client directory whose Claude profile is `<root>/<name>/claude`.
fn profile(root: &Path, name: &str) -> PathBuf {
    let profile = root.join(name);
    std::fs::create_dir_all(profile.join("claude").join("projects")).unwrap();
    std::fs::write(profile.join("model-picker-state.json"), json!({ "configDirectory": profile.join("claude") }).to_string()).unwrap();
    profile
}

#[tokio::test]
async fn only_the_machine_that_made_an_offer_can_go_on_with_it() {
    let root = std::env::temp_dir().join(format!("transfer-offer-{}", uuid::Uuid::new_v4().simple()));
    let there = profile(&root, "laptop");
    let settings = Settings::default();
    let request = async |from: &str, request: Request| handle(&there, &settings, from, json!(request)).await;
    let folder = there.to_string_lossy().into_owned();
    let offer = Request::Offer { transfer: ID.into(), app: App::Claude, folder: folder.clone() };
    assert_eq!(request("desktop", offer.clone()).await["ok"]["status"], "ready");
    assert!(request("desktop", offer).await["error"].as_str().unwrap().contains("could not take"), "an id is used once");
    let part = Request::Part { transfer: ID.into(), index: 0, data: "AAAA".into() };
    assert!(request("stranger", part.clone()).await["error"].as_str().unwrap().contains("no such transfer"));
    assert_eq!(request("desktop", part).await["ok"]["status"], "kept");
    let import = |parts: usize| Request::Import { transfer: ID.into(), title: "t".into(), parts, sha256: "00".into() };
    assert!(request("stranger", import(1)).await["error"].as_str().unwrap().contains("no such transfer"));
    assert!(request("desktop", import(1)).await["error"].as_str().unwrap().contains("did not arrive as it was sent"));
    assert!(!there.join(INCOMING).join(ID).exists(), "nothing is left of a failed one");
    assert!(std::fs::read_dir(there.join("claude").join("projects")).unwrap().next().is_none());
    let missing = Request::Offer { transfer: ID.into(), app: App::Claude, folder: there.join("none").to_string_lossy().into() };
    assert!(request("desktop", missing).await["error"].as_str().unwrap().contains("there is no folder"));
    std::fs::remove_dir_all(root).unwrap();
}

/// Two made-up machines and the gateway over real sockets, with a session of more than one part.
#[tokio::test]
async fn a_claude_session_is_copied_to_another_machine() {
    let root = std::env::temp_dir().join(format!("transfer-pair-{}", uuid::Uuid::new_v4().simple()));
    let mut config = pools_gateway::Config::new("pool.example.test", "http://127.0.0.1:9", "http://127.0.0.1:9");
    config.machine_hosts = vec!["127.0.0.1".into()];
    let clients: Vec<_> = ["desktop", "laptop"].map(|name| pools_gateway::Client { name: name.into(), key_sha256: pools_gateway::sha256(&format!("{name}-key")) }).into();
    config.clients = std::sync::Arc::new(move || clients.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(corten::serve_on(vec![listener], pools_gateway::app(config).unwrap()));
    let machine = |name: &str| {
        let profile = profile(&root, name);
        let key = profile.join("machine-key");
        crate::claude_client::key::store(&key, &format!("{name}-key"));
        std::fs::write(profile.join("splitter.json"), json!({"schema":"claude-splitter/v1","poolOrigin":origin,"port":8319,"bridge":{"keyFile":key,"claude":"no-such-claude"}}).to_string()).unwrap();
        profile
    };
    let (desktop, laptop) = (machine("desktop"), machine("laptop"));
    let settings = Settings::read(&desktop).unwrap();
    let work = laptop.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let receiver = tokio::spawn(receive(laptop.clone()));
    for _ in 0..100 {
        if super::super::peers(&desktop, &settings).await.unwrap()["online"] != json!([]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Text that does not compress, so it takes several parts.
    let noise: String = (0..20_000).map(|_| uuid::Uuid::new_v4().simple().to_string()).collect();
    let mut long = message("assistant", "2", Some("1"));
    long["message"]["content"] = noise.as_str().into();
    let title = json!({ "type": "custom-title", "customTitle": "Fix the login page", "sessionId": ID });
    let records = [json!({ "type": "bridge-session", "bridgeSessionId": "cse_1", "sessionId": ID }), message("user", "1", None), long, title];
    let source = desktop.join("claude").join("projects").join("D--work").join(format!("{ID}.jsonl"));
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, lines(&records)).unwrap();

    let order = |message: Option<&str>| Order { app: App::Claude, id: ID.into(), machine: "laptop".into(), folder: work.to_string_lossy().into(), message: message.map(String::from), user_said: None };
    let done = run(&desktop, &settings, order(None)).await.unwrap();
    assert_eq!((&done["status"], &done["title"]), (&json!("copied"), &json!("Fix the login page")), "{done}");
    assert!(done["sent_bytes"].as_u64().unwrap() > 2 * PART as u64, "{done}");
    let (id, folder) = (done["conversation_id"].as_str().unwrap(), done["folder"].as_str().unwrap());
    assert_ne!(id, ID);
    let project: String = folder.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let (copy, whole) = read_end(&laptop.join("claude").join("projects").join(project).join(format!("{id}.jsonl")), MAX_END).unwrap();
    assert!(whole && copy.iter().all(|r| r["sessionId"] == id && r["type"] != "bridge-session" && r.get("permissionMode").is_none()));
    assert_eq!(uuids(&copy), ["1", "2"]);
    assert_eq!((&copy[1]["cwd"], &copy[1]["message"]["content"]), (&json!(folder), &json!(noise)));
    assert_eq!(std::fs::read(&source).unwrap(), lines(&records), "the original is only read");
    assert!(std::fs::read_dir(laptop.join(INCOMING)).unwrap().next().is_none());

    // A copy that could not be started is still a copy.
    let done = run(&desktop, &settings, order(Some("Go on."))).await.unwrap();
    assert_eq!(done["status"], "copied");
    assert!(done["not_started"].as_str().unwrap().contains("no-such-claude"), "{done}");
    receiver.abort();
    std::fs::remove_dir_all(root).unwrap();
}