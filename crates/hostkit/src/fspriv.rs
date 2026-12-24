//! Private secret files: owner-only on every host (issue #299).

#[cfg(any(unix, test))]
use std::fs;
use std::fs::OpenOptions;
use std::io;
use std::path::Path;

/// Open options for a private file: mode 0600 at creation on Unix.
pub fn private_open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Apply the owner-only policy to an existing file.
pub fn private_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }
    #[cfg(windows)]
    {
        windows_private_dacl(path)
    }
}

/// Apply the owner-only policy to an existing directory and verify it held.
///
/// Unix: mode 0700. Windows: the same protected owner-only DACL a private
/// file gets. Any other platform has no owner-only directory policy, so the
/// call fails rather than reporting a directory as restricted when it is not.
pub fn private_dir_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        verify_mode(path, 0o700)
    }
    #[cfg(windows)]
    {
        windows_private_dacl(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this platform has no owner-only directory policy",
        ))
    }
}

/// Whether an existing file carries the owner-only policy.
///
/// Unix: no group or other permission bit may be set. Windows applies the
/// DACL in [`private_permissions`]; checking which principals it grants is
/// the Windows user-isolation work of #516, so it is not claimed here.
pub fn verify_private_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("mode {mode:04o} reaches beyond its owner"),
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Check that a path's Unix mode is exactly what the owner-only policy asked
/// for: a filesystem that accepted the call but kept other bits is not
/// hardened.
#[cfg(unix)]
fn verify_mode(path: &Path, expected: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path)?.permissions().mode() & 0o777;
    if mode != expected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("mode is {mode:04o}, expected {expected:04o}"),
        ));
    }
    Ok(())
}

/// Atomically write a secret file with the owner-only policy.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    crate::durable::commit(
        path,
        bytes,
        crate::durable::Privacy::OwnerOnly,
        &crate::durable::NoFaults,
    )
    .map_err(io::Error::other)
}

/// Windows: replace the file's DACL with a protected, owner-only one.
#[cfg(windows)]
fn windows_private_dacl(path: &Path) -> io::Result<()> {
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{GENERIC_ALL, HANDLE};
    use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, DACL_SECURITY_INFORMATION,
        GetLengthSid, GetTokenInformation, PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // The current user's SID from the process token.
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess is a pseudo-handle; token is an out param.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut needed = 0u32;
    // SAFETY: first call queries the required size.
    unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed) };
    if needed == 0 {
        // SAFETY: token is owned here.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(token) };
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: buf is sized from the query.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    // SAFETY: token is owned here.
    unsafe { windows_sys::Win32::Foundation::CloseHandle(token) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the buffer holds a TOKEN_USER written by the kernel.
    let user: &TOKEN_USER = unsafe { &*buf.as_ptr().cast() };
    let sid = user.User.Sid;
    // SAFETY: sid is a valid SID from the token.
    let sid_len = unsafe { GetLengthSid(sid) };

    // One ACE: the current user, full control.
    let acl_bytes = size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + sid_len as usize;
    let mut acl_buf = vec![0u8; acl_bytes];
    // SAFETY: acl_buf is sized for the ACL plus one ACE plus the SID.
    let acl: *mut ACL = acl_buf.as_mut_ptr().cast();
    // SAFETY: initializing the ACL header in owned memory.
    let ok =
        unsafe { windows_sys::Win32::Security::InitializeAcl(acl, acl_bytes as u32, ACL_REVISION) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: acl is initialized; sid is valid; the buffer has room.
    let ok = unsafe { AddAccessAllowedAce(acl, ACL_REVISION, GENERIC_ALL, sid) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: wide is NUL-terminated; acl is a valid DACL; the protected flag
    // blocks inheritance from the parent directory.
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl as *const _,
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_private_creates_and_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.json");
        write_private(&path, b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        write_private(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_is_made_owner_only_and_a_loose_file_is_refused() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let inner = dir.path().join("ipc");
        fs::create_dir(&inner).unwrap();
        fs::set_permissions(&inner, fs::Permissions::from_mode(0o755)).unwrap();
        private_dir_permissions(&inner).unwrap();
        let mode = fs::metadata(&inner).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "the directory is owner-only");

        let file = inner.join("secret.json");
        fs::write(&file, b"x").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let error = verify_private_permissions(&file).expect_err("a 0644 file is refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("0644"), "{error}");
        private_permissions(&file).unwrap();
        verify_private_permissions(&file).expect("a 0600 file passes");
    }

    #[test]
    fn a_world_readable_file_is_hardened_on_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.json");
        fs::write(&path, b"old").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        write_private(&path, b"new").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
