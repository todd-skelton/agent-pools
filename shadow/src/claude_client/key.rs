//! This machine's pool key as its installer stored it: sealed with DPAPI on Windows, elsewhere a
//! file only its owner can read, as `connect-machine.sh --store file` writes it.

use std::path::{Path, PathBuf};

use super::private;

/// The key the client uses unless `splitter.json` names another. Without a `pool-key` of the
/// client's own, a Unix machine uses `machine-key` beside the client directory, so a rotated key
/// has one place.
pub(super) fn default_file(profile: &Path) -> PathBuf {
    let own = profile.join(if cfg!(windows) { "pool-key.dpapi" } else { "pool-key" });
    match profile.parent() {
        Some(parent) if !cfg!(windows) && !own.exists() => parent.join("machine-key"),
        _ => own,
    }
}

pub(super) fn read(file: &Path) -> std::io::Result<String> {
    let bytes = if cfg!(windows) { crate::live::ops::dpapi::unprotect(&std::fs::read(file)?)? } else { private::read(file)? };
    let key = String::from_utf8(bytes).map_err(|_| std::io::Error::other("Invalid pool key"))?;
    let key = key.trim_end_matches(['\r', '\n']);
    if key.is_empty() || key.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(std::io::Error::other("Invalid pool key"));
    }
    Ok(key.into())
}

/// Stores a made-up key the way [`read`] expects it.
#[cfg(test)]
pub(super) fn store(file: &Path, key: &str) {
    let bytes = if cfg!(windows) { crate::live::ops::dpapi::protect(key.as_bytes()).unwrap() } else { key.as_bytes().to_vec() };
    private::write(file, &bytes).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_reads_back_and_one_that_is_no_key_is_refused() {
        let profile = std::env::temp_dir().join(format!("client-key-{}", uuid::Uuid::new_v4().simple())).join("client");
        private::directory(&profile).unwrap();
        let file = profile.join("k");
        store(&file, "made-up-key\n");
        assert_eq!(read(&file).unwrap(), "made-up-key");
        store(&file, "two words");
        assert!(read(&file).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            assert_eq!(default_file(&profile), profile.parent().unwrap().join("machine-key"));
            store(&profile.join("pool-key"), "own");
            assert_eq!(default_file(&profile), profile.join("pool-key"));
            store(&file, "made-up-key");
            symlink(&file, profile.join("link")).unwrap();
            assert!(read(&profile.join("link")).is_err(), "a link is not followed");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
            assert!(read(&file).unwrap_err().to_string().contains("other users"));
        }
        std::fs::remove_dir_all(profile.parent().unwrap()).unwrap();
    }
}
