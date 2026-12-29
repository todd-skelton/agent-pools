//! `logs/main.log`: which account served a request, for the pool service's admission checks.
//!
//! As in the Go proxy a full file is put aside as `main-<time>.log`, and the oldest of those go
//! when all of them together are over the limit. Unlike Go, no other file in the directory is
//! touched.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// Go's size for one file.
pub const FILE_LIMIT: u64 = 10 << 20;

pub struct RoutingLog {
    path: PathBuf,
    file_limit: u64,
    /// For all files together, 0 for none.
    total_limit: u64,
    writing: Mutex<()>,
}

impl RoutingLog {
    pub fn new(path: PathBuf, file_limit: u64, total_limit: u64) -> RoutingLog {
        RoutingLog {
            path,
            file_limit,
            total_limit,
            writing: Mutex::default(),
        }
    }

    /// Opened each time: during a restart two proxies write to it, and either may put it aside.
    pub fn append(&self, text: &str) -> io::Result<()> {
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let size = fs::metadata(&self.path).map_or(0, |file| file.len());
        if size > 0 && size + text.len() as u64 > self.file_limit {
            self.put_aside()?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(text.as_bytes())
    }

    fn put_aside(&self) -> io::Result<()> {
        let time = chrono::Local::now().format("%Y-%m-%dT%H-%M-%S%.3f");
        let aside = self
            .path
            .with_file_name(format!("{}{time}.log", self.prefix()));
        fs::rename(&self.path, aside)?;
        if self.total_limit > 0 {
            self.prune()?;
        }
        Ok(())
    }

    fn prefix(&self) -> String {
        let stem = self.path.file_stem().unwrap_or_default();
        format!("{}-", stem.to_string_lossy())
    }

    fn prune(&self) -> io::Result<()> {
        let prefix = self.prefix();
        let mut old = Vec::new();
        for entry in fs::read_dir(self.path.parent().unwrap_or(Path::new(".")))? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let dated = name
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(".log"))
                .is_some_and(|time| time.starts_with(|c: char| c.is_ascii_digit()));
            if dated && entry.file_type()?.is_file() {
                old.push((name, entry.metadata()?.len(), entry.path()));
            }
        }
        // The names sort by time. Room is kept for the file that is written now.
        old.sort();
        let mut total = self.file_limit + old.iter().map(|(_, size, _)| size).sum::<u64>();
        for (_, size, path) in old {
            if total <= self.total_limit {
                break;
            }
            fs::remove_file(path)?;
            total -= size;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_file_is_put_aside_and_only_its_own_oldest_go() {
        let dir = std::env::temp_dir().join(format!("pool-proxy-log-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for name in [
            "main-2020-01-01T00-00-00.000.log",
            "main-2020-01-02T00-00-00.000.log",
            "main-notes.log",
            "proxy.log",
        ] {
            fs::write(dir.join(name), "0123456789").unwrap();
        }
        let log = RoutingLog::new(dir.join("main.log"), 10, 30);
        log.append("first..").unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 5);
        log.append("second.").unwrap();
        assert_eq!(fs::read_to_string(dir.join("main.log")).unwrap(), "second.");
        let mut names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert!(!names.contains(&"main-2020-01-01T00-00-00.000.log".into()));
        assert_eq!(names[0], "main-2020-01-02T00-00-00.000.log");
        assert_eq!(fs::read_to_string(dir.join(&names[1])).unwrap(), "first..");
        assert_eq!(names[2..], ["main-notes.log", "main.log", "proxy.log"]);
        fs::remove_dir_all(dir).unwrap();
    }
}
