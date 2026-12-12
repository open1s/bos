//! Installing the running app as the `bsh` command on PATH.

use std::path::{Path, PathBuf};

/// The command an installed `bsh` is named, per platform convention.
#[cfg(windows)]
pub(crate) const COMMAND: &str = "bsh.exe";
/// The command an installed `bsh` is named, per platform convention.
#[cfg(not(windows))]
pub(crate) const COMMAND: &str = "bsh";

/// Where the command was installed, and whether a shell already finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Installed {
    /// The `bsh` entry point that was written.
    pub(crate) path: PathBuf,
    /// Whether a terminal opened now would find the command.
    pub(crate) on_path: bool,
    /// Whether this install added the command's directory to the user's own
    /// `PATH` because no shell searched it.
    pub(crate) added_to_path: bool,
}

/// Install the running executable as `bsh`.
pub(crate) fn install() -> Result<Installed, String> {
    let exe = std::env::current_exe().map_err(|error| format!("the app's executable: {error}"))?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    install_running(&exe)
}

/// Install the running executable where this platform's shells look.
#[cfg(not(windows))]
fn install_running(exe: &Path) -> Result<Installed, String> {
    install_with(exe, &candidates(), is_on_path)
}

/// Install the running executable on Windows: the directory it already runs
/// from, contributed to the user's `PATH` when a shell does not search it.
#[cfg(windows)]
fn install_running(exe: &Path) -> Result<Installed, String> {
    let dir = exe
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .ok_or_else(|| format!("{} has no directory to install into", exe.display()))?;
    let installed = install_with(exe, std::slice::from_ref(&dir), is_on_path)?;
    if installed.on_path {
        return Ok(installed);
    }
    // A `PATH` the user owns and no administrator in the way: the install adds
    // the entry instead of asking the reader to edit Environment Variables.
    Ok(match add_to_user_path(&dir) {
        Ok(()) => Installed {
            on_path: true,
            added_to_path: true,
            ..installed
        },
        Err(_) => installed,
    })
}

/// Install `exe` into the first writable candidate, or the last one.
fn install_with(
    exe: &Path,
    candidates: &[PathBuf],
    on_path: impl Fn(&Path) -> bool,
) -> Result<Installed, String> {
    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    // A writable directory a shell already searches is the whole point: `bsh`
    // works in the next terminal without an rc edit.
    let chosen = candidates
        .iter()
        .find(|dir| on_path(dir) && is_writable(dir))
        .or_else(|| candidates.last())
        .ok_or_else(|| "no directory to install into".to_string())?;
    let installed = link_into(chosen, &exe)?;
    Ok(Installed {
        // Asked about the directory, not the entry point: `PATH` lists
        // directories, so comparing it against `chosen/bsh` would never match.
        on_path: on_path(chosen),
        path: installed,
        // Only the Windows branch adds a `PATH` entry, and it does so after
        // this call: here the answer is always what the shell already had.
        added_to_path: false,
    })
}

/// The directories this platform's shells conventionally search.
#[cfg(not(windows))]
fn candidates() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if cfg!(target_os = "macos") {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
    }
    dirs.push(PathBuf::from("/usr/local/bin"));
    if let Some(home) = dirs_home() {
        dirs.push(home.join(".local").join("bin"));
    }
    dirs
}

/// The reader's home directory, as `dirs` resolves it on every platform.
#[cfg(not(windows))]
fn dirs_home() -> Option<PathBuf> {
    dirs::home_dir().filter(|home| !home.as_os_str().is_empty())
}

/// The character a `PATH`-style list separates its directories with.
#[cfg(any(windows, test))]
const PATH_SEPARATOR: char = if cfg!(windows) { ';' } else { ':' };

/// Whether `dir` is one of the directories this process's `PATH` lists.
fn is_on_path(dir: &Path) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|entry| entry_is(&entry.to_string_lossy(), dir))
}

/// Whether one `PATH` entry names `dir`.
fn entry_is(entry: &str, dir: &Path) -> bool {
    let entry = entry.trim().trim_matches('"');
    if entry.is_empty() {
        return false;
    }
    let entry = trimmed(entry);
    let dir = dir.to_string_lossy();
    let dir = trimmed(&dir);
    if cfg!(windows) {
        entry.eq_ignore_ascii_case(dir)
    } else {
        entry == dir
    }
}

/// `path` without its trailing separators, or unchanged when it is only those.
fn trimmed(path: &str) -> &str {
    let bare = path.trim_end_matches(['\\', '/']);
    if bare.is_empty() || bare.ends_with(':') {
        path
    } else {
        bare
    }
}

