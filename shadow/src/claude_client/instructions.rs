//! Puts the instructions the pool's owner shares (`crate::shared_instructions`) where this
//! machine's Codex and Claude read them, and keeps them current:
//!
//! | Shared | Here |
//! |---|---|
//! | the working rules | a marked block at the top of Codex's `AGENTS.md`; Claude's `CLAUDE.md` gets a block that names that file, or the rules themselves without Codex |
//! | Codex's base instructions | a file in the client directory, as Codex's `model_instructions_file` |
//! | a Claude output style | `output-styles/agent-pools.md`, as Claude's `outputStyle` |
//!
//! What a machine alone needs goes below the block and is never touched. A setting or a style of
//! the user's own stays. When the pool does not answer, or stops sharing, what is there stays;
//! `"instructions": false` in `splitter.json` takes it out.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::bridge::{Codex, Settings};
use super::{notice, private, skill};
use crate::shared_instructions::{CODEX, Document, MARK, RULES, STYLE};

const PATH: &str = "/v1/agent-pools/instructions";
/// The revision in place, and what became of each setting: `added`, or `kept` when it was the user's.
const STATE: &str = "instructions.json";
const FIRST: Duration = Duration::from_secs(20);
const EVERY: Duration = Duration::from_secs(15 * 60);
/// After a refused key, which counts towards the gateway's lockout of this address.
const REFUSED: Duration = Duration::from_secs(3600);
const STYLE_NAME: &str = "Agent Pools";

fn begin() -> String {
    format!("<!-- >>> {MARK} (managed; edits inside are replaced, keep this machine's own below) >>> -->")
}
fn end() -> String {
    format!("<!-- <<< {MARK} <<< -->")
}
fn style_mark() -> String {
    format!("<!-- {MARK}: an update replaces changes made here -->")
}

fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::other(message.into())
}

/// `text` with `body` as its managed block, or without one. Everything else stays as it is.
fn with_block(text: &str, body: Option<&str>) -> Result<String, String> {
    with_marked(text, &begin(), &end(), body)
}

/// The same with a block between other markers.
pub(super) fn with_marked(text: &str, begin: &str, end: &str, body: Option<&str>) -> Result<String, String> {
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let block = body.map(|b| format!("{begin}\n{}\n{end}\n", b.trim()).replace('\n', nl));
    let (before, after) = match (text.matches(begin).count(), text.matches(end).count()) {
        (0, 0) => ("", text),
        (1, 1) => {
            let (before, rest) = text.split_once(begin).unwrap_or_default();
            let (_, after) = rest.split_once(end).ok_or("the managed block's markers are out of order")?;
            (before, after)
        }
        _ => return Err("the managed block's markers are damaged".into()),
    };
    let after = after.trim_start_matches(['\r', '\n']);
    Ok(match block {
        Some(block) if after.is_empty() => format!("{before}{block}"),
        Some(block) => format!("{before}{block}{nl}{after}"),
        None => format!("{before}{after}"),
    })
}

fn read_or_empty(file: &Path) -> std::io::Result<String> {
    match std::fs::read_to_string(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        other => other,
    }
}

/// Writes `text` to `file`, or removes the file for an empty one, with what was there in `backups`.
fn replace(profile: &Path, file: &Path, before: &str, text: &str) -> std::io::Result<bool> {
    if before == text {
        return Ok(false);
    }
    if !before.is_empty() {
        let backup = profile.join("backups").join(format!("instructions-{}", uuid::Uuid::new_v4().simple()));
        private::directory(&backup)?;
        private::write(&backup.join(file.file_name().unwrap_or_default()), before.as_bytes())?;
    }
    // A link (someone's dotfiles) stays one; the file it names is written.
    let file = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    if text.is_empty() {
        std::fs::remove_file(file)?;
    } else {
        std::fs::create_dir_all(file.parent().unwrap_or(profile))?;
        private::write(&file, text.as_bytes())?;
    }
    Ok(true)
}

fn set_block(profile: &Path, file: &Path, body: Option<&str>) -> std::io::Result<bool> {
    let before = read_or_empty(file)?;
    let after = with_block(&before, body).map_err(|e| invalid(format!("{}: {e}; left untouched", file.display())))?;
    replace(profile, file, &before, &after)
}

