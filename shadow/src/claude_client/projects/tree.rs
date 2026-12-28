//! Each worker puts itself in a kill-on-close job before it launches Claude, so all of its
//! CLI descendants are owned: when the worker ends (stopped, crashed or killed), so do they.
//! The supervisor holds no job of its own over workers, so a service restart leaves them running.
#[cfg(windows)]
pub struct Tree(windows_sys::Win32::Foundation::HANDLE);
#[cfg(windows)]
// SAFETY: the guard is the sole owner; moving it between runtime threads does not share
// the handle or change Windows job ownership semantics.
unsafe impl Send for Tree {}

#[cfg(windows)]
impl Tree {
    /// A fresh kill-on-close job holding the calling process; its future children join it.
    pub fn current() -> std::io::Result<Self> {
        use windows_sys::Win32::System::JobObjects::*;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // SAFETY: a fresh non-inheritable job; only this process (a pseudo-handle) is assigned.
        // The owned job is closed once, when the process ends or the guard drops.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let tree = Self(job);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&info) as u32,
            ) == 0
                || AssignProcessToJobObject(job, GetCurrentProcess()) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(tree)
        }
    }
}
#[cfg(windows)]
impl Drop for Tree {
    fn drop(&mut self) {
        // SAFETY: this non-inherited job handle belongs only to this guard.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// On Linux the worker adopts every process its descendants leave behind, so it can find and end
/// all of them when it ends. Killed outright it cannot; Claude, its direct child, then gets
/// SIGTERM from the kernel ([`end_with_parent`]) and closes its own sessions.
#[cfg(target_os = "linux")]
pub struct Tree;
#[cfg(target_os = "linux")]
impl Tree {
    pub fn current() -> std::io::Result<Self> {
        // SAFETY: sets one attribute of this process; no pointers.
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self)
    }
}
#[cfg(target_os = "linux")]
impl Drop for Tree {
    fn drop(&mut self) {
        use crate::live::machine;
        // Below the 5 s the supervisor waits for a worker to end.
        for pass in 0..30 {
            let left = machine::descendants(std::process::id());
            if left.is_empty() {
                return;
            }
            for pid in left {
                match pass {
                    0 => drop(machine::kill(pid)),
                    20.. => machine::kill_now(pid),
                    _ => {}
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

/// Has the kernel end `cmd`'s process with this one. The signal comes when the thread that started
/// it ends, so start it on the main thread.
pub fn end_with_parent(cmd: &mut tokio::process::Command) {
    #[cfg(target_os = "linux")]
    // SAFETY: one async-signal-safe call between fork and exec, touching no memory of the parent's.
    unsafe {
        cmd.pre_exec(|| if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cmd;
}

#[cfg(not(any(windows, target_os = "linux")))]
pub struct Tree;
#[cfg(not(any(windows, target_os = "linux")))]
impl Tree {
    pub fn current() -> std::io::Result<Self> {
        Err(std::io::Error::other(
            "Managed Claude RC process trees require Windows or Linux",
        ))
    }
}