/// The user `PATH` text with `dir` appended, or `None` when it already lists it.
#[cfg(any(windows, test))]
fn extend_path_list(existing: &str, dir: &Path) -> Option<String> {
    if existing
        .split(PATH_SEPARATOR)
        .any(|entry| entry_is(entry, dir))
    {
        return None;
    }
    let current = existing.trim_end_matches([PATH_SEPARATOR, ' ']);
    let dir = dir.to_string_lossy();
    Some(if current.is_empty() {
        dir.into_owned()
    } else {
        format!("{current}{PATH_SEPARATOR}{dir}")
    })
}

/// Add `dir` to the per-user `PATH` in `HKCU\Environment`.
#[cfg(windows)]
fn add_to_user_path(dir: &Path) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, LPARAM, WPARAM};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_SAM_FLAGS, REG_SZ,
        REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };

    /// A NUL-terminated UTF-16 string, the only shape Win32 names take.
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// An open key, closed on the way out so no error path leaks a handle.
    struct Key(HKEY);
    impl Drop for Key {
        fn drop(&mut self) {
            unsafe { RegCloseKey(self.0) };
        }
    }

    const ENVIRONMENT: &str = "Environment";
    const PATH_VALUE: &str = "Path";

    fn open(access: REG_SAM_FLAGS) -> Result<Key, String> {
        let name = wide(ENVIRONMENT);
        let mut key: HKEY = std::ptr::null_mut();
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, name.as_ptr(), 0, access, &mut key) };
        if status != ERROR_SUCCESS {
            return Err(format!("HKCU\\{ENVIRONMENT}: Windows error {status}"));
        }
        Ok(Key(key))
    }

    /// The key's `Path` text and the registry type it carries.
    fn read(key: &Key) -> Result<(String, REG_VALUE_TYPE), String> {
        let name = wide(PATH_VALUE);
        let mut kind: REG_VALUE_TYPE = REG_EXPAND_SZ;
        let mut size: u32 = 0;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                std::ptr::null(),
                &mut kind,
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            // A profile with no `Path` value yet: the install creates it.
            return Ok((String::new(), REG_EXPAND_SZ));
        }
        if status != ERROR_SUCCESS {
            return Err(format!(
                "HKCU\\{ENVIRONMENT}\\{PATH_VALUE}: Windows error {status}"
            ));
        }
        // Room for the terminating NUL the value may or may not carry.
        let mut data = vec![0u16; (size as usize / 2) + 1];
        let mut written = (data.len() * 2) as u32;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                std::ptr::null(),
                &mut kind,
                data.as_mut_ptr().cast::<u8>(),
                &mut written,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "HKCU\\{ENVIRONMENT}\\{PATH_VALUE}: Windows error {status}"
            ));
        }
        let len = (written as usize / 2).min(data.len());
        let text = String::from_utf16_lossy(&data[..len]);
        Ok((text.trim_end_matches('\0').to_string(), kind))
    }

    let key = open(KEY_READ)?;
    let (existing, kind) = read(&key)?;
    let Some(updated) = extend_path_list(&existing, dir) else {
        // Already listed: the second click is not an error and the value is
        // left byte-for-byte alone.
        return Ok(());
    };
    drop(key);

    let key = open(KEY_READ | KEY_WRITE)?;
    let kind = if kind == REG_SZ {
        REG_SZ
    } else {
        REG_EXPAND_SZ
    };
    let text: Vec<u16> = updated.encode_utf16().chain(std::iter::once(0)).collect();
    let name = wide(PATH_VALUE);
    let status = unsafe {
        RegSetValueExW(
            key.0,
            name.as_ptr(),
            0,
            kind,
            text.as_ptr().cast::<u8>(),
            (text.len() * 2) as u32,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "HKCU\\{ENVIRONMENT}\\{PATH_VALUE}: Windows error {status}"
        ));
    }
    drop(key);

    let environment = wide(ENVIRONMENT);
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0 as WPARAM,
            environment.as_ptr() as LPARAM,
            SMTO_ABORTIFHUNG,
            5_000,
            std::ptr::null_mut(),
        );
    }
    Ok(())
}

