//! The agents' guide to the pool: the `agent-pools` skill (`remote-client/skill/`), in the Claude
//! profile this client manages and in the user's Codex. `Connect-Machine` puts the same files in
//! Codex on a machine without this client. Agents read it when they need it, so it costs a
//! thread only its description.

use std::path::{Path, PathBuf};

use serde_json::json;

use super::private;

const NAME: &str = "agent-pools";
/// The first is the one every skill must have, and carries the marker.
const FILES: &[(&str, &str)] = &[
    ("SKILL.md", include_str!("../../../remote-client/skill/agent-pools/SKILL.md")),
    ("capacity.md", include_str!("../../../remote-client/skill/agent-pools/capacity.md")),
];
/// Ends each installed file. A skill of this name without it is the user's own.
const MARKER: &str = "<!-- Installed by Agent Pools; an update replaces changes made here. -->";

/// Where the pool's dashboard answers, from the address this machine reaches the pool at: on the
/// tailnet name's port 8443, or the service's own port on the pool host.
pub(super) fn dashboard(origin: &str) -> Option<String> {
    let url = reqwest::Url::parse(origin).ok()?;
    match url.host_str()? {
        host if host.ends_with(".ts.net") => Some(format!("https://{host}:8443")),
        "127.0.0.1" | "localhost" => Some("http://127.0.0.1:8318".into()),
        _ => None,
    }
}

/// `source` for this machine. Where the dashboard asks for a sign-in (the pool's public name), an
/// agent reads its data with the `pool` command, which uses the machine's key without showing it.
fn text(source: &str, origin: &str, profile: &Path) -> String {
    let text = match dashboard(origin) {
        Some(dashboard) => source.replace("{{dashboard}}", &dashboard),
        None => {
            let pool = super::notice::shell(&super::update::launcher_file(profile, "pool"));
            let origin = origin.trim_end_matches('/');
            source
                .replace(DATA, &format!("- Data: run `{pool} <name>`, with `work`, `model-guide`, `summary`, `status`, `capacity` or `value`. If it fails, say so and carry on.\n- Dashboard, for the user, who signs in there: {origin}."))
                .replace(DECLARE, "- This machine cannot declare work, as it reaches the pool by its public name; skip this. Elsewhere, declare each body of work with `POST /api/work`")
                .replace("`GET {{dashboard}}/api/", &format!("`{pool} "))
                .replace("`{{dashboard}}/api/", &format!("`{pool} "))
                .replace("{{dashboard}}", origin)
        }
    };
    format!("{}\n\n{MARKER}\n", text.trim_end())
}

/// The lines of the skill that read otherwise without an open dashboard.
const DATA: &str = "- Dashboard and data, no key needed: {{dashboard}}. If it does not answer, say so and carry on.";
const DECLARE: &str = "- Declare each body of work with `POST /api/work`";

/// Writes the skill to `<app>/skills/agent-pools`; whether it did, or the user has one of that name.
fn install(app: &Path, origin: &str, profile: &Path) -> std::io::Result<bool> {
    let directory = app.join("skills").join(NAME);
    if !ours(&directory)? {
        return Ok(false);
    }
    std::fs::create_dir_all(&directory)?;
    for (name, source) in FILES {
        let (file, text) = (directory.join(name), text(source, origin, profile));
        if !std::fs::read_to_string(&file).is_ok_and(|now| now == text) {
            private::write(&file, text.as_bytes())?;
        }
    }
    Ok(true)
}

