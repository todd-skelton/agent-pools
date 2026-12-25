//! The pool's alerts (an account that needs a new sign-in, a reset that failed) for the machines
//! `install.json` `alertMachines` names. The service writes each one to `logs/toasts.jsonl`; a
//! named machine asks for those after the last it showed and shows them as its own
//! notifications. Alerts name accounts, so every other machine is told there is nothing here.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// How much of the log's end is read: far more than [`MOST`] alerts.
const TAIL: u64 = 64 * 1024;
/// The most alerts one answer has, the newest ones: a machine that was off for a week gets the
/// current ones, not the week's.
pub const MOST: usize = 10;

/// Where the alerts are and who may read them.
#[derive(Clone, Debug, Default)]
pub struct Alerts {
    pub file: Option<PathBuf>,
    pub machines: Vec<String>,
}

impl Alerts {
    /// `{ "latest", "alerts" }` for `machine`, or nothing when it may not read them. `after` is
    /// the `latest` of the answer before; without one the answer only has `latest`, so a machine
    /// starts with the alerts to come. An error is a log that did not read, not an empty one.
    pub fn answer(&self, machine: &str, after: Option<&str>) -> Option<std::io::Result<Value>> {
        let file = self.file.as_deref().filter(|_| self.machines.iter().any(|m| m.eq_ignore_ascii_case(machine)))?;
        Some(tail(file).map(|alerts| {
            let latest = alerts.last().map_or("", |a| a["at"].as_str().unwrap_or_default());
            // `at` is always `2026-01-02T03:04:05.678Z`, so its text sorts as its time does.
            let new: Vec<&Value> = after.map_or_else(Vec::new, |after| alerts.iter().filter(|a| a["at"].as_str().is_some_and(|at| at > after)).collect());
            json!({ "latest": latest, "alerts": new[new.len().saturating_sub(MOST)..] })
        }))
    }
}

/// The alerts at the log's end, oldest first. No log yet is no alerts yet.
fn tail(file: &Path) -> std::io::Result<Vec<Value>> {
    let mut log = match std::fs::File::open(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        log => log?,
    };
    let start = log.metadata()?.len().saturating_sub(TAIL);
    log.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    log.take(TAIL).read_to_end(&mut bytes)?;
    // A line the read starts or ends inside is not JSON, and is left out like any other such line.
    Ok(bytes
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|a| a["at"].is_string() && a["title"].is_string())
        .map(|a| json!({ "at": a["at"], "title": a["title"], "body": a["body"].as_str().unwrap_or_default() }))
        .collect())
}
