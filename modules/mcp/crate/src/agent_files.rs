//! Where AgentOS keeps its instructions: `AGENTS.md`, the name Codex, pi,
//! OMP, Cursor, OpenCode and Claude Code (without a CLAUDE.md) read on their
//! own. The global brief is `~/.quantmcp/AGENTS.md`, a workspace's rules are
//! `<workspace>/AGENTS.md`.
//!
//! Until 2026-12-06 the file was called `AGENT.md`, which no agent reads
//! natively. That legacy name is still read when `AGENTS.md` is missing. The
//! global file is renamed on first access; a rename keeps the file itself, so
//! hard links to it (Claude Code's `rules/` link, pi's `AGENTS.md`) stay live.
//! A workspace file is renamed only when AgentOS writes it — reading never
//! changes a user's repository. When both names exist, `AGENTS.md` wins and
//! `legacy_beside` reports the leftover.

use std::path::{Path, PathBuf};

/// The instruction file's name, global and per workspace.
pub const FILE: &str = "AGENTS.md";
/// The name used before 2026-12-06.
pub const LEGACY_FILE: &str = "AGENT.md";

/// `~/.quantmcp`, the global brief's folder. Tests get a folder of their own:
/// reading the global brief migrates it, and a test run must never rename the
/// operator's live file under a running suite.
pub fn global_dir() -> PathBuf {
    #[cfg(test)]
    {
        std::env::temp_dir().join(format!("qs-agent-files-home-{}", std::process::id())).join(".quantmcp")
    }
    #[cfg(not(test))]
    {
        dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".quantmcp")
    }
}

/// The global brief, `~/.quantmcp/AGENTS.md`, after moving a legacy
/// `AGENT.md` there. Errors of the move are ignored here: the legacy file is
/// then still read through [`read_path`] by the callers that read.
pub fn global_path() -> PathBuf {
    let dir = global_dir();
    migrate_global(&dir);
    dir.join(FILE)
}

/// The global brief as it can be read right now (see [`read_path`]).
pub fn global_read_path() -> PathBuf {
    let dir = global_dir();
    migrate_global(&dir);
    read_path(&dir)
}

/// Moves the global `AGENT.md` to `AGENTS.md` and, where the system allows
/// symbolic links, leaves `AGENT.md -> AGENTS.md` behind: a symbolic link an
/// earlier Claude Code import made to the old path (Linux, macOS) keeps
/// working until the next import replaces it. Hard links (Windows without
/// Developer Mode) survive the rename on their own.
fn migrate_global(dir: &Path) {
    if migrate(dir) == Ok(true) {
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(FILE, dir.join(LEGACY_FILE));
        #[cfg(windows)]
        let _ = std::os::windows::fs::symlink_file(FILE, dir.join(LEGACY_FILE));
    }
}

/// Where a folder's instructions are read from: `AGENTS.md`, or a legacy
/// `AGENT.md` when only that exists, or `AGENTS.md` when neither does.
pub fn read_path(dir: &Path) -> PathBuf {
    let file = dir.join(FILE);
    let legacy = dir.join(LEGACY_FILE);
    if !file.exists() && legacy.exists() {
        legacy
    } else {
        file
    }
}

/// Where a folder's instructions are written: `AGENTS.md`, after a legacy
/// `AGENT.md` was moved there when it is the only one.
pub fn write_path(dir: &Path) -> Result<PathBuf, String> {
    migrate(dir)?;
    Ok(dir.join(FILE))
}

/// Renames `dir/AGENT.md` to `dir/AGENTS.md` when only the legacy file
/// exists. `Ok(true)` when it moved; both or neither existing is left alone.
pub fn migrate(dir: &Path) -> Result<bool, String> {
    let file = dir.join(FILE);
    let legacy = dir.join(LEGACY_FILE);
    if file.symlink_metadata().is_ok() || legacy.symlink_metadata().is_err() {
        return Ok(false);
    }
    std::fs::rename(&legacy, &file)
        .map(|()| true)
        .map_err(|e| format!("Failed to rename {} to {}: {e}", legacy.display(), FILE))
}

/// A legacy `AGENT.md` left next to an existing `AGENTS.md`.
pub fn legacy_beside(dir: &Path) -> Option<PathBuf> {
    let legacy = dir.join(LEGACY_FILE);
    (dir.join(FILE).exists() && legacy.exists()).then_some(legacy)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Temp {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("qs-agent-files-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_legacy_file_is_read_until_it_is_written() {
        let temp = Temp::new("read");
        assert_eq!(read_path(&temp.0), temp.0.join(FILE), "neither exists: the new name");
        std::fs::write(temp.0.join(LEGACY_FILE), "legacy rules").unwrap();
        assert_eq!(read_path(&temp.0), temp.0.join(LEGACY_FILE));
        assert!(temp.0.join(LEGACY_FILE).exists(), "reading never moves a workspace file");
        let target = write_path(&temp.0).unwrap();
        assert_eq!(target, temp.0.join(FILE));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "legacy rules");
        assert!(!temp.0.join(LEGACY_FILE).exists());
        assert_eq!(read_path(&temp.0), temp.0.join(FILE));
    }

    #[test]
    fn the_rename_keeps_hard_links_live() {
        let temp = Temp::new("link");
        let legacy = temp.0.join(LEGACY_FILE);
        std::fs::write(&legacy, "v1").unwrap();
        let link = temp.0.join("linked.md");
        std::fs::hard_link(&legacy, &link).unwrap();
        assert!(migrate(&temp.0).unwrap());
        let file = temp.0.join(FILE);
        assert!(same_file::is_same_file(&file, &link).unwrap());
        // AgentOS writes in place, so the link shows the new text.
        std::fs::write(&file, "v2").unwrap();
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "v2");
    }

    #[test]
    fn tests_never_touch_the_operators_global_brief() {
        let dir = global_dir();
        assert!(dir.starts_with(std::env::temp_dir()), "{}", dir.display());
        if let Some(home) = dirs::home_dir() {
            assert_ne!(dir, home.join(".quantmcp"));
        }
    }

    #[test]
    fn the_global_brief_moves_and_stays_readable_under_the_old_name() {
        let dir = global_dir();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(LEGACY_FILE), "global rules").unwrap();
        assert_eq!(global_read_path(), dir.join(FILE));
        assert_eq!(std::fs::read_to_string(dir.join(FILE)).unwrap(), "global rules");
        // Where a symbolic link could be made, the old path still reads.
        if dir.join(LEGACY_FILE).symlink_metadata().is_ok() {
            assert_eq!(std::fs::read_to_string(dir.join(LEGACY_FILE)).unwrap(), "global rules");
        }
        assert_eq!(global_path(), dir.join(FILE), "a second call changes nothing");
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn both_names_stay_and_the_new_one_wins() {
        let temp = Temp::new("both");
        std::fs::write(temp.0.join(FILE), "new").unwrap();
        std::fs::write(temp.0.join(LEGACY_FILE), "old").unwrap();
        assert!(!migrate(&temp.0).unwrap());
        assert_eq!(read_path(&temp.0), temp.0.join(FILE));
        assert_eq!(legacy_beside(&temp.0), Some(temp.0.join(LEGACY_FILE)));
        assert_eq!(std::fs::read_to_string(temp.0.join(LEGACY_FILE)).unwrap(), "old");
        std::fs::remove_file(temp.0.join(LEGACY_FILE)).unwrap();
        assert_eq!(legacy_beside(&temp.0), None);
    }
}
