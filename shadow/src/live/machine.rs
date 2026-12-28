//! The supervisor's view of the machine, as pool-service.mjs reads it, with the process's own
//! calls instead of Windows PowerShell: `processInfo` is the record CIM's `Win32_Process` gives
//! (`ProcessId`, `CreationDate` to the millisecond in local time, `ExecutablePath`,
//! `CommandLine`), read with `OpenProcess`, `GetProcessTimes`, `QueryFullProcessImageNameW` and
//! `NtQueryInformationProcess`; `portFree` by binding; `alive` and `kill` as Node's
//! `process.kill(pid, 0)` and `process.kill(pid)` do them on Windows.
//!
//! `portOwner` takes the listener's process from the TCP table (`GetExtendedTcpTable`), not
//! `Get-NetTCPConnection`, which took 27 s on this machine (2026-10-28). The CIM lookup took
//! about a second and needed a 20 s limit; these calls answer in microseconds and cannot hang.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use pool_core::supervise::{LookupError, Machine};
use serde_json::Value;

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
pub const DETACHED_PROCESS: u32 = 0x0000_0008;
#[cfg(windows)]
pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// A child with no console window (`windowsHide`).
pub fn hide_window(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    #[cfg(not(windows))]
    let _ = cmd;
}

/// A process id from a JSON number, when it is one.
pub fn pid_of(pid: f64) -> Option<u32> {
    (pid.is_finite() && pid >= 1.0 && pid <= f64::from(u32::MAX) && pid.fract() == 0.0).then_some(pid as u32)
}