/// Whether a new file can be created in `dir`.
fn is_writable(dir: &Path) -> bool {
    if !dir.is_dir() {
        // `~/.local/bin` is created by the install; the other candidates are
        // only useful when the platform already made them.
        return dir.ends_with(Path::new(".local").join("bin"));
    }
    let probe = dir.join(format!(".bsh-write-probe-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Write the `bsh` link in `dir`, replacing one this app made earlier.
fn link_into(dir: &Path, exe: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let target = dir.join(COMMAND);
    let names_exe = std::fs::canonicalize(&target)
        .map(|target| target == exe)
        .unwrap_or(false);
    if names_exe {
        return Ok(target);
    }
    match std::fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            if std::fs::read_link(&target).ok().as_deref() == Some(exe) {
                // Already this build: the second click is not an error, and the
                // link needs no rewrite.
                return Ok(target);
            }
            std::fs::remove_file(&target)
                .map_err(|error| format!("{}: {error}", target.display()))?;
        }
        Ok(_) => {
            return Err(format!(
                "{} exists and is not a link this app made; move it aside to install over it",
                target.display()
            ));
        }
        Err(_) => {}
    }
    write_command(exe, &target)?;
    Ok(target)
}

/// Create the entry point itself: a symlink where the platform has one.
#[cfg(unix)]
fn write_command(exe: &Path, target: &Path) -> Result<(), String> {
    std::os::unix::fs::symlink(exe, target)
        .map_err(|error| format!("{}: {error}", target.display()))
}

/// Create the entry point itself: a copy where symlinks need a privilege.
#[cfg(not(unix))]
fn write_command(exe: &Path, target: &Path) -> Result<(), String> {
    std::fs::copy(exe, target)
        .map(|_| ())
        .map_err(|error| format!("{}: {error}", target.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory under the test's own name, emptied first.
    fn scratch(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("bsh-cli-install-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the scratch directory is writable");
        dir
    }

    /// The directory the app already runs from holds the command itself: the
    /// install writes nothing, and does not replace the executable with a copy
    /// of itself. This is the whole Windows shape of the install.
    #[test]
    fn the_command_in_the_executables_own_directory_is_left_alone() {
        let dir = scratch("own-dir");
        let exe = dir.join(COMMAND);
        std::fs::write(&exe, b"binary").expect("a stand-in executable");
        let installed = install_with(&exe, std::slice::from_ref(&dir), |_| false)
            .expect("the executable is already the command");
        assert_eq!(installed.path, exe);
        assert!(!installed.on_path, "the caller must say to add it to PATH");
        assert_eq!(
            std::fs::read(&exe).expect("the executable survives"),
            b"binary"
        );
    }

    /// An entry already in the list is recognised - as written, quoted, with a
    /// trailing separator, and (Windows) in another case - and nothing is
    /// appended for it.
    #[test]
    fn a_listed_directory_is_recognised_however_it_is_written() {
        let dir = Path::new(if cfg!(windows) {
            r"C:\Program Files\BOS\BSH"
        } else {
            "/opt/bos/bin"
        });
        let written = dir.to_string_lossy();
        let separator = PATH_SEPARATOR;
        for existing in [
            format!("/usr/bin{separator}{written}"),
            format!("/usr/bin{separator}{written}{separator}"),
            format!("/usr/bin{separator}{written}{separator}/usr/local/bin"),
        ] {
            assert_eq!(
                extend_path_list(&existing, dir),
                None,
                "{existing} lists it"
            );
        }
        // Quoting and casing belong to the same entry.
        let quoted = format!("/usr/bin{separator}\"{written}\"");
        assert_eq!(extend_path_list(&quoted, dir), None, "{quoted} lists it");
        if cfg!(windows) {
            let folded = format!("/usr/bin{separator}{}", written.to_lowercase());
            assert_eq!(extend_path_list(&folded, dir), None, "{folded} lists it");
        }
    }

    /// A list that does not contain the directory gets it appended, and the
    /// text already in it is left exactly as it was - `%USERPROFILE%` and all.
    #[test]
    fn an_unlisted_directory_is_appended_without_touching_the_rest() {
        let dir = Path::new(if cfg!(windows) {
            r"D:\BOS\bin"
        } else {
            "/opt/bos/bin"
        });
        let written = dir.to_string_lossy();
        assert_eq!(
            extend_path_list("%USERPROFILE%\\bin", dir),
            Some(format!("%USERPROFILE%\\bin{PATH_SEPARATOR}{written}"))
        );
        // An empty or separator-only value becomes the directory alone, and a
        // trailing separator does not become a doubled one.
        assert_eq!(extend_path_list("", dir), Some(written.to_string()));
        assert_eq!(
            extend_path_list(&PATH_SEPARATOR.to_string(), dir),
            Some(written.to_string())
        );
        assert_eq!(
            extend_path_list(&format!("/usr/bin{PATH_SEPARATOR}"), dir),
            Some(format!("/usr/bin{PATH_SEPARATOR}{written}"))
        );
    }

    /// A drive root keeps its separator: `C:\` and `C:` are not the same
    /// directory, and trimming would make them compare equal.
    #[test]
    fn a_root_keeps_its_separator() {
        assert_eq!(trimmed("/"), "/");
        assert_eq!(trimmed("/usr/bin/"), "/usr/bin");
        assert_eq!(trimmed("C:\\"), "C:\\");
        assert_eq!(trimmed("C:\\BOS\\"), "C:\\BOS");
    }

    /// The link points at the executable that was handed in, and it is a link
    /// rather than a copy - the difference an app update depends on.
    #[test]
    fn the_command_links_the_running_executable() {
        let exe = scratch("exe").join("BSH");
        std::fs::write(&exe, b"binary").expect("a stand-in executable");
        let dir = scratch("install");
        let installed = install_with(&exe, std::slice::from_ref(&dir), |_| true)
            .expect("the scratch directory takes the link");
        assert_eq!(installed.path, dir.join(COMMAND));
        assert!(installed.on_path);
        #[cfg(unix)]
        {
            let metadata = std::fs::symlink_metadata(&installed.path).expect("the link exists");
            assert!(metadata.file_type().is_symlink(), "a link, not a copy");
            assert_eq!(
                std::fs::read_link(&installed.path).expect("the link target"),
                std::fs::canonicalize(&exe).expect("the executable")
            );
        }
    }

    /// Installing again after the app moved rewrites the link instead of
    /// refusing it: a stale link is exactly what the menu item repairs.
    #[test]
    fn a_second_install_moves_the_link_to_the_new_build() {
        let first = scratch("first-exe").join("BSH");
        let second = scratch("second-exe").join("BSH");
        std::fs::write(&first, b"one").expect("a stand-in executable");
        std::fs::write(&second, b"two").expect("a stand-in executable");
        let dir = scratch("moved");
        install_with(&first, std::slice::from_ref(&dir), |_| true).expect("the first install");
        let installed =
            install_with(&second, std::slice::from_ref(&dir), |_| true).expect("the reinstall");
        #[cfg(unix)]
        assert_eq!(
            std::fs::read_link(&installed.path).expect("the link target"),
            std::fs::canonicalize(&second).expect("the new executable")
        );
        // The same build twice is not an error and leaves the link alone.
        let again =
            install_with(&second, std::slice::from_ref(&dir), |_| true).expect("idempotent");
        assert_eq!(again.path, installed.path);
    }

    /// A regular file that carries the command's name is another program, not a
    /// stale link: it is refused, and it is still there afterwards.
    #[test]
    fn a_foreign_binary_is_not_replaced() {
        let exe = scratch("foreign-exe").join("BSH");
        std::fs::write(&exe, b"binary").expect("a stand-in executable");
        let dir = scratch("foreign");
        let taken = dir.join(COMMAND);
        std::fs::write(&taken, b"not ours").expect("someone else's command");
        let refused = install_with(&exe, std::slice::from_ref(&dir), |_| true)
            .expect_err("a foreign file is not overwritten");
        assert!(refused.contains("not a link"), "{refused}");
        assert_eq!(
            std::fs::read(&taken).expect("the file survives"),
            b"not ours"
        );
    }

    /// A directory the shell does not search is reported as such, and one that
    /// is missing is created - `~/.local/bin` on a machine that never had one.
    #[test]
    fn a_directory_outside_path_is_reported_and_created() {
        let exe = scratch("offpath-exe").join("BSH");
        std::fs::write(&exe, b"binary").expect("a stand-in executable");
        let dir = scratch("offpath").join(".local").join("bin");
        let installed = install_with(&exe, std::slice::from_ref(&dir), |_| false)
            .expect("a missing directory is created");
        assert!(
            installed.path.starts_with(&dir),
            "{}",
            installed.path.display()
        );
        assert!(!installed.on_path, "the caller must say to add it to PATH");
    }

    /// The first writable directory on PATH wins; the home fallback is only used
    /// when nothing a shell searches can be written.
    #[test]
    fn the_writable_path_directory_wins_over_the_home_fallback() {
        let exe = scratch("choose-exe").join("BSH");
        std::fs::write(&exe, b"binary").expect("a stand-in executable");
        let on_path_dir = scratch("choose-path");
        let fallback = std::env::temp_dir().join("bsh-cli-install-unused-fallback");
        let installed = install_with(&exe, &[on_path_dir.clone(), fallback.clone()], |dir| {
            dir == on_path_dir
        })
        .expect("the writable candidate takes the link");
        assert_eq!(installed.path, on_path_dir.join(COMMAND));
        assert!(installed.on_path);
        assert!(
            !fallback.join(COMMAND).exists(),
            "the fallback was not used"
        );
    }
}
