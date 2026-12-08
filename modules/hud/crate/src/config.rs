use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use thiserror::Error;

/// The standalone app also had a `NoConfigDir` variant, because it resolved the
/// directory with `dirs::config_dir()`, which returns an `Option`. The suite
/// uses [`qs_core::paths::module_dir`], which cannot fail, so that variant lost
/// its only construction site in the migration and is gone.
#[derive(Error, Debug)]
pub enum ConfigError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0} is not a JSON object")]
    NotAnObject(&'static str),
}

/// `~/.quantsuite/modules/hud/config.json`.
///
/// The standalone app stored this in `<config_dir>/quanthub` — note the typo,
/// `quanthub` not `quanthud`. [`import_legacy_config`] reads that name once and
/// the misspelling ends there.
fn get_config_path() -> Result<PathBuf, ConfigError> {
    let app_dir = qs_core::paths::module_dir("hud");
    if !app_dir.exists() {
        fs::create_dir_all(&app_dir)?;
    }
    Ok(app_dir.join("config.json"))
}

/// One-time copy of the standalone app's config. Never moves it.
pub fn import_legacy_config() {
    let Ok(target) = get_config_path() else { return };
    let dir = target.parent().map(PathBuf::from).unwrap_or_default();
    let marker = dir.join(".migrated");
    if marker.exists() {
        return;
    }

    if let Some(legacy_dir) = dirs::config_dir() {
        let legacy = legacy_dir.join("quanthub").join("config.json");
        if legacy.exists() && !target.exists() {
            if let Err(e) = fs::copy(&legacy, &target) {
                eprintln!("hud: legacy config import failed: {e}");
                return;
            }
        }
    }

    let _ = fs::write(&marker, chrono::Utc::now().to_rfc3339());
}

pub fn load_config() -> Result<String, ConfigError> {
    load_config_from(&get_config_path()?)
}

/// The file's text when it is JSON, else the `.bak` [`save_config_to`] kept
/// before its last replace. A file that does not parse here is torn or empty
/// (a crash before atomic writes landed, a disk error): handed to the frontend
/// as is, `useConfig` runs on defaults and the next read-modify-write saves
/// `{}` over the user's clipboard, transcript and todo history. Without a
/// usable backup the text is returned unchanged, and the frontend logs the
/// parse failure as before.
fn load_config_from(path: &Path) -> Result<String, ConfigError> {
    if !path.exists() {
        return Ok("{}".to_string());
    }
    let text = fs::read_to_string(path)?;
    if is_json(&text) {
        return Ok(text);
    }
    let bak = qs_core::paths::backup_path(path);
    match fs::read_to_string(&bak) {
        Ok(fallback) if is_json(&fallback) => {
            log::warn!("hud: {} is not valid JSON — loading {}", path.display(), bak.display());
            Ok(fallback)
        }
        _ => Ok(text),
    }
}

fn is_json(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text).is_ok()
}

/// One writer at a time. Every HUD window runs its own JavaScript, so the
/// frontend's write queue only ordered one window's saves: two windows that
/// read the same file each saved over the other's change.
static WRITE: Mutex<()> = Mutex::new(());

/// Merge `patch`'s top-level keys into the stored config and save it. Each HUD
/// module keeps its state under its own keys, so a module sends only those;
/// the read and the write happen under one lock.
pub fn save_config(patch: &str) -> Result<(), ConfigError> {
    merge_config_at(&get_config_path()?, patch)
}

fn merge_config_at(path: &Path, patch: &str) -> Result<(), ConfigError> {
    let Value::Object(patch) = serde_json::from_str::<Value>(patch)? else {
        return Err(ConfigError::NotAnObject("the update"));
    };
    let _one_writer = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let text = load_config_from(path)?;
    // A stored file that does not parse (torn, no backup) refuses the write,
    // as the frontend's JSON.parse did: saving now would replace the user's
    // whole HUD state with one module's keys.
    let mut stored = if text.trim().is_empty() {
        Map::new()
    } else {
        match serde_json::from_str::<Value>(&text)? {
            Value::Object(map) => map,
            _ => return Err(ConfigError::NotAnObject("the stored config")),
        }
    };
    stored.extend(patch);
    save_config_to(path, &Value::Object(stored).to_string())
}

/// Atomic replace with the previous content kept as `.bak`. The frontend
/// queue rewrites this one file several times a minute (the clipboard poll),
/// so a plain `fs::write` left a truncate-then-fill window on the whole HUD
/// state every 1.5 s.
fn save_config_to(path: &Path, config: &str) -> Result<(), ConfigError> {
    qs_core::paths::write_atomic_with_backup(path, config.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("qs-hud-config-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn torn_or_empty_config_falls_back_to_the_backup() {
        let dir = scratch("fallback");
        let path = dir.join("config.json");
        assert_eq!(load_config_from(&path).unwrap(), "{}");
        save_config_to(&path, r#"{"todos":[1]}"#).unwrap();
        save_config_to(&path, r#"{"todos":[1,2]}"#).unwrap();
        assert_eq!(load_config_from(&path).unwrap(), r#"{"todos":[1,2]}"#);
        // A write cut off half way, then the empty file `fs::write` used to leave.
        fs::write(&path, r#"{"todos":[1,"#).unwrap();
        assert_eq!(load_config_from(&path).unwrap(), r#"{"todos":[1]}"#);
        fs::write(&path, "").unwrap();
        assert_eq!(load_config_from(&path).unwrap(), r#"{"todos":[1]}"#);
        let _ = fs::remove_dir_all(&dir);
    }

    fn stored(path: &Path) -> Value {
        serde_json::from_str(&load_config_from(path).unwrap()).unwrap()
    }

    #[test]
    fn a_save_merges_its_keys_and_keeps_the_others() {
        let dir = scratch("merge");
        let path = dir.join("config.json");
        merge_config_at(&path, r#"{"_clipboardHistory":[1],"theme":"dark"}"#).unwrap();
        merge_config_at(&path, r#"{"_todos":["a"],"theme":"light"}"#).unwrap();
        assert_eq!(
            stored(&path),
            serde_json::json!({ "_clipboardHistory": [1], "_todos": ["a"], "theme": "light" })
        );
        assert!(merge_config_at(&path, "[1]").is_err(), "an update is an object of keys");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Two HUD windows saving at the same time both keep their change.
    #[test]
    fn concurrent_saves_from_several_windows_all_land() {
        let dir = scratch("concurrent");
        let path = dir.join("config.json");
        std::thread::scope(|s| {
            for window in 0..8 {
                let path = &path;
                s.spawn(move || {
                    for n in 0..10 {
                        merge_config_at(path, &format!(r#"{{"_w{window}":{n}}}"#)).unwrap();
                    }
                });
            }
        });
        let config = stored(&path);
        for window in 0..8 {
            assert_eq!(config[format!("_w{window}")], 9, "{config}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_never_replaces_an_unreadable_config() {
        let dir = scratch("unreadable");
        let path = dir.join("config.json");
        fs::write(&path, "not json").unwrap();
        assert!(merge_config_at(&path, r#"{"theme":"dark"}"#).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "not json");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unparseable_config_without_a_backup_is_returned_as_is() {
        let dir = scratch("no-backup");
        let path = dir.join("config.json");
        fs::write(&path, "not json").unwrap();
        assert_eq!(load_config_from(&path).unwrap(), "not json");
        let _ = fs::remove_dir_all(&dir);
    }
}