/// Whether nothing is there, or what an earlier build wrote.
fn ours(directory: &Path) -> std::io::Result<bool> {
    match std::fs::read_to_string(directory.join(FILES[0].0)) {
        Ok(text) => Ok(text.contains(MARKER)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(std::fs::read_dir(directory).map_or(true, |mut d| d.next().is_none())),
        Err(e) => Err(e),
    }
}

pub(super) fn home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

/// Whether `claude` is the profile this user's Claude uses by default.
pub(super) fn users_own(claude: &Path) -> bool {
    home().is_some_and(|home| matches!((std::fs::canonicalize(home.join(".claude")), std::fs::canonicalize(claude)), (Ok(a), Ok(b)) if a == b))
}

/// The apps to install it in: the Claude profile, and Codex when that profile is this user's own.
/// Another profile (a second one, a test's) says nothing about which Codex goes with it.
pub(super) fn apps(claude: &Path) -> Vec<PathBuf> {
    let mut apps = vec![claude.to_path_buf()];
    if let Some(home) = home()
        && users_own(claude)
    {
        let codex = std::env::var_os("CODEX_HOME").map_or_else(|| home.join(".codex"), PathBuf::from);
        apps.extend(Some(codex).filter(|c| c.is_dir()));
    }
    apps
}

/// Installs or refreshes the skill. The pool works without it, so a failure is only logged.
pub(super) fn provide(profile: &Path, claude: &Path) {
    let Ok(config) = super::config(profile) else { return };
    let origin = super::models::catalog_origin(&config);
    for app in apps(claude) {
        let state = match install(&app, origin, profile) {
            Ok(true) => continue,
            Ok(false) => "the user has a skill of this name; left untouched".to_string(),
            Err(e) => e.to_string(),
        };
        super::log(profile, json!({"route":"agent-skill","app":app.file_name().map(|n| n.to_string_lossy()),"state":state}));
    }
}

/// Removes the files [`provide`] wrote.
pub(super) fn remove(claude: &Path) {
    for app in apps(claude) {
        let directory = app.join("skills").join(NAME);
        if directory.join(FILES[0].0).exists() && ours(&directory).unwrap_or(false) {
            for (name, _) in FILES {
                let _ = std::fs::remove_file(directory.join(name));
            }
            // Only when nothing else is in it.
            let _ = std::fs::remove_dir(&directory);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_skill_names_this_pools_dashboard_and_leaves_the_users_own_skill_alone() {
        let root = std::env::temp_dir().join(format!("agent-skill-{}", uuid::Uuid::new_v4().simple()));
        let app = root.join("claude");
        let skill = app.join("skills").join(NAME);
        let read = |name: &str| std::fs::read_to_string(skill.join(name)).unwrap();
        assert!(install(&app, "https://pool.example.ts.net:8330", &root).unwrap());
        for (name, _) in FILES {
            assert!(read(name).contains("https://pool.example.ts.net:8443/api/work") && !read(name).contains("{{"), "{name}");
        }
        assert!(read("SKILL.md").starts_with("---\nname: agent-pools\ndescription: \""));
        // An earlier build's text is replaced.
        std::fs::write(skill.join("SKILL.md"), format!("old\n{MARKER}\n")).unwrap();
        // The public name's dashboard asks for a sign-in, so the data comes from the command.
        assert!(install(&app, "https://pool.example.com", &root).unwrap());
        let pool = super::super::notice::shell(&super::super::update::launcher_file(&root, "pool"));
        for (name, _) in FILES {
            let text = read(name);
            assert!(text.contains(&format!("`{pool} work`")) && !text.contains("{{") && !text.contains("example.com/api/"), "{name}: {text}");
        }
        assert!(read("SKILL.md").contains(&format!("`{pool} model-guide`")) && !read("SKILL.md").contains("no key needed"));
        assert!(read("capacity.md").contains("This machine cannot declare work"));
        // A profile that is not this user's own brings no Codex.
        assert_eq!(apps(&app), std::slice::from_ref(&app));
        remove(&app);
        assert!(!skill.exists());

        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "mine").unwrap();
        assert!(!install(&app, "http://127.0.0.1:8317", &root).unwrap());
        remove(&app);
        assert_eq!(read("SKILL.md"), "mine");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_dashboard_follows_the_address_the_machine_uses() {
        assert_eq!(dashboard("https://pool.example.ts.net:8317").as_deref(), Some("https://pool.example.ts.net:8443"));
        assert_eq!(dashboard("http://127.0.0.1:8317").as_deref(), Some("http://127.0.0.1:8318"));
        assert_eq!(dashboard("https://pool.example.com"), None);
    }
}
