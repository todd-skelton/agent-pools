//! The client builds a pool offers its machines: each release CI signed, mirrored under
//! `<dir>/<version>/` as its manifest, the manifest's signature and the files it names. The
//! gateway only hands them out. The machine that installs one checks the signature and the hash
//! itself, so a gateway cannot make it run a build CI did not sign.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub const SCHEMA: &str = "agent-pools-client/v1";
pub const MANIFEST: &str = "client-manifest.json";
/// The Ed25519 signature of the manifest's exact bytes, in base64.
pub const SIGNATURE: &str = "client-manifest.json.sig";

/// Where the mirrored releases are and the one the pool approved, if any.
#[derive(Clone, Debug, Default)]
pub struct Releases {
    pub dir: Option<PathBuf>,
    pub approved: Option<String>,
}

/// A release version or file name: one plain path segment, never `.`, `..` or a hidden file.
pub fn name_ok(name: &str) -> bool {
    name.len() <= 100
        && name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl Releases {
    fn release(&self, version: &str) -> Option<PathBuf> {
        name_ok(version).then(|| self.dir.as_ref().map(|d| d.join(version))).flatten()
    }

    /// The signed manifest of `version`, or of the approved release: the manifest as the text
    /// that was signed, beside its signature.
    pub fn envelope(&self, version: Option<&str>) -> Option<Value> {
        let version = version.or(self.approved.as_deref())?;
        let dir = self.release(version)?;
        let manifest = std::fs::read_to_string(dir.join(MANIFEST)).ok()?;
        let signature = std::fs::read_to_string(dir.join(SIGNATURE)).ok()?;
        Some(json!({ "schema": SCHEMA, "version": version, "manifest": manifest, "signature": signature.trim() }))
    }

    /// A file of `version` that its manifest names.
    pub fn file(&self, version: &str, name: &str) -> Option<Vec<u8>> {
        let dir = self.release(version)?;
        (name_ok(name) && names(&dir, name)).then(|| std::fs::read(dir.join(name)).ok()).flatten()
    }
}

fn names(dir: &Path, name: &str) -> bool {
    let manifest: Option<Value> = std::fs::read(dir.join(MANIFEST)).ok().and_then(|b| serde_json::from_slice(&b).ok());
    manifest.is_some_and(|m| m["builds"].as_object().is_some_and(|b| b.values().any(|b| b["file"] == name)))
}
