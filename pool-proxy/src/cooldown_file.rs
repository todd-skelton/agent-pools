//! The running cooldowns on disk, so that a restart does not ask every spent account again.
//!
//! The Go proxy writes one `.cds` file per account beside the credentials. This is one file in the
//! same format for all of them, which Go reads too.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::account_runtime::{go_time, CooldownRecord, Millis};
use crate::credential_store::write_whole;

pub(crate) const NAME: &str = "cooldowns.cds";

#[derive(Deserialize, Serialize)]
struct Envelope {
    version: u32,
    #[serde(default, with = "go_time")]
    updated_at: Option<Millis>,
    #[serde(default)]
    records: Vec<CooldownRecord>,
}

/// `None` without a file. An error does not quote it.
pub(crate) fn load(path: &Path) -> Result<Option<Vec<CooldownRecord>>, String> {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.kind().to_string()),
    };
    match serde_json::from_slice::<Envelope>(&text) {
        Ok(file) => Ok(Some(file.records)),
        Err(error) => Err(format!("not a cooldown file at line {}", error.line())),
    }
}

pub(crate) fn save(path: &Path, records: &[CooldownRecord], now: Millis) -> io::Result<()> {
    let file = Envelope {
        version: 1,
        updated_at: Some(now),
        records: records.to_vec(),
    };
    write_whole(path, &serde_json::to_vec_pretty(&file)?)
}
