//! `state/work.jsonl`: declared-work events ([`pool_core::work`]), one JSON object per line,
//! appended under a lock so concurrent writes cannot interleave. A line that does not parse
//! (a torn last write) is skipped. Declarations are records, never refused for capacity.

use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use pool_core::work::{self, Declaration};
use serde_json::Value;

pub const FILE: &str = "state/work.jsonl";
static LOCK: Mutex<()> = Mutex::new(());

/// Why a write was not recorded.
pub enum Refusal {
    /// The input is malformed, or names an undeclared id without its required fields.
    Invalid(String),
    /// The file could not be read or appended.
    Io(String),
}

/// Every event in the log; none when it does not exist yet.
pub fn read(root: &Path) -> Result<Vec<Value>, String> {
    let path = root.join(FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(Value::is_object).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Checks one write, appends its event, and returns the declaration as it now reads.
pub fn declare(root: &Path, input: &Value, now: f64) -> Result<Declaration, Refusal> {
    let event = work::event(input, now).map_err(Refusal::Invalid)?;
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let events = read(root).map_err(Refusal::Io)?;
    let declaration = work::preview(&events, &event).map_err(Refusal::Invalid)?;
    let path = root.join(FILE);
    let mut line = pool_core::js::stringify(&event);
    line.push('\n');
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| f.write_all(line.as_bytes()))
        .map_err(|e| Refusal::Io(format!("{}: {e}", path.display())))?;
    Ok(declaration)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn appends_and_reads_back_declarations() {
        let dir = std::env::temp_dir().join(format!("work-log-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let now = 1_796_400_000_000.0;
        assert!(matches!(declare(&dir, &json!({ "id": "w1" }), now), Err(Refusal::Invalid(_))));
        let d = declare(&dir, &json!({ "id": "w1", "project": "p", "kind": "review", "provider": "codex" }), now).ok().unwrap();
        assert_eq!(d.started_at, now);
        declare(&dir, &json!({ "id": "w1", "rootSid": "s1", "ended": true }), now + 1000.0).ok().unwrap();
        std::fs::OpenOptions::new().append(true).open(dir.join(FILE)).unwrap().write_all(b"{\"torn\":").unwrap();
        let events = read(&dir).unwrap();
        assert_eq!(events.len(), 2);
        let list = work::declarations(&events);
        assert_eq!(list[0].root_sid.as_deref(), Some("s1"));
        assert_eq!(list[0].ended_at, Some(now + 1000.0));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