/// Whether `text`, a `CLAUDE.md` in `directory`, names `file` in a line of its own outside the block.
fn imports(text: &str, directory: &Path, file: &Path) -> bool {
    let own = with_block(text, None).unwrap_or_default();
    own.lines().filter_map(|l| l.trim().strip_prefix('@')).any(|named| {
        let named = match named.strip_prefix("~/") {
            Some(rest) => skill::home().unwrap_or_default().join(rest),
            None => directory.join(named),
        };
        matches!((std::fs::canonicalize(named), std::fs::canonicalize(file)), (Ok(a), Ok(b)) if a == b)
    })
}

fn state(profile: &Path) -> Map<String, Value> {
    crate::live::read_json(&profile.join(STATE)).ok().and_then(|s| s.as_object().cloned()).unwrap_or_default()
}
fn save(profile: &Path, state: &Map<String, Value>) -> std::io::Result<()> {
    private::write(&profile.join(STATE), json!(state).to_string().as_bytes())
}

/// The rules, in both apps' files. Whether anything changed.
fn put_rules(profile: &Path, rules: Option<&str>, claude: &Path, codex: Option<&Path>) -> std::io::Result<bool> {
    let own = claude.join("CLAUDE.md");
    let mut changed = false;
    let mut body = rules.map(String::from);
    if let Some(codex) = codex {
        let agents = codex.join(RULES);
        changed |= set_block(profile, &agents, rules)?;
        let named = agents.to_string_lossy().replace('\\', "/");
        if rules.is_none() || imports(&read_or_empty(&own)?, claude, &agents) {
            body = None;
        } else if !named.contains(char::is_whitespace) {
            // One text for both, with what this machine adds to it.
            body = Some(format!("@{named}"));
        }
    }
    Ok(changed | set_block(profile, &own, body.as_deref())?)
}

/// The output style, and Claude's setting for it when the user has none.
fn put_style(profile: &Path, style: Option<&str>, claude: &Path, state: &mut Map<String, Value>) -> std::io::Result<bool> {
    let file = claude.join("output-styles").join("agent-pools.md");
    let before = read_or_empty(&file)?;
    if !before.is_empty() && !before.contains(&style_mark()) {
        state.insert("style".into(), "kept".into());
        return Ok(false);
    }
    let Some(style) = style else {
        if state.remove("style").is_some_and(|s| s == "added") {
            notice::change(profile, claude, |settings| Ok(settings.get("outputStyle").is_some_and(|s| s == STYLE_NAME) && settings.shift_remove("outputStyle").is_some()))?;
        }
        return if before.is_empty() { Ok(false) } else { replace(profile, &file, &before, "") };
    };
    let changed = replace(profile, &file, &before, &format!("{}\n\n{}\n", style.trim(), style_mark()))?;
    // Once: a setting the user takes out stays out.
    if !state.contains_key("style") {
        let mut set = "kept";
        notice::change(profile, claude, |settings| {
            if settings.contains_key("outputStyle") {
                return Ok(false);
            }
            settings.insert("outputStyle".into(), STYLE_NAME.into());
            set = "added";
            Ok(true)
        })?;
        state.insert("style".into(), set.into());
    }
    Ok(changed)
}

const CODEX_KEY: &str = "model_instructions_file";

/// Asks Codex for its setting and has it write what `change` answers, if anything. Whether it did.
async fn change_codex(program: &str, change: impl FnOnce(&Value) -> Option<Value>) -> Result<bool, String> {
    let mut codex = Codex::start(program).await?;
    let now = codex.request("config/read", json!({})).await?["config"][CODEX_KEY].take();
    let done = match change(&now) {
        Some(value) => codex.request("config/value/write", json!({ "keyPath": CODEX_KEY, "value": value, "mergeStrategy": "replace" })).await.map(|_| true),
        None => Ok(false),
    };
    codex.close().await;
    done
}

/// Codex's base instructions, and its setting for them when the user has none. Codex itself edits
/// its settings, which it also does as it runs.
async fn put_codex(profile: &Path, text: Option<&str>, program: &str, state: &mut Map<String, Value>) -> std::io::Result<bool> {
    let file = profile.join("shared").join(CODEX);
    let ours = |now: &Value| now.as_str().is_some_and(|p| Path::new(p) == file);
    let Some(text) = text else {
        // Codex does not start without a file its settings name, so the setting goes first.
        if state.get("codex").is_some_and(|s| s == "added") {
            change_codex(program, |now| ours(now).then_some(Value::Null)).await.map_err(invalid)?;
        }
        state.remove("codex");
        return match std::fs::remove_file(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            done => done.map(|()| true),
        };
    };
    let changed = read_or_empty(&file)? != text;
    if changed {
        private::directory(&profile.join("shared"))?;
        private::write(&file, text.as_bytes())?;
    }
    if !state.contains_key("codex") {
        let path = json!(file.to_string_lossy());
        let added = change_codex(program, |now| now.is_null().then_some(path)).await.map_err(invalid)?;
        state.insert("codex".into(), if added { "added" } else { "kept" }.into());
    }
    Ok(changed)
}

