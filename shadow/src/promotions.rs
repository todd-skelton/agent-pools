//! `state/promotions.json`: usage promotions as the owner recorded them
//! ([`pool_core::forecast::promo`]). The forecast and the value report read the file every time
//! they are built.

use std::path::Path;
use std::sync::Mutex;

use pool_core::forecast::promo::{self, Promotion};
use serde_json::{Value, json};

use crate::known_resets::{Refusal, document};

pub const FILE: &str = "state/promotions.json";
static LOCK: Mutex<()> = Mutex::new(());

/// The recorded promotions, soonest first; none when there is no file yet.
pub fn read(root: &Path) -> Result<Vec<Promotion>, String> {
    Ok(document(&root.join(FILE))?.map(|d| promo::list(&d)).unwrap_or_default())
}

/// Records `{ provider, from, until, factor, note? }`, or takes one off with
/// `{ id, remove: true }`. Answers the list as it now is.
pub fn write(root: &Path, input: &Value, now: f64) -> Result<Vec<Promotion>, Refusal> {
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // An unreadable file is an error, not an empty list to write over it.
    let mut list = read(root).map_err(Refusal::Io)?;
    if input["remove"] == json!(true) {
        let id = input["id"].as_str().unwrap_or_default();
        let before = list.len();
        list.retain(|p| p.id != id);
        if list.len() == before {
            return Err(Refusal::Invalid("No promotion has that id".into()));
        }
    } else {
        let new = promo::entry(input, now).map_err(Refusal::Invalid)?;
        list = promo::add(list, new).map_err(Refusal::Invalid)?;
    }
    crate::writer::publisher::write_json_atomic(&root.join(FILE), &promo::document(&list)).map_err(|e| Refusal::Io(format!("{FILE}: {e}")))?;
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_changes_and_removes() {
        let dir = std::env::temp_dir().join(format!("promotions-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let now = pool_core::js::date_parse("2026-12-26T18:00:00Z").unwrap();
        let input = |from: &str, until: &str, factor: Value| json!({ "provider": "claude", "from": from, "until": until, "factor": factor });
        let (from, until) = ("2026-12-21T11:00:00-08:00", "2027-01-03T16:00:00-08:00");
        assert!(read(&dir).unwrap().is_empty());
        for bad in [
            input("2026-12-21T11:00:00", until, json!(2)),
            input(until, from, json!(2)),
            input(from, "2027-06-03T16:00:00-08:00", json!(2)),
            input(from, until, json!(1)),
            input(from, until, json!(50)),
            input(from, until, json!("2")),
            json!({ "provider": "other", "from": from, "until": until, "factor": 2 }),
            json!({ "id": "claude@none", "remove": true }),
        ] {
            assert!(matches!(write(&dir, &bad, now), Err(Refusal::Invalid(_))), "{bad}");
        }
        let list = write(&dir, &input(from, until, json!(2)), now).unwrap();
        assert_eq!(list[0].id, "claude@2026-12-21T19:00:00.000Z");
        assert_eq!(read(&dir).unwrap(), list);
        // Another at the same time is refused; the same one is recorded again with a new end.
        assert!(matches!(write(&dir, &input("2026-12-30T00:00:00Z", until, json!(3)), now), Err(Refusal::Invalid(_))));
        let ended = write(&dir, &input(from, "2026-12-24T00:00:00Z", json!(2)), now + 1000.0).unwrap();
        assert_eq!((ended.len(), ended[0].added_at, ended[0].status(now)), (1, now, "ended"));
        assert!(write(&dir, &json!({ "id": list[0].id, "remove": true }), now).unwrap().is_empty());
        std::fs::write(dir.join(FILE), "{").unwrap();
        assert!(matches!(write(&dir, &input(from, until, json!(2)), now), Err(Refusal::Io(_))));
        assert_eq!(std::fs::read_to_string(dir.join(FILE)).unwrap(), "{");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
