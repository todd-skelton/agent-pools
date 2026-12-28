//! `shared-instructions.json`: the instructions the pool's owner shares with their machines, so a
//! new one needs no copy made by hand. The pool host records them here, the gateway hands them to
//! the machines `install.json` `instructionMachines` names, and the splitter puts them in place
//! (`claude_client::instructions`). They are the owner's own words, so they are never in the
//! repository or a client release.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use pool_core::js;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::known_resets::document;

pub const FILE: &str = "shared-instructions.json";
pub const SETTING: &str = "instructionMachines";
const FORMAT: &str = "shared-instructions/v1";
pub const HISTORY: &str = "state/shared-instructions-history";

/// The working rules both apps read: a part of Codex's `AGENTS.md`, which Claude's `CLAUDE.md` names.
pub const RULES: &str = "AGENTS.md";
/// Codex's `model_instructions_file`.
pub const CODEX: &str = "codex-instructions.md";
/// A Claude output style.
pub const STYLE: &str = "output-style.md";
/// Each file with the most bytes it may have. Codex reads 32 KiB of `AGENTS.md` files in all, and a
/// machine's and a project's own come after the rules.
const FILES: [(&str, usize); 3] = [(RULES, 20 * 1024), (CODEX, 64 * 1024), (STYLE, 64 * 1024)];
/// Every marker the client writes holds this, so no text may.
pub const MARK: &str = "agent-pools shared instructions";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Document {
    pub format: String,
    pub revision: u64,
    pub approved_by: String,
    pub approved_at: String,
    pub files: BTreeMap<String, String>,
}

impl Document {
    /// Refuses a document no client could put in place. A name this build does not know is another
    /// build's business.
    pub fn check(&self) -> Result<(), String> {
        if self.format != FORMAT {
            return Err(format!("format is not {FORMAT}"));
        }
        if !self.files.contains_key(RULES) {
            return Err(format!("{RULES} is missing"));
        }
        for (name, most) in FILES {
            let Some(text) = self.files.get(name) else { continue };
            if text.trim().is_empty() || text.len() > most {
                return Err(format!("{name} is empty or over {most} bytes"));
            }
            if text.contains(MARK) || text.contains('\0') {
                return Err(format!("{name} holds a marker of the client's or a NUL"));
            }
        }
        Ok(())
    }
}

pub fn read(root: &Path) -> Result<Option<Document>, String> {
    document(&root.join(FILE))?.map(|v| serde_json::from_value(v).map_err(|e| format!("{FILE}: {e}"))).transpose()
}

/// Records the files of `from`, keeping the revision before in `state/shared-instructions-history`.
/// Answers the revision written, or the one there is when nothing changed.
fn write(root: &Path, from: &Path, by: &str, now: f64) -> Result<u64, String> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if !FILES.iter().any(|(known, _)| *known == name) {
            return Err(format!("{name} is none of {}", FILES.map(|(n, _)| n).join(", ")));
        }
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{name}: {e}"))?;
        files.insert(name, text.trim_start_matches('\u{feff}').replace("\r\n", "\n"));
    }
    let before = read(root)?;
    if let Some(same) = before.as_ref().filter(|b| b.files == files) {
        return Ok(same.revision);
    }
    let revision = before.as_ref().map_or(0, |b| b.revision) + 1;
    let new = Document { format: FORMAT.into(), revision, approved_by: by.into(), approved_at: js::iso(now), files };
    new.check()?;
    let save = |rel: PathBuf, doc: &Document| crate::writer::publisher::write_json_atomic(&root.join(&rel), &json!(doc)).map_err(|e| format!("{}: {e}", rel.display()));
    if let Some(before) = &before {
        std::fs::create_dir_all(root.join(HISTORY)).map_err(|e| format!("{HISTORY}: {e}"))?;
        save(Path::new(HISTORY).join(format!("revision-{}.json", before.revision)), before)?;
    }
    save(FILE.into(), &new)?;
    Ok(revision)
}

const USAGE: &str = "usage: shared-instructions set <root> <directory> <approved by> [--live], or shared-instructions check <root> [--live]";

/// `shared-instructions`: `set` records the files of a directory, `check` checks the recorded ones.
pub fn command(args: &[String]) -> std::io::Result<()> {
    let live = args.iter().any(|a| a == "--live");
    let plain: Vec<&str> = args.iter().map(String::as_str).filter(|a| !a.starts_with("--")).collect();
    let open = |root: &str| crate::live::Install::open(Path::new(root), &PathBuf::from(crate::env_or("AGENT_POOLS_ROOT", crate::LIVE_ROOT)), live);
    let fail = std::io::Error::other::<String>;
    match plain.as_slice() {
        ["set", root, from, by] if !by.trim().is_empty() => {
            let revision = write(&open(root)?.root, Path::new(from), by, crate::watch::now_ms()).map_err(fail)?;
            println!("shared instructions: revision {revision} recorded");
            Ok(())
        }
        ["check", root] => {
            let install = open(root)?;
            let recorded = read(&install.root).map_err(fail)?.ok_or_else(|| fail(format!("{FILE} is missing")))?;
            recorded.check().map_err(fail)?;
            let sizes: Vec<String> = recorded.files.iter().map(|(name, text)| format!("{name} ({} bytes)", text.len())).collect();
            println!("shared instructions: revision {} is valid: {}", recorded.revision, sizes.join(", "));
            println!("machines: {}", install.settings().get(SETTING).unwrap_or(&json!([])));
            Ok(())
        }
        _ => Err(fail(USAGE.into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_revision_keeps_the_one_before_and_a_refused_one_changes_nothing() {
        let root = std::env::temp_dir().join(format!("shared-instructions-{}", uuid::Uuid::new_v4().simple()));
        let from = root.join("from");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(root.join("state")).unwrap();
        let put = |name: &str, text: &str| std::fs::write(from.join(name), text).unwrap();
        put(STYLE, "a style");
        assert!(write(&root, &from, "Owner", 0.0).unwrap_err().contains("AGENTS.md is missing"));
        put(RULES, "\u{feff}rule one\r\nrule two\r\n");
        assert_eq!(write(&root, &from, "Owner", 0.0), Ok(1));
        let first = read(&root).unwrap().unwrap();
        assert_eq!((first.files[RULES].as_str(), first.approved_by.as_str()), ("rule one\nrule two\n", "Owner"));
        assert_eq!(write(&root, &from, "Owner", 9.0), Ok(1), "the same text is no new revision");
        put(RULES, "other rules");
        assert_eq!(write(&root, &from, "Owner", 0.0), Ok(2));
        assert_eq!(document(&root.join(HISTORY).join("revision-1.json")).unwrap().unwrap(), json!(first));
        let second = read(&root).unwrap().unwrap();
        for (name, text, why) in [(RULES, "x".repeat(20 * 1024 + 1), "over"), (RULES, " ".into(), "empty"), (RULES, format!("a {MARK}"), "marker"), ("notes.md", "x".into(), "none of")] {
            put(name, &text);
            let refused = write(&root, &from, "Owner", 0.0).unwrap_err();
            assert!(refused.contains(why), "{refused}");
        }
        assert_eq!(read(&root).unwrap().unwrap(), second);
        std::fs::remove_dir_all(root).unwrap();
    }
}