#[cfg(windows)]
mod win {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, NORMAL_PRIORITY_CLASS, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_TERMINATE,
        SetPriorityClass, TerminateProcess,
    };

    /// Runs `f` on a handle to `pid` opened with `access`, or gives `None`.
    fn with<T>(pid: u32, access: u32, f: impl FnOnce(windows_sys::Win32::Foundation::HANDLE) -> T) -> Option<T> {
        // SAFETY: the handle is checked before use and closed once, after `f`.
        unsafe {
            let h = OpenProcess(access, 0, pid);
            if h.is_null() {
                return None;
            }
            let out = f(h);
            CloseHandle(h);
            Some(out)
        }
    }

    pub fn alive(pid: u32) -> bool {
        with(pid, PROCESS_QUERY_LIMITED_INFORMATION, |h| {
            let mut code = 0u32;
            // SAFETY: `h` is an open process handle and `code` outlives the call.
            unsafe { GetExitCodeProcess(h, &mut code) != 0 && code == STILL_ACTIVE as u32 }
        })
        .unwrap_or(false)
    }

    pub fn kill(pid: u32) -> bool {
        // SAFETY: `h` is an open process handle with terminate access.
        with(pid, PROCESS_TERMINATE, |h| unsafe { TerminateProcess(h, 1) != 0 }).unwrap_or(false)
    }

    pub fn normal_priority(pid: u32) {
        // SAFETY: `h` is an open process handle with set-information access.
        let _ = with(pid, PROCESS_SET_INFORMATION, |h| unsafe { SetPriorityClass(h, NORMAL_PRIORITY_CLASS) });
    }

    /// `Win32_Process`'s record for `pid`, as CIM gives it, or `None` when no such process is
    /// running. A process this one may not open (another user's) still has its id, with the
    /// rest null, as CIM leaves what it may not read.
    pub fn process_info(pid: u32) -> Option<serde_json::Value> {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, FILETIME, GetLastError, HANDLE, UNICODE_STRING};
        use windows_sys::Win32::System::Threading::{GetProcessTimes, QueryFullProcessImageNameW};
        use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
        if pid == 0 {
            return None;
        }
        let denied = || Some(serde_json::json!({ "ProcessId": pid, "CreationDate": null, "ExecutablePath": null, "CommandLine": null }));
        let read = |h: HANDLE| -> Option<serde_json::Value> {
            let mut code = 0u32;
            // SAFETY: `h` is an open process handle and `code` outlives the call.
            if unsafe { GetExitCodeProcess(h, &mut code) } == 0 || code != STILL_ACTIVE as u32 {
                return None; // exited: a handle someone still holds, not a running process
            }
            let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
            let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
            // SAFETY: four FILETIMEs that outlive the call.
            let created = (unsafe { GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) } != 0).then(|| local_iso(created));
            let mut path = vec![0u16; 32_768];
            let mut len = path.len() as u32;
            // SAFETY: `path` holds `len` UTF-16 units; the call writes at most that many.
            let path = (unsafe { QueryFullProcessImageNameW(h, 0, path.as_mut_ptr(), &mut len) } != 0).then(|| String::from_utf16_lossy(&path[..len as usize]));
            let mut need = 0u32;
            let mut buf: Vec<u64> = vec![0; 64];
            let mut command = None;
            for _ in 0..3 {
                let size = (buf.len() * 8) as u32;
                // SAFETY: `buf` holds `size` bytes, 8-aligned as UNICODE_STRING needs.
                let status = unsafe { NtQueryInformationProcess(h, ProcessCommandLineInformation, buf.as_mut_ptr().cast(), size, &mut need) };
                if status >= 0 {
                    // SAFETY: on success `buf` starts with a UNICODE_STRING whose buffer lies inside `buf`.
                    command = unsafe {
                        let s = &*buf.as_ptr().cast::<UNICODE_STRING>();
                        Some(if s.Buffer.is_null() { String::new() } else { String::from_utf16_lossy(std::slice::from_raw_parts(s.Buffer, usize::from(s.Length) / 2)) })
                    };
                    break;
                }
                if need as usize <= buf.len() * 8 {
                    break;
                }
                buf = vec![0; (need as usize).div_ceil(8) + 1];
            }
            Some(serde_json::json!({ "ProcessId": pid, "CreationDate": created, "ExecutablePath": path, "CommandLine": command }))
        };
        // SAFETY: the handle is checked before use and closed once, after `read`.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return if GetLastError() == ERROR_ACCESS_DENIED { denied() } else { None };
            }
            let out = read(h);
            CloseHandle(h);
            out
        }
    }

    /// A FILETIME as .NET's `ToString('yyyy-MM-ddTHH:mm:ss.fffK')` writes a local time:
    /// truncated to the millisecond, with the offset the time zone had at that moment.
    fn local_iso(t: windows_sys::Win32::Foundation::FILETIME) -> String {
        use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime};
        let ticks = |f: &FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
        let zero = SYSTEMTIME { wYear: 0, wMonth: 0, wDayOfWeek: 0, wDay: 0, wHour: 0, wMinute: 0, wSecond: 0, wMilliseconds: 0 };
        let (mut utc, mut local) = (zero, zero);
        let mut local_ft = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        // SAFETY: plain value conversions into locals that outlive the calls.
        let ok = unsafe { FileTimeToSystemTime(&t, &mut utc) != 0 && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0 && SystemTimeToFileTime(&local, &mut local_ft) != 0 };
        if !ok {
            return String::new();
        }
        // Both carry the same milliseconds, so the difference is whole minutes.
        let minutes = (ticks(&local_ft) as i64 - (ticks(&t) as i64 / 10_000 * 10_000)) / 600_000_000;
        let (sign, m) = if minutes < 0 { ('-', -minutes) } else { ('+', minutes) };
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}{sign}{:02}:{:02}",
            local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond, local.wMilliseconds, m / 60, m % 60
        )
    }

    pub fn processes_named(name: &str) -> Vec<u32> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
        let mut out = Vec::new();
        // SAFETY: the snapshot is checked, walked with a sized entry, and closed once.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return out;
            }
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snap, &mut e) != 0;
            while more {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                if String::from_utf16_lossy(&e.szExeFile[..len]).eq_ignore_ascii_case(name) {
                    out.push(e.th32ProcessID);
                }
                more = Process32NextW(snap, &mut e) != 0;
            }
            CloseHandle(snap);
        }
        out
    }

    /// The process listening on `127.0.0.1:<port>` (IPv4), from the TCP table.
    pub fn listener_pid(port: u16) -> std::io::Result<Option<u32>> {
        use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
        use windows_sys::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER};
        use windows_sys::Win32::Networking::WinSock::AF_INET;
        let mut size = 0u32;
        let mut buf: Vec<u64> = Vec::new();
        for _ in 0..4 {
            // SAFETY: `buf` holds `size` bytes (8-aligned, as the table's rows need) or is empty
            // with `size` 0, which asks for the size.
            let rc = unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, u32::from(AF_INET), TCP_TABLE_OWNER_PID_LISTENER, 0) };
            if rc == ERROR_INSUFFICIENT_BUFFER {
                buf = vec![0u64; (size as usize).div_ceil(8) + 1];
                size = (buf.len() * 8) as u32;
                continue;
            }
            if rc != NO_ERROR {
                return Err(std::io::Error::from_raw_os_error(rc as i32));
            }
            let table = buf.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
            // SAFETY: the call filled `buf` with a table of `dwNumEntries` rows after the count.
            let rows = unsafe { std::slice::from_raw_parts(std::ptr::addr_of!((*table).table).cast::<MIB_TCPROW_OWNER_PID>(), (*table).dwNumEntries as usize) };
            let loopback = u32::from_ne_bytes([127, 0, 0, 1]);
            return Ok(rows.iter().find(|r| r.dwLocalAddr == loopback && u16::from_be(r.dwLocalPort as u16) == port).map(|r| r.dwOwningPid));
        }
        Err(std::io::Error::other("the TCP table kept growing"))
    }
}

