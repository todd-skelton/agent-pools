//! Signed client releases. CI (`.github/workflows/client-release.yml`) signs each release's
//! manifest with an Ed25519 key only it holds; the public half is compiled in here, so a build
//! is trusted for its signature and never for the server that handed it out.
//!
//! `client-release` is the pool host's side: it mirrors a release from GitHub into
//! `<root>/client-releases/<version>/` and names the approved one in `state/install.json`
//! `clientRelease`. The gateway serves both ([`pools_gateway::client_release`]) and
//! `claude_client::update` installs from them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use pools_gateway::client_release::{MANIFEST, SCHEMA, SIGNATURE, name_ok};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// To rotate the key, publish a release signed with the old key that carries the new one here.
const RELEASE_KEY: &str = include_str!("client_release/release-key.pem");
const RELEASES: &str = "https://github.com/todd-skelton/agent-pools/releases";
pub const DIRECTORY: &str = "client-releases";
pub const SETTING: &str = "clientRelease";
pub const MAX_MANIFEST: usize = 256 * 1024;
const MAX_BUILD: u64 = 512 * 1024 * 1024;

fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::other(message.into())
}

#[derive(Clone, Debug, Deserialize)]
pub struct Manifest {
    pub schema: String,
    pub version: String,
    /// By platform (`windows-x64`), so a platform can be added without changing the format.
    pub builds: BTreeMap<String, Build>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Build {
    pub file: String,
    pub sha256: String,
    pub size: u64,
}

impl Build {
    /// Whether `bytes` are this build.
    pub fn check(&self, bytes: &[u8]) -> std::io::Result<()> {
        if bytes.len() as u64 != self.size || sha256(bytes) != self.sha256 {
            return Err(invalid(format!("{} does not match the signed manifest", self.file)));
        }
        Ok(())
    }
}

pub fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The raw Ed25519 key of a `PUBLIC KEY` PEM (its last 32 bytes, after the fixed algorithm header).
fn public_key(pem: &str) -> std::io::Result<Vec<u8>> {
    let body: String = pem.lines().map(str::trim).filter(|l| !l.starts_with("-----")).collect();
    let der = base64::engine::general_purpose::STANDARD.decode(body).map_err(|_| invalid("Invalid release key"))?;
    let header = [0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
    der.strip_prefix(&header).filter(|k| k.len() == 32).map(<[u8]>::to_vec).ok_or_else(|| invalid("The release key is not Ed25519"))
}

/// The manifest, once its signature by the release key and its contents are checked.
pub fn open(manifest: &str, signature: &str) -> std::io::Result<Manifest> {
    open_with(manifest, signature, &public_key(RELEASE_KEY)?)
}

fn open_with(manifest: &str, signature: &str, key: &[u8]) -> std::io::Result<Manifest> {
    let signature = base64::engine::general_purpose::STANDARD.decode(signature.trim()).map_err(|_| invalid("Invalid client release signature"))?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(manifest.as_bytes(), &signature)
        .map_err(|_| invalid("The client release is not signed by the release key"))?;
    let m: Manifest = serde_json::from_str(manifest).map_err(|_| invalid("Invalid client release manifest"))?;
    let hash = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if m.schema != SCHEMA || !name_ok(&m.version) || !m.builds.values().all(|b| name_ok(&b.file) && hash(&b.sha256) && b.size <= MAX_BUILD) {
        return Err(invalid("Invalid client release manifest"));
    }
    Ok(m)
}

/// A mirrored release, its signature and every file checked again.
fn mirrored(root: &Path, version: &str) -> std::io::Result<Manifest> {
    let dir = root.join(DIRECTORY).join(version);
    let m = open(&std::fs::read_to_string(dir.join(MANIFEST))?, &std::fs::read_to_string(dir.join(SIGNATURE))?)?;
    if m.version != version {
        return Err(invalid(format!("{} holds {}", dir.display(), m.version)));
    }
    for build in m.builds.values() {
        build.check(&std::fs::read(dir.join(&build.file))?)?;
    }
    Ok(m)
}

async fn download(http: &reqwest::Client, url: &str, limit: u64) -> std::io::Result<Vec<u8>> {
    let failed = |e: reqwest::Error| invalid(format!("{url}: {}", e.without_url()));
    let mut response = http.get(url).send().await.and_then(reqwest::Response::error_for_status).map_err(failed)?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        if (bytes.len() + chunk.len()) as u64 > limit {
            return Err(invalid(format!("{url}: larger than expected")));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Mirrors `version` (or `latest`) from GitHub, unless it is here already, and answers which it is.
async fn mirror(root: &Path, version: &str) -> std::io::Result<Manifest> {
    let latest = version == "latest";
    if !latest && root.join(DIRECTORY).join(version).exists() {
        return mirrored(root, version);
    }
    let http = reqwest::Client::builder().https_only(true).timeout(Duration::from_secs(600)).build().map_err(|e| invalid(e.to_string()))?;
    let base = if latest { format!("{RELEASES}/latest/download") } else { format!("{RELEASES}/download/{version}") };
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).map_err(|_| invalid("Invalid client release manifest"));
    let manifest = text(download(&http, &format!("{base}/{MANIFEST}"), MAX_MANIFEST as u64).await?)?;
    let signature = text(download(&http, &format!("{base}/{SIGNATURE}"), 1024).await?)?;
    let m = open(&manifest, &signature)?;
    if !latest && m.version != version {
        return Err(invalid(format!("The release {version} holds {}", m.version)));
    }
    let dest = root.join(DIRECTORY).join(&m.version);
    if dest.exists() {
        return mirrored(root, &m.version);
    }
    // A dot name is never served, so a release appears only once it is whole.
    let staging = root.join(DIRECTORY).join(format!(".{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&staging)?;
    let staged = async {
        for build in m.builds.values() {
            let bytes = download(&http, &format!("{RELEASES}/download/{}/{}", m.version, build.file), build.size).await?;
            build.check(&bytes)?;
            std::fs::write(staging.join(&build.file), bytes)?;
        }
        std::fs::write(staging.join(MANIFEST), &manifest)?;
        std::fs::write(staging.join(SIGNATURE), &signature)?;
        std::fs::rename(&staging, &dest)
    }
    .await;
    if let Err(e) = staged {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    Ok(m)
}

/// Sets `clientRelease` in `state/install.json`, every other setting and the file's mode kept.
fn approve(root: &Path, version: &str) -> std::io::Result<Option<String>> {
    let file = root.join("state/install.json");
    let mut settings = crate::live::read_json(&file)?;
    let object = settings.as_object_mut().ok_or_else(|| invalid("state/install.json is not a JSON object"))?;
    let before = object.insert(SETTING.into(), json!(version)).and_then(|v| v.as_str().map(str::to_string));
    let temp = file.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let written = std::fs::write(&temp, serde_json::to_string_pretty(&settings)? + "\n")
        .and_then(|()| std::fs::set_permissions(&temp, std::fs::metadata(&file)?.permissions()))
        .and_then(|()| std::fs::rename(&temp, &file));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written.map(|()| before)
}

/// What the gateway offers, read from the install's settings on each request.
pub fn offered(root: &Path, settings: &Value) -> pools_gateway::client_release::Releases {
    pools_gateway::client_release::Releases { dir: Some(root.join(DIRECTORY)), approved: settings.get(SETTING).and_then(Value::as_str).map(str::to_string) }
}

const USAGE: &str = "usage: client-release fetch|approve <root> <version|latest> [--live], or client-release follow|list <root> [--live]";

/// The releases mirrored under `root`.
fn versions(root: &Path) -> Vec<String> {
    let mut versions: Vec<String> = match std::fs::read_dir(root.join(DIRECTORY)) {
        Ok(dir) => dir.filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| name_ok(n)).collect(),
        Err(_) => Vec::new(),
    };
    versions.sort();
    versions
}

/// Approves the release `latest` unless it was among `before`: one mirrored earlier was fetched to be
/// tried, or approved and rolled back, and stays as it was left.
fn follow(root: &Path, before: &[String], latest: &str) -> std::io::Result<bool> {
    if before.iter().any(|v| v == latest) {
        return Ok(false);
    }
    approve(root, latest).map(|_| true)
}

/// `client-release`: `fetch` mirrors a release so one machine can try it (`update --version`),
/// `approve` offers it to every machine (fetching it first when needed; an older one is a
/// rollback), `follow` approves the latest release once it is out, `list` prints what is mirrored.
pub async fn command(args: &[String]) -> std::io::Result<()> {
    let live = args.iter().any(|a| a == "--live");
    let plain: Vec<&str> = args.iter().map(String::as_str).filter(|a| !a.starts_with("--")).collect();
    let open = |root: &str| crate::live::Install::open(Path::new(root), &PathBuf::from(crate::env_or("AGENT_POOLS_ROOT", crate::LIVE_ROOT)), live);
    match plain.as_slice() {
        ["list", root] => {
            let install = open(root)?;
            let settings = install.settings();
            let approved = settings.get(SETTING).and_then(Value::as_str);
            let versions = versions(&install.root);
            for v in &versions {
                println!("{v}{}", if approved == Some(v) { " (approved)" } else { "" });
            }
            if approved.is_none_or(|a| !versions.iter().any(|v| v == a)) {
                println!("approved: {}", approved.map_or("none".to_string(), |a| format!("{a}, which is not mirrored")));
            }
            Ok(())
        }
        ["follow", root] => {
            let install = open(root)?;
            let before = versions(&install.root);
            let m = mirror(&install.root, "latest").await?;
            if follow(&install.root, &before, &m.version)? {
                println!("approved: {}", m.version);
            }
            Ok(())
        }
        [action @ ("fetch" | "approve"), root, version] if name_ok(version) => {
            let install = open(root)?;
            let m = mirror(&install.root, version).await?;
            println!("{}: signature and files verified", m.version);
            if *action == "approve" {
                let before = approve(&install.root, &m.version)?;
                println!("approved: {} (was {})", m.version, before.as_deref().unwrap_or("none"));
            }
            Ok(())
        }
        _ => Err(invalid(USAGE)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::KeyPair;

    fn signer() -> ring::signature::Ed25519KeyPair {
        let doc = ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        ring::signature::Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap()
    }

    fn sign(k: &ring::signature::Ed25519KeyPair, text: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(k.sign(text.as_bytes()))
    }

    fn manifest(version: &str, file: &str) -> String {
        json!({"schema":SCHEMA,"version":version,"commit":"c","builds":{"windows-x64":{"file":file,"sha256":sha256(b"build"),"size":5}}}).to_string()
    }

    #[test]
    fn only_the_release_keys_signature_over_the_exact_manifest_is_accepted() {
        let (ours, other) = (signer(), signer());
        let key = ours.public_key().as_ref();
        let text = manifest("client-abc1234", "pools-rs.exe");
        let m = open_with(&text, &sign(&ours, &text), key).unwrap();
        assert_eq!(m.version, "client-abc1234");
        assert!(open_with(&text, &sign(&other, &text), key).is_err());
        assert!(open_with(&text.replace("abc1234", "abc1235"), &sign(&ours, &text), key).is_err());
        assert!(open_with(&text, "", key).is_err());
        // A signed manifest still may not name a path outside its release.
        for bad in [manifest("../x", "pools-rs.exe"), manifest("client-a", "..\\pools-rs.exe"), manifest("client-a", ".hidden")] {
            assert!(open_with(&bad, &sign(&ours, &bad), key).is_err(), "{bad}");
        }
        let build = &m.builds["windows-x64"];
        build.check(b"build").unwrap();
        assert!(build.check(b"build!").is_err());
        assert!(build.check(b"built").is_err());
    }

    #[test]
    fn the_compiled_in_key_is_an_ed25519_public_key() {
        assert_eq!(public_key(RELEASE_KEY).unwrap().len(), 32);
    }

    #[test]
    fn approving_changes_only_the_one_setting() {
        let root = std::env::temp_dir().join(format!("client-approve-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("state")).unwrap();
        let file = root.join("state/install.json");
        std::fs::write(&file, r#"{"z":1.5,"publicGateway":{"port":8330},"a":[1]}"#).unwrap();
        assert_eq!(approve(&root, "client-a").unwrap(), None);
        assert_eq!(approve(&root, "client-b").unwrap().as_deref(), Some("client-a"));
        let settings = crate::live::read_json(&file).unwrap();
        assert_eq!(settings, json!({"z":1.5,"publicGateway":{"port":8330},"a":[1],"clientRelease":"client-b"}));
        assert_eq!(offered(&root, &settings).approved.as_deref(), Some("client-b"));
        // A new release is taken over by itself; one that was here already is not, so a rollback stays.
        let approved = || crate::live::read_json(&file).unwrap()["clientRelease"].clone();
        assert!(!follow(&root, &["client-a".into(), "client-c".into()], "client-c").unwrap());
        assert_eq!(approved(), "client-b");
        assert!(follow(&root, &["client-a".into(), "client-c".into()], "client-d").unwrap());
        assert_eq!(approved(), "client-d");
        assert_eq!(std::fs::read_dir(root.join("state")).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }
}
