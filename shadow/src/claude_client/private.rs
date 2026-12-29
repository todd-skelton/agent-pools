use std::{io::Write, path::Path};

pub fn directory(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    protect(path)
}

#[cfg(unix)]
fn protect(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(windows)]
fn protect(path: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, LocalFree},
        Security::{
            Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW},
            DACL_SECURITY_INFORMATION, GetTokenInformation, PROTECTED_DACL_SECURITY_INFORMATION, SetFileSecurityW, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    // SAFETY: Windows owns the returned token and LocalAlloc buffers. Each is freed once;
    // input buffers are aligned, bounded, NUL-terminated and live throughout their calls.
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let result = (|| {
            let mut buffer = [0usize; 128];
            let mut needed = 0;
            if GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), std::mem::size_of_val(&buffer) as u32, &mut needed) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
            let mut text = std::ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut n = 0;
            while *text.add(n) != 0 {
                n += 1;
            }
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            LocalFree(text.cast());
            let sddl: Vec<u16> = format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;{sid})").encode_utf16().chain(Some(0)).collect();
            let mut descriptor = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut descriptor, std::ptr::null_mut()) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let ok = SetFileSecurityW(path.as_ptr(), DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, descriptor);
            let error = if ok == 0 { Some(std::io::Error::last_os_error()) } else { None };
            LocalFree(descriptor);
            match error {
                Some(e) => Err(e),
                None => Ok(()),
            }
        })();
        CloseHandle(token);
        result
    }
}

pub fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    put(path, bytes, 0o600)
}

/// [`write`], for a program or script of the client's own.
pub fn write_program(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    put(path, bytes, 0o700)
}

/// [`write_program`], for one that a test starts at once. Unix refuses to run a file that is open for
/// writing, and a process that another test starts meanwhile briefly holds every file open here. So
/// `cp` writes this one, which is then never open in this process.
#[cfg(test)]
pub fn write_test_program(path: &Path, text: &str) {
    if cfg!(windows) {
        return write_program(path, text.as_bytes()).unwrap();
    }
    let draft = path.with_extension("draft");
    write_program(&draft, text.as_bytes()).unwrap();
    let _ = std::fs::remove_file(path);
    assert!(std::process::Command::new("cp").arg("-p").args([&draft, path]).status().unwrap().success());
    std::fs::remove_file(draft).unwrap();
}

/// A secret from a file that only this user can read, and that is not a link to another.
#[cfg(unix)]
pub fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let meta = file.metadata()?;
    // SAFETY: a query without arguments that cannot fail.
    let me = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != me || meta.mode() & 0o077 != 0 {
        return Err(std::io::Error::other(format!("{} is not a file of this user's that other users cannot read; expected mode 0600", path.display())));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(not(unix))]
pub fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    std::fs::read(path)
}

fn put(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = options.open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(temp, path)
}