/// Puts `shared` in place, or takes everything out. Whether anything changed.
async fn place(profile: &Path, shared: Option<&Document>, claude: &Path, codex: Option<&Path>, program: &str) -> std::io::Result<bool> {
    let file = |name: &str| shared.and_then(|d| d.files.get(name)).map(String::as_str);
    let mut state = state(profile);
    let mut changed = put_rules(profile, file(RULES), claude, codex)?;
    let style = put_style(profile, file(STYLE), claude, &mut state);
    let base = match codex {
        Some(_) if file(CODEX).is_some() || state.contains_key("codex") => put_codex(profile, file(CODEX), program, &mut state).await,
        _ => Ok(false),
    };
    // What one of them did is kept when the other fails; the next pass tries again.
    let done = style.and_then(|style| base.map(|base| style | base));
    match (shared, &done) {
        (Some(shared), Ok(_)) => drop(state.insert("revision".into(), shared.revision.into())),
        (None, Ok(_)) => state.clear(),
        _ => {}
    }
    if state.is_empty() {
        let _ = std::fs::remove_file(profile.join(STATE));
    } else {
        save(profile, &state)?;
    }
    changed |= done?;
    Ok(changed)
}

/// One pass: what it found, and how long until the next.
async fn sync(profile: &Path) -> std::io::Result<(String, Duration)> {
    let Some(claude) = super::models::managed_directory(profile) else { return Ok(("claude-models does not manage this profile".into(), EVERY)) };
    let settings = Settings::read(profile)?;
    let codex: Option<PathBuf> = skill::apps(&claude).into_iter().nth(1);
    let program = settings.program("codex");
    if super::config(profile)?["instructions"] == false {
        if profile.join(STATE).exists() {
            place(profile, None, &claude, codex.as_deref(), &program).await?;
        }
        return Ok(("turned off here".into(), EVERY));
    }
    let (status, bytes) = super::models::pool_call(profile, &settings.key(profile), reqwest::Method::GET, PATH, None, 1024 * 1024, Duration::from_secs(30)).await?;
    match status {
        200 => {}
        404 => return Ok(("the pool shares none with this machine".into(), EVERY)),
        401 | 403 | 429 => return Ok((format!("the pool answered HTTP {status}"), REFUSED)),
        _ => return Err(invalid(format!("the pool answered HTTP {status}"))),
    }
    let shared: Document = serde_json::from_slice(&bytes).map_err(|_| invalid("the pool's shared instructions did not read"))?;
    shared.check().map_err(invalid)?;
    if place(profile, Some(&shared), &claude, codex.as_deref(), &program).await? {
        super::log(profile, json!({"route":"instructions","changed":true,"revision":shared.revision}));
    }
    // Codex reads only the first of the two that has any text.
    let hidden = codex.is_some_and(|c| read_or_empty(&c.join("AGENTS.override.md")).is_ok_and(|t| !t.trim().is_empty()));
    let note = if hidden { ", but Codex reads AGENTS.override.md instead" } else { "" };
    Ok((format!("revision {} is in place{note}", shared.revision), EVERY))
}

/// Keeps them current for as long as the splitter runs.
pub(super) async fn keep(profile: PathBuf) {
    let mut last = None;
    tokio::time::sleep(FIRST).await;
    loop {
        let (state, pause) = sync(&profile).await.unwrap_or_else(|e| (format!("error: {e}"), EVERY));
        // A change of state once, not every pass.
        if last.as_ref() != Some(&state) {
            super::log(&profile, json!({"route":"instructions","state":state}));
            last = Some(state);
        }
        tokio::time::sleep(pause).await;
    }
}

