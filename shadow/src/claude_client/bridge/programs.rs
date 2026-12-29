//! The apps' commands. The Claude and ChatGPT desktop apps each keep a copy of their own, so a
//! machine with only the app has one, though not on `PATH`.

use std::path::{Path, PathBuf};

/// The command for `app`, `claude` or `codex`: its bare name when it is on `PATH`, else the copy
/// found, else the bare name for the error it gives.
pub(super) fn find(app: &str) -> String {
    let file = format!("{app}{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").unwrap_or_default();
    if std::env::split_paths(&path).any(|dir| dir.join(&file).is_file()) {
        return app.into();
    }
    let folder = |name: &str| std::env::var_os(name).map(PathBuf::from).unwrap_or_default();
    if !cfg!(windows) {
        // Where both apps' own installers put it.
        let own = folder("HOME").join(".local/bin").join(app);
        return if own.is_file() { own.to_string_lossy().into_owned() } else { app.into() };
    }
    copy(app, &folder("USERPROFILE"), &folder("APPDATA"), &folder("LOCALAPPDATA")).map_or_else(|| app.into(), |p| p.to_string_lossy().into_owned())
}

/// Where the command's own installer puts it, else the newest of the desktop app's copies.
fn copy(app: &str, home: &Path, roaming: &Path, local: &Path) -> Option<PathBuf> {
    let (installed, kept) = if app == "claude" {
        // The app's store package has a `Roaming` of its own.
        let packages = folders(&local.join("Packages")).into_iter().filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("Claude_")));
        let roots = std::iter::once(roaming.to_path_buf()).chain(packages.map(|p| p.join("LocalCache").join("Roaming")));
        (home.join(".local/bin/claude.exe"), roots.map(|r| r.join("Claude").join("claude-code")).collect())
    } else {
        (local.join("Programs/OpenAI/Codex/bin/codex.exe"), vec![local.join("OpenAI/Codex/bin")])
    };
    if installed.is_file() {
        return Some(installed);
    }
    // `<version>/<hash>/claude.exe` or `<version>/claude.exe`, and `<hash>/codex.exe`.
    let versions: Vec<PathBuf> = kept.iter().flat_map(|k| folders(k)).collect();
    let builds: Vec<PathBuf> = versions.iter().flat_map(|v| folders(v)).collect();
    versions
        .into_iter()
        .chain(builds)
        .map(|dir| dir.join(format!("{app}.exe")))
        .filter_map(|file| Some((std::fs::metadata(&file).ok()?.modified().ok()?, file)))
        .max()
        .map(|(_, file)| file)
}

/// The command for `app` as its own installer or a package manager put it, not a desktop app's copy.
pub(in crate::claude_client) fn installed(app: &str) -> Option<PathBuf> {
    let file = format!("{app}{}", std::env::consts::EXE_SUFFIX);
    let folder = |name: &str| std::env::var_os(name).map(PathBuf::from).unwrap_or_default();
    let own = match (cfg!(windows), app) {
        (true, "codex") => folder("LOCALAPPDATA").join("Programs/OpenAI/Codex/bin"),
        (true, _) => folder("USERPROFILE").join(".local/bin"),
        _ => folder("HOME").join(".local/bin"),
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::iter::once(own).chain(std::env::split_paths(&path)).map(|dir| dir.join(&file)).find(|f| f.is_absolute() && f.is_file())
}

fn folders(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).into_iter().flatten().filter_map(|e| Some(e.ok()?.path())).filter(|p| p.is_dir()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_apps_own_copy_is_found_and_an_installed_command_goes_first() {
        let root = std::env::temp_dir().join(format!("bridge-programs-{}", uuid::Uuid::new_v4().simple()));
        let (home, roaming, local) = (root.join("home"), root.join("roaming"), root.join("local"));
        let put = |file: PathBuf, age: u64| {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let made = std::fs::File::create(&file).unwrap();
            made.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(age)).unwrap();
            file
        };
        let find = |app: &str| copy(app, &home, &roaming, &local);
        assert_eq!((find("claude"), find("codex")), (None, None));

        put(roaming.join("Claude/claude-code/2.1.99/claude.exe"), 300);
        let app = put(roaming.join("Claude/claude-code/2.1.100/0a1b/claude.exe"), 200);
        assert_eq!(find("claude"), Some(app));
        let store = put(local.join("Packages/Claude_x/LocalCache/Roaming/Claude/claude-code/2.1.101/0a1b/claude.exe"), 100);
        assert_eq!(find("claude"), Some(store));
        let own = put(home.join(".local/bin/claude.exe"), 400);
        assert_eq!(find("claude"), Some(own));

        put(local.join("OpenAI/Codex/bin/old/codex.exe"), 300);
        let app = put(local.join("OpenAI/Codex/bin/new/codex.exe"), 200);
        assert_eq!(find("codex"), Some(app));
        let own = put(local.join("Programs/OpenAI/Codex/bin/codex.exe"), 400);
        assert_eq!(find("codex"), Some(own));
        std::fs::remove_dir_all(root).unwrap();
    }
}
