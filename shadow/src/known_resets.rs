//! `state/known-resets.json`: the resets a provider announced, as the owner recorded them
//! ([`pool_core::forecast::known`]). The forecast reads the file on every refresh.

use std::path::Path;
use std::sync::Mutex;

use pool_core::forecast::known::{self, KnownReset};
use serde_json::{Value, json};

pub const FILE: &str = "state/known-resets.json";
static LOCK: Mutex<()> = Mutex::new(());

/// Why a write was not recorded.
#[derive(Debug)]
pub enum Refusal {
    Invalid(String),
    Io(String),
}

/// The recorded resets, soonest first; none when there is no file yet.
pub fn read(root: &Path) -> Result<Vec<KnownReset>, String> {
    Ok(document(&root.join(FILE))?.map(|d| known::list(&d)).unwrap_or_default())
}

/// A JSON document the owner's writes keep, `None` before the first one.
pub fn document(path: &Path) -> Result<Option<Value>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Records `{ provider, at, note? }`, or takes one off with `{ id, remove: true }`. Answers the
/// list as it now is.
pub fn write(root: &Path, input: &Value, now: f64) -> Result<Vec<KnownReset>, Refusal> {
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // An unreadable file is an error, not an empty list to write over it.
    let mut list = read(root).map_err(Refusal::Io)?;
    if input["remove"] == json!(true) {
        let id = input["id"].as_str().unwrap_or_default();
        let before = list.len();
        list.retain(|r| r.id != id);
        if list.len() == before {
            return Err(Refusal::Invalid("No known reset has that id".into()));
        }
    } else {
        let new = known::entry(input, now).map_err(Refusal::Invalid)?;
        list = known::add(list, new, now);
    }
    crate::writer::publisher::write_json_atomic(&root.join(FILE), &known::document(&list)).map_err(|e| Refusal::Io(format!("{FILE}: {e}")))?;
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_lists_and_removes() {
        let dir = std::env::temp_dir().join(format!("known-resets-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let now = pool_core::js::date_parse("2026-12-26T01:00:00Z").unwrap();
        assert!(read(&dir).unwrap().is_empty());
        for bad in [
            json!({ "provider": "codex", "at": "2026-12-26T16:00:00" }),
            json!({ "provider": "codex", "at": "2026-12-25T16:00:00Z" }),
            json!({ "provider": "codex", "at": "2027-03-25T16:00:00Z" }),
            json!({ "provider": "other", "at": "2026-12-26T16:00:00Z" }),
            json!({ "id": "codex@none", "remove": true }),
        ] {
            assert!(matches!(write(&dir, &bad, now), Err(Refusal::Invalid(_))), "{bad}");
        }
        let input = json!({ "provider": "codex", "at": "2026-12-26T16:00:00-08:00", "note": " by 4 pm " });
        let list = write(&dir, &input, now).unwrap();
        assert_eq!(list[0].id, "codex@2026-12-27T00:00:00.000Z");
        assert_eq!(list[0].note.as_deref(), Some("by 4 pm"));
        // Again: one entry, still added when it was first recorded.
        assert_eq!(write(&dir, &input, now + 1000.0).unwrap(), list);
        assert_eq!(read(&dir).unwrap(), list);
        assert!(write(&dir, &json!({ "id": list[0].id, "remove": true }), now).unwrap().is_empty());
        std::fs::write(dir.join(FILE), "{").unwrap();
        assert!(matches!(write(&dir, &input, now), Err(Refusal::Io(_))));
        assert_eq!(std::fs::read_to_string(dir.join(FILE)).unwrap(), "{");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