/// `instructions sync <client-dir>`: one pass now.
pub async fn command(args: &[String]) -> std::io::Result<()> {
    let ["sync", profile] = args.iter().map(String::as_str).collect::<Vec<_>>()[..] else {
        return Err(invalid("usage: instructions sync <client-dir>"));
    };
    super::update::attach_console();
    println!("Shared instructions: {}", sync(&std::path::absolute(profile)?).await?.0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(revision: u64, rules: &str) -> Document {
        let files = [(RULES, rules), (STYLE, "---\nname: Agent Pools\n---\nstyle")].map(|(n, t)| (n.to_string(), t.to_string()));
        Document { format: "shared-instructions/v1".into(), revision, approved_by: "Owner".into(), approved_at: String::new(), files: files.into() }
    }

    #[test]
    fn the_block_goes_first_and_the_rest_of_the_file_stays() {
        for own in ["", "## Mine\n\n- keep\n", "## Mine\r\n- keep\r\n"] {
            let once = with_block(own, Some("rule\n")).unwrap();
            assert!(once.starts_with(&begin()) && once.ends_with(if own.is_empty() { "-->\n" } else { own }), "{once:?}");
            assert_eq!(with_block(&once, Some("rule")).unwrap(), once);
            assert_eq!(with_block(&once, None).unwrap(), own);
            assert_eq!(own.contains("\r\n"), !once.replace("\r\n", "").contains('\n') && once.contains("\r\n"));
        }
        let moved = format!("above\n{}\nedited\n{}\nbelow\n", begin(), end());
        assert_eq!(with_block(&moved, Some("new")).unwrap(), format!("above\n{}\nnew\n{}\n\nbelow\n", begin(), end()));
        for damaged in [begin(), format!("{}\n{}", end(), begin()), format!("{0}\n{0}\n{1}", begin(), end())] {
            assert!(with_block(&damaged, Some("x")).is_err(), "{damaged}");
        }
    }

    #[tokio::test]
    async fn both_apps_get_the_rules_once_and_give_them_back() {
        let root = std::env::temp_dir().join(format!("client-instructions-{}", uuid::Uuid::new_v4().simple()));
        let (profile, claude, codex) = (root.join("client"), root.join("claude"), root.join("codex"));
        for d in [&profile, &claude, &codex] { std::fs::create_dir_all(d).unwrap(); }
        let read = |f: &Path| std::fs::read_to_string(f).unwrap_or_default();
        let (agents, own, settings) = (codex.join("AGENTS.md"), claude.join("CLAUDE.md"), claude.join("settings.json"));
        std::fs::write(&agents, "## This machine\n").unwrap();
        std::fs::write(&settings, r#"{"model":"opus"}"#).unwrap();
        let put = async |doc: Option<&Document>| place(&profile, doc, &claude, Some(&codex), "no-such-codex").await.unwrap();

        assert!(put(Some(&shared(1, "rule one"))).await);
        assert!(read(&agents).contains("rule one") && read(&agents).ends_with("\n\n## This machine\n"), "{}", read(&agents));
        assert!(read(&own).contains(&format!("@{}", agents.to_string_lossy().replace('\\', "/"))) && !read(&own).contains("rule one"));
        assert_eq!(crate::live::read_json(&settings).unwrap(), json!({"model":"opus","outputStyle":"Agent Pools"}));
        assert!(!put(Some(&shared(1, "rule one"))).await, "the same revision writes nothing");
        assert!(put(Some(&shared(2, "rule two"))).await);
        assert!(read(&agents).contains("rule two") && !read(&agents).contains("rule one"));
        assert_eq!(state(&profile)["revision"], 2);

        assert!(put(None).await);
        assert_eq!((read(&agents).as_str(), own.exists(), profile.join(STATE).exists()), ("## This machine\n", false, false));
        assert_eq!(crate::live::read_json(&settings).unwrap(), json!({"model":"opus"}));

        // An import of the user's own is enough, and their style and setting stay.
        std::fs::write(&own, format!("@{}\n", agents.to_string_lossy().replace('\\', "/"))).unwrap();
        let style = claude.join("output-styles/agent-pools.md");
        std::fs::write(&style, "mine").unwrap();
        put(Some(&shared(3, "rule three"))).await;
        assert!(!read(&own).contains(MARK), "{}", read(&own));
        assert_eq!((read(&style).as_str(), crate::live::read_json(&settings).unwrap()), ("mine", json!({"model":"opus"})));
        put(None).await;
        assert_eq!(read(&style), "mine");

        // Without Codex, Claude gets the rules themselves.
        std::fs::remove_file(&own).unwrap();
        place(&profile, Some(&shared(4, "rule four")), &claude, None, "no-such-codex").await.unwrap();
        assert!(read(&own).contains("rule four"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