/// The same record from `/proc` on Linux: `CreationDate` from the process's start tick and the
/// boot time (read once per run, so a recorded process compares equal within it), in UTC;
/// `ExecutablePath` from `/proc/<pid>/exe`; `CommandLine` from `/proc/<pid>/cmdline`, its
/// arguments joined with spaces and quoted when they hold one. `alive` and `kill` are Node's
/// `process.kill(pid, 0)` and `process.kill(pid)` (SIGTERM) on Unix. A zombie is not running.
#[cfg(target_os = "linux")]
mod win {
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    fn pid_t(pid: u32) -> Option<libc::pid_t> {
        libc::pid_t::try_from(pid).ok().filter(|p| *p > 0)
    }

    /// The fields of `/proc/<pid>/stat` after the command name, from the state on: the name may
    /// hold spaces and parentheses, so it is skipped to its last `)`.
    fn stat_fields(pid: u32) -> Option<Vec<String>> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after = &stat[stat.rfind(')')? + 1..];
        Some(after.split_whitespace().map(str::to_string).collect())
    }

    fn zombie(fields: &[String]) -> bool {
        matches!(fields.first().map(String::as_str), Some("Z" | "X" | "x"))
    }

    pub fn alive(pid: u32) -> bool {
        let Some(p) = pid_t(pid) else { return false };
        // SAFETY: signal 0 checks for the process and sends nothing.
        let found = unsafe { libc::kill(p, 0) } == 0;
        found && stat_fields(pid).is_some_and(|f| !zombie(&f))
    }

    pub fn kill(pid: u32) -> bool {
        // SAFETY: a plain signal to a checked process id.
        pid_t(pid).is_some_and(|p| unsafe { libc::kill(p, libc::SIGTERM) } == 0)
    }

    pub fn normal_priority(pid: u32) {
        if let Some(p) = pid_t(pid) {
            // SAFETY: sets the nice value of one process; a failure is harmless.
            let _ = unsafe { libc::setpriority(libc::PRIO_PROCESS, p as libc::id_t, 0) };
        }
    }

    /// Boot time in milliseconds since the epoch (`btime` in `/proc/stat`), read once.
    fn boot_ms() -> Option<f64> {
        static BOOT: OnceLock<Option<f64>> = OnceLock::new();
        *BOOT.get_or_init(|| {
            let stat = std::fs::read_to_string("/proc/stat").ok()?;
            let secs: f64 = stat.lines().find_map(|l| l.strip_prefix("btime "))?.trim().parse().ok()?;
            Some(secs * 1000.0)
        })
    }

    fn ticks_per_second() -> f64 {
        // SAFETY: a read-only configuration query.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if hz > 0 { hz as f64 } else { 100.0 }
    }

    /// The command line as one string: each argument with whitespace or a quote in it quoted.
    pub fn join_args(raw: &[u8]) -> String {
        let raw = raw.strip_suffix(&[0]).unwrap_or(raw);
        if raw.is_empty() {
            return String::new();
        }
        raw.split(|b| *b == 0)
            .map(|a| {
                let a = String::from_utf8_lossy(a);
                if a.is_empty() || a.contains(char::is_whitespace) || a.contains('"') { format!("\"{}\"", a.replace('"', "\\\"")) } else { a.into_owned() }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn process_info(pid: u32) -> Option<serde_json::Value> {
        pid_t(pid)?;
        let fields = stat_fields(pid)?;
        if zombie(&fields) {
            return None;
        }
        // starttime is field 22 of stat, the 20th after the name.
        let created = fields.get(19).and_then(|t| t.parse::<f64>().ok()).zip(boot_ms()).map(|(ticks, boot)| {
            let ms = (boot + ticks * 1000.0 / ticks_per_second()).floor();
            pool_core::js::iso(ms)
        });
        let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok().map(|p| p.to_string_lossy().into_owned());
        let command = std::fs::read(format!("/proc/{pid}/cmdline")).ok().map(|raw| join_args(&raw));
        Some(serde_json::json!({ "ProcessId": pid, "CreationDate": created, "ExecutablePath": path, "CommandLine": command }))
    }

    fn pids() -> impl Iterator<Item = u32> {
        std::fs::read_dir("/proc").into_iter().flatten().filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
    }

    /// What tells a process from a later one with its id, in any run of this program: the boot it
    /// started in and its start tick. `CreationDate` is worked out from the clock, which moves.
    pub fn identity(pid: u32) -> Option<serde_json::Value> {
        let fields = stat_fields(pid).filter(|f| !zombie(f))?;
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        Some(serde_json::json!(format!("{}/{}", boot.trim(), fields.get(19)?)))
    }

    /// The running processes under `root`, not itself.
    pub fn descendants(root: u32) -> Vec<u32> {
        // The parent's id is the second field after the name.
        let parents: Vec<(u32, u32)> = pids().filter_map(|pid| Some((pid, stat_fields(pid).filter(|f| !zombie(f))?.get(1)?.parse().ok()?))).collect();
        let mut found = vec![root];
        let mut next = 0;
        while let Some(&parent) = found.get(next) {
            found.extend(parents.iter().filter(|(_, p)| *p == parent).map(|(pid, _)| *pid));
            next += 1;
        }
        found.split_off(1)
    }

    pub fn kill_now(pid: u32) {
        if let Some(p) = pid_t(pid) {
            // SAFETY: a plain signal to a checked process id.
            let _ = unsafe { libc::kill(p, libc::SIGKILL) };
        }
    }

    /// The image name a process runs: its executable's file name, else its first argument's.
    fn image(pid: u32) -> Option<String> {
        let from = |p: PathBuf| p.file_name().map(|n| n.to_string_lossy().trim_end_matches(" (deleted)").to_string());
        std::fs::read_link(format!("/proc/{pid}/exe")).ok().and_then(from).or_else(|| {
            let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
            let first = raw.split(|b| *b == 0).next()?;
            from(Path::new(&*String::from_utf8_lossy(first)).to_path_buf())
        })
    }

    /// `name` as Windows calls it (`cloudflared.exe`) matches the Linux image without `.exe`.
    pub fn processes_named(name: &str) -> Vec<u32> {
        let lower = name.to_ascii_lowercase();
        let want = lower.strip_suffix(".exe").unwrap_or(&lower);
        pids().filter(|&pid| image(pid).is_some_and(|i| i.eq_ignore_ascii_case(want))).collect()
    }

    /// The listening socket's inode for `127.0.0.1:<port>` in a `/proc/net/tcp` table.
    pub fn listening_inode(table: &str, port: u16) -> Option<u64> {
        let loopback = u32::from_ne_bytes([127, 0, 0, 1]);
        table.lines().skip(1).find_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let (addr, port_hex) = f.get(1)?.split_once(':')?;
            let listening = f.get(3) == Some(&"0A");
            (listening && u32::from_str_radix(addr, 16).ok()? == loopback && u16::from_str_radix(port_hex, 16).ok()? == port).then(|| f.get(9)?.parse().ok())?
        })
    }

    /// The process listening on `127.0.0.1:<port>` (IPv4): the socket's inode from
    /// `/proc/net/tcp`, then the process holding it among those this one may see.
    pub fn listener_pid(port: u16) -> std::io::Result<Option<u32>> {
        let Some(inode) = listening_inode(&std::fs::read_to_string("/proc/net/tcp")?, port) else { return Ok(None) };
        let want = format!("socket:[{inode}]");
        Ok(pids().find(|pid| {
            std::fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten().any(|fd| std::fs::read_link(fd.path()).is_ok_and(|l| l.as_os_str() == want.as_str()))
        }))
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod win {
    pub fn alive(_: u32) -> bool {
        false
    }
    pub fn kill(_: u32) -> bool {
        false
    }
    pub fn normal_priority(_: u32) {}
    pub fn listener_pid(_: u16) -> std::io::Result<Option<u32>> {
        Ok(None)
    }
    pub fn process_info(_: u32) -> Option<serde_json::Value> {
        None
    }
    pub fn processes_named(_: &str) -> Vec<u32> {
        Vec::new()
    }
}

#[cfg(target_os = "linux")]
pub use win::{descendants, kill_now};

/// What tells the process `pid` from a later one given the same id, or null when none runs.
pub fn identity(pid: u32) -> Value {
    #[cfg(target_os = "linux")]
    return win::identity(pid).unwrap_or(Value::Null);
    #[cfg(not(target_os = "linux"))]
    win::process_info(pid).map_or(Value::Null, |i| i["CreationDate"].clone())
}

/// `process.kill(pid, 0)` succeeds: the process is running and this one may see it.
pub fn alive(pid: u32) -> bool {
    win::alive(pid)
}

/// `process.kill(pid)`: ends it. False when it could not be opened or ended.
pub fn kill(pid: u32) -> bool {
    win::kill(pid)
}

/// `os.setPriority(pid, PRIORITY_NORMAL)`; a failure is harmless.
pub fn normal_priority(pid: u32) {
    win::normal_priority(pid)
}

/// The record of `pid` (see [`process_info`]), now.
pub fn win_process_info(pid: u32) -> Option<Value> {
    win::process_info(pid)
}

/// The ids of the running processes whose image is `name` (`cloudflared.exe`), any case.
pub fn processes_named(name: &str) -> Vec<u32> {
    win::processes_named(name)
}

/// `processInfo(pid)`: `ProcessId`, `CreationDate` (`yyyy-MM-ddTHH:mm:ss.fffK`),
/// `ExecutablePath`, `CommandLine`, or `None` when there is no such process.
pub async fn process_info(pid: u32) -> Result<Option<Value>, LookupError> {
    Ok(win::process_info(pid))
}

/// `portOwner(port)`: the process listening on `127.0.0.1:<port>`, or `None`.
pub async fn port_owner(port: u16) -> Result<Option<Value>, LookupError> {
    match win::listener_pid(port) {
        Ok(Some(pid)) if pid > 0 => process_info(pid).await,
        Ok(_) => Ok(None),
        Err(e) => Err(LookupError { message: format!("TCP table: {e}"), timed_out: false }),
    }
}

/// `portFree(port)`: `127.0.0.1:<port>` can be bound now.
pub async fn port_free(port: u16) -> bool {
    tokio::net::TcpListener::bind(("127.0.0.1", port)).await.is_ok()
}

/// The machine as the proxy takeover sees it, logging to the install's `logs/pool-events.jsonl`.
pub struct Host {
    pub install: super::Install,
    /// pool-service.mjs `closing`: the service is stopping.
    pub closing: Arc<AtomicBool>,
}

impl Machine for Host {
    fn alive(&self, pid: f64) -> bool {
        pid_of(pid).is_some_and(alive)
    }

    fn kill(&self, pid: f64) {
        if let Some(pid) = pid_of(pid) {
            kill(pid);
        }
    }

    async fn port_free(&self, port: u16) -> bool {
        port_free(port).await
    }

    async fn process_info(&self, pid: f64) -> Result<Option<Value>, LookupError> {
        match pid_of(pid) {
            Some(pid) => process_info(pid).await,
            None => Ok(None),
        }
    }

    async fn port_owner(&self, port: u16) -> Result<Option<Value>, LookupError> {
        port_owner(port).await
    }

    async fn sleep(&self, ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await
    }

    async fn event(&self, kind: &str, details: Value) {
        self.install.event("pool-events.jsonl", kind, details);
    }

    fn closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    #[test]
    fn this_process_is_alive_with_its_executable_creation_time_and_command_line() {
        let me = std::process::id();
        assert!(alive(me));
        let info = win_process_info(me).expect("own record");
        assert_eq!(info["ProcessId"], me);
        let exe = std::env::current_exe().unwrap();
        assert_eq!(info["ExecutablePath"].as_str(), Some(&*exe.to_string_lossy()));
        let created = pool_core::js::date_parse_value(Some(&info["CreationDate"]));
        let now = crate::watch::now_ms();
        assert!(created.is_finite() && created <= now && now - created < 3_600_000.0, "{info}");
        // The same process reads the same identity again.
        assert_eq!(win_process_info(me).unwrap()["CreationDate"], info["CreationDate"]);
        assert!(info["CommandLine"].as_str().is_some_and(|c| !c.is_empty()));
    }

    #[test]
    fn a_finished_child_is_neither_alive_nor_described() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!alive(pid));
        assert!(win_process_info(pid).is_none());
        assert!(!alive(0) && !alive(u32::MAX));
    }

    #[test]
    fn a_zombie_is_not_running() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        // Not yet reaped: the kernel keeps it as a zombie.
        for _ in 0..100 {
            if std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| s.contains(") Z ")) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!alive(pid));
        assert!(win_process_info(pid).is_none());
        child.wait().unwrap();
    }

    #[test]
    fn kill_ends_a_running_child() {
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        assert!(alive(pid));
        assert!(kill(pid));
        child.wait().unwrap();
        assert!(!alive(pid));
    }

    #[test]
    fn a_command_line_quotes_arguments_with_spaces() {
        assert_eq!(win::join_args(b"/opt/p/cli-proxy-api\0-config\0/srv/pool/proxy.yaml\0"), "/opt/p/cli-proxy-api -config /srv/pool/proxy.yaml");
        assert_eq!(win::join_args(b"a\0b c\0\0"), "a \"b c\" \"\"");
        assert_eq!(win::join_args(b""), "");
        assert!(pool_core::supervise::uses_config(Some(&serde_json::json!(win::join_args(b"x\0-config\0/a b/proxy.yaml\0"))), "/a b/proxy.yaml"));
    }

    #[test]
    fn processes_are_found_by_their_windows_or_linux_name() {
        let child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        assert!(processes_named("sleep").contains(&pid));
        assert!(processes_named("SLEEP.exe").contains(&pid));
        assert!(!processes_named("no-such-image-here").contains(&pid));
        let mut child = child;
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn the_tcp_table_names_the_loopback_listener_only() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            0: 00000000:206D 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 111 1 0 100 0 0 10 0\n\
            1: 0100007F:206D 0100007F:9C40 01 00000000:00000000 00:00000000 00000000  1000        0 222 1 0 100 0 0 10 0\n\
            2: 0100007F:206D 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 333 1 0 100 0 0 10 0\n";
        assert_eq!(win::listening_inode(table, 8301), Some(333));
        assert_eq!(win::listening_inode(table, 8302), None);
    }

    #[tokio::test]
    async fn the_owner_of_a_loopback_port_is_this_process() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let owner = port_owner(port).await.unwrap().expect("an owner");
        assert_eq!(owner["ProcessId"], std::process::id());
        assert!(!port_free(port).await);
        drop(listener);
        assert!(port_owner(port).await.unwrap().is_none());
    }
}
