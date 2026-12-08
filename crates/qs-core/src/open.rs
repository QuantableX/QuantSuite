//! Open a file, folder or program the way a double-click in Explorer does.
//!
//! Never through `cmd /C start "" <path>`: cmd parses the line again, and a
//! name with `&`, `|`, `>` or `^` in it (a file an agent wrote, a download)
//! runs a command of its own. Windows hands the path to `ShellExecuteW`
//! unparsed; elsewhere it is one argument of `open` / `xdg-open`.

use std::path::Path;

/// The path opened with the app the system associates with it (a program is
/// started, a `.lnk` followed). Nothing of the path is read as a command.
pub fn open_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("nothing to open".into());
    }
    imp::open(path)
}

#[cfg(windows)]
mod imp {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows::core::{w, PCWSTR};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    pub fn open(path: &Path) -> Result<(), String> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        if wide[..wide.len() - 1].contains(&0) {
            return Err(format!("{} is no path", path.display()));
        }
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            // A failure comes back as an error here, never as a Windows message box.
            fMask: SEE_MASK_FLAG_NO_UI,
            lpVerb: w!("open"),
            lpFile: PCWSTR(wide.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        // SAFETY: `info` and the NUL-terminated `wide` it points to live across the call.
        unsafe { ShellExecuteExW(&mut info) }.map_err(|e| format!("Windows could not open {}: {}", path.display(), e.message()))
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::Path;

    pub fn open(path: &Path) -> Result<(), String> {
        let program = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        std::process::Command::new(program)
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("Could not open {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_path_opens_nothing() {
        assert!(open_path(Path::new("")).is_err());
    }

    /// A name cmd would have split into a second command reaches the shell as
    /// one path: a file that is not there fails to open and nothing runs.
    #[cfg(windows)]
    #[test]
    fn a_name_with_cmd_metacharacters_is_one_path() {
        let dir = std::env::temp_dir().join(format!("qs-open-{}", std::process::id()));
        let marker = dir.join("ran.txt");
        let _ = std::fs::create_dir_all(&dir);
        let name = dir.join(format!("missing&echo x>{}", marker.display()));
        assert!(open_path(&name).is_err());
        assert!(!marker.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
