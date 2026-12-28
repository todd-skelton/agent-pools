//! The instructions the pool's owner shares with their own machines, for the splitter there to put
//! where Codex and Claude read them. They are the owner's words, not the pool's settings, so only
//! the machines `install.json` `instructionMachines` names get them: a pool may serve other
//! people's machines too.

use std::path::PathBuf;

use serde_json::Value;

/// Where they are and who gets them; `*` names every registered machine.
#[derive(Clone, Debug, Default)]
pub struct Instructions {
    pub file: Option<PathBuf>,
    pub machines: Vec<String>,
}

impl Instructions {
    /// The recorded document for `machine`; nothing when it is not named or none is recorded.
    pub fn answer(&self, machine: &str) -> Option<std::io::Result<Value>> {
        let file = self.file.as_deref().filter(|_| crate::bridge::accepts(&self.machines, machine))?;
        match std::fs::read(file) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes).map_err(std::io::Error::other)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(Err(e)),
        }
    }
}
