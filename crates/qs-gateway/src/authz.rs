//! Roles against the remote manifest (PLAN-SERVER-CLIENT §4.1 layers 5–6).
//!
//! Every remote call names a command; the server looks it up in the remote
//! manifest (`remote-manifest.json`, generated from every `module.json` by
//! `scripts/remote-inventory.mjs --write`). Only `server` commands run for a
//! remote device; `client` commands act on the PC you sit at and `deny`
//! commands never leave the server. Anything not listed is denied.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Component, Path, Prefix};
use std::sync::OnceLock;

/// What a paired device may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceRole {
    /// Everything; `external` calls need the server PIN.
    Full,
    /// Read and change data, never trade or touch keys (`external`).
    NoTrading,
    /// Read and compute only.
    ReadOnly,
}

impl DeviceRole {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "full" => Some(Self::Full),
            "no_trading" => Some(Self::NoTrading),
            "read_only" => Some(Self::ReadOnly),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::NoTrading => "no_trading",
            Self::ReadOnly => "read_only",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Server,
    Client,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Read,
    Compute,
    Write,
    External,
}

fn entry(v: &str) -> Option<(Placement, Effect)> {
    let (run, effect) = v.split_once(':')?;
    let run = match run {
        "server" => Placement::Server,
        "client" => Placement::Client,
        "deny" => Placement::Deny,
        _ => return None,
    };
    let effect = match effect {
        "read" => Effect::Read,
        "compute" => Effect::Compute,
        "write" => Effect::Write,
        "external" => Effect::External,
        _ => return None,
    };
    Some((run, effect))
}

#[derive(Deserialize)]
struct Raw {
    #[serde(default)]
    commands: HashMap<String, String>,
    #[serde(default)]
    plugins: HashMap<String, String>,
    #[serde(default)]
    events: Vec<String>,
    #[serde(default)]
    topics: Vec<String>,
    #[serde(default)]
    data: Data,
    #[serde(default)]
    timeouts: HashMap<String, u64>,
}

/// The core data of server-placed modules (§6.3.3).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Data {
    #[serde(default)]
    pub modules: Vec<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
}

#[derive(Clone)]
pub struct Manifest {
    commands: HashMap<String, (Placement, Effect)>,
    plugins: HashMap<String, (Placement, Effect)>,
    events: Vec<String>,
    topics: Vec<String>,
    data: Data,
    timeouts: HashMap<String, u64>,
    hash: String,
}

impl Manifest {
    pub fn parse(json: &str) -> Result<Self, String> {
        let raw: Raw = serde_json::from_str(json).map_err(|e| format!("remote manifest: {e}"))?;
        let mut commands = HashMap::new();
        for (k, v) in raw.commands {
            let e = entry(&v).ok_or_else(|| format!("remote manifest: {k} = {v}"))?;
            commands.insert(k, e);
        }
        let mut plugins = HashMap::new();
        for (k, v) in raw.plugins {
            let e = entry(&v).ok_or_else(|| format!("remote manifest: plugin {k} = {v}"))?;
            plugins.insert(k, e);
        }
        let normalized = json.replace("\r\n", "\n");
        let hash = hex::encode(&Sha256::digest(normalized.as_bytes())[..8]);
        Ok(Self { commands, plugins, events: raw.events, topics: raw.topics, data: raw.data, timeouts: raw.timeouts, hash })
    }

    /// The manifest this build was made with.
    pub fn bundled() -> &'static Manifest {
        static BUNDLED: OnceLock<Manifest> = OnceLock::new();
        BUNDLED.get_or_init(|| {
            Manifest::parse(include_str!("../remote-manifest.json")).unwrap_or_else(|e| {
                log::error!("{e}");
                Manifest {
                    commands: HashMap::new(),
                    plugins: HashMap::new(),
                    events: Vec::new(),
                    topics: Vec::new(),
                    data: Data::default(),
                    timeouts: HashMap::new(),
                    hash: "invalid".into(),
                }
            })
        })
    }

    /// Where a call runs and what it does; `None` when the manifest does not
    /// list it.
    pub fn lookup(&self, cmd: &str) -> Option<(Placement, Effect)> {
        if let Some(e) = self.commands.get(cmd) {
            return Some(*e);
        }
        let plugin = cmd.strip_prefix("plugin:")?.split('|').next()?;
        self.plugins.get(plugin).or_else(|| self.plugins.get(&format!("core:{plugin}"))).copied()
    }

    /// Client and server must authorize against the same manifest (§6.3.4
    /// risk 9): its hash goes into the handshake.
    pub fn hash(&self) -> &str {
        &self.hash
    }

    /// The Tauri events server-placed modules emit (card 4 forwards them).
    pub fn events(&self) -> &[String] {
        &self.events
    }

    /// The suite-bus topics server-placed modules publish (card 4 forwards
    /// them).
    pub fn topics(&self) -> &[String] {
        &self.topics
    }

    /// How long the server waits for this call, when it is one of the long
    /// ones (an import, an export) rather than its class's default.
    pub fn timeout(&self, cmd: &str) -> Option<std::time::Duration> {
        self.timeouts.get(cmd).map(|s| std::time::Duration::from_secs(*s))
    }

    /// Modules and settings scopes whose core data lives on the server.
    pub fn data(&self) -> &Data {
        &self.data
    }

    pub fn command_count(&self) -> usize {
        self.commands.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Allowed once the device has entered the server PIN.
    StepUp,
    Deny(String),
}

pub fn decide(manifest: &Manifest, role: DeviceRole, cmd: &str) -> Decision {
    let Some((run, effect)) = manifest.lookup(cmd) else {
        return Decision::Deny(format!("{cmd} is not offered to other devices"));
    };
    match run {
        Placement::Deny => return Decision::Deny(format!("{cmd} never runs for another device")),
        Placement::Client => return Decision::Deny(format!("{cmd} runs on the PC you sit at, not on the server")),
        Placement::Server => {}
    }
    match (role, effect) {
        (_, Effect::Read | Effect::Compute) => Decision::Allow,
        (DeviceRole::ReadOnly, _) => Decision::Deny("this device may only read".into()),
        (DeviceRole::NoTrading, Effect::External) => Decision::Deny("this device may not trade or change keys".into()),
        (_, Effect::Write) => Decision::Allow,
        (DeviceRole::Full, Effect::External) => Decision::StepUp,
    }
}

/// The module of an entity id (`<module>:<kind>:<id>`).
fn module_of(id: &str) -> &str {
    id.split(':').next().unwrap_or("")
}

fn arg<'a>(args: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut v = args;
    for p in path {
        v = v.get(*p)?;
    }
    v.as_str()
}

/// The core's settings and entity commands carry their module in an
/// argument: a remote device may use them only for the server's data
/// (§6.3.3) — never the server PC's own appearance, workspaces or gateway.
pub fn check_data(manifest: &Manifest, cmd: &str, args: &Value) -> Result<(), String> {
    let d = &manifest.data;
    let module_ok = |m: Option<&str>| m.is_some_and(|m| d.modules.iter().any(|x| x == m));
    let ok = match cmd {
        "plugin:qs|get_settings" | "plugin:qs|get_setting" | "plugin:qs|set_setting" => {
            arg(args, &["scope"]).is_some_and(|s| d.scopes.iter().any(|x| x == s))
        }
        "plugin:qs|upsert_entity" => {
            let m = arg(args, &["entity", "module"]);
            module_ok(m) && arg(args, &["entity", "id"]).is_some_and(|id| Some(module_of(id)) == m)
        }
        "plugin:qs|list_entities" | "plugin:qs|count_entities" => module_ok(arg(args, &["module"])),
        "plugin:qs|delete_entity" | "plugin:qs|linked_entities" => module_ok(arg(args, &["id"]).map(module_of)),
        "plugin:qs|link_entities" | "plugin:qs|unlink_entities" => module_ok(arg(args, &["link", "src"]).map(module_of)),
        _ => true,
    };
    if ok {
        Ok(())
    } else {
        Err(format!("{cmd} reaches only the server's own module data from another device"))
    }
}

/// Calls that write a file into a folder the caller names, or read one it
/// names: from another device only inside the transfers folder (§6.5), where
/// the device puts its uploads and fetches results — never the server's own
/// files. `transfers` is `None` when the server offers no files.
pub fn check_paths(transfers: Option<&Path>, cmd: &str, args: &Value) -> Result<(), String> {
    let (dest, reads) = match cmd {
        "plugin:qs|bundle_export" => (arg(args, &["dest_dir"]).unwrap_or_default(), false),
        // An imported research report is read from the server's disk, with the CSV files beside it, and kept
        // for research_read: from another device only a report uploaded into the transfers folder.
        "plugin:script|research_import" => (arg(args, &["source"]).unwrap_or_default(), true),
        _ => return Ok(()),
    };
    let Some(transfers) = transfers else {
        return Err(format!("{cmd} needs the server's transfers folder, and this server offers no files"));
    };
    if inside(transfers, Path::new(dest)) {
        Ok(())
    } else {
        let how = if reads { "reads only from" } else { "writes only into" };
        Err(format!("From another device, {cmd} {how} the server's transfers folder ({})", transfers.display()))
    }
}

/// Whether `path` lies in `folder`, after resolving the links on the part of
/// it that exists. Relative paths and `..` never count.
fn inside(folder: &Path, path: &Path) -> bool {
    // Decided before the disk is touched: a network share (`\\host\share`, `//host/share`) or a device path
    // (`\\?\`, `\\.\`) is refused as typed — looking it up would already send the server's login to that host.
    let plain = |c: Component| match c {
        Component::Normal(_) | Component::RootDir => true,
        Component::Prefix(p) => matches!(p.kind(), Prefix::Disk(_)),
        _ => false,
    };
    if !path.is_absolute() || !path.components().all(plain) {
        return false;
    }
    let _ = std::fs::create_dir_all(folder);
    let Ok(folder) = std::fs::canonicalize(folder) else { return false };
    // The deepest existing ancestor, resolved; the rest appended as typed.
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(|n| n.to_os_string()) else { return false };
        rest.push(name);
        if !existing.pop() {
            return false;
        }
    }
    let Ok(mut resolved) = std::fs::canonicalize(&existing) else { return false };
    for name in rest.into_iter().rev() {
        resolved.push(name);
    }
    resolved.starts_with(&folder)
}

/// Results that could list other data are cut to the server's modules.
pub fn filter_result(manifest: &Manifest, cmd: &str, result: Value) -> Value {
    match (cmd, result) {
        ("plugin:qs|search_entities" | "plugin:qs|linked_entities", Value::Array(items)) => Value::Array(
            items
                .into_iter()
                .filter(|e| e.get("module").and_then(Value::as_str).is_some_and(|m| manifest.data.modules.iter().any(|x| x == m)))
                .collect(),
        ),
        (_, other) => other,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const TEST_MANIFEST: &str = r#"{
      "commands": {
        "plugin:notes|list_notes": "server:read",
        "plugin:systems|run_backtest": "server:compute",
        "plugin:notes|create_note": "server:write",
        "plugin:algo|start_bot": "server:external",
        "plugin:algo|wallet_export_key": "deny:read",
        "plugin:pilot|send_message": "client:external"
      },
      "plugins": { "core:window": "client:write", "shell": "client:external" },
      "events": ["bot:log"]
    }"#;

    #[test]
    fn roles_against_the_manifest() {
        let m = Manifest::parse(TEST_MANIFEST).unwrap();
        use Decision::*;
        let full = DeviceRole::Full;
        assert_eq!(decide(&m, full, "plugin:notes|list_notes"), Allow);
        assert_eq!(decide(&m, full, "plugin:notes|create_note"), Allow);
        assert_eq!(decide(&m, full, "plugin:algo|start_bot"), StepUp);
        assert!(matches!(decide(&m, full, "plugin:algo|wallet_export_key"), Deny(_)), "secrets never leave");
        assert!(matches!(decide(&m, full, "plugin:pilot|send_message"), Deny(_)), "client commands never run remotely");
        assert!(matches!(decide(&m, full, "plugin:window|set_title"), Deny(_)), "core plugins by their plugin entry");
        assert!(matches!(decide(&m, full, "plugin:shell|execute"), Deny(_)));
        assert!(matches!(decide(&m, full, "plugin:notes|drop_everything"), Deny(_)), "unknown is denied");
        assert!(matches!(decide(&m, full, "something_else"), Deny(_)));

        let nt = DeviceRole::NoTrading;
        assert_eq!(decide(&m, nt, "plugin:notes|create_note"), Allow);
        assert!(matches!(decide(&m, nt, "plugin:algo|start_bot"), Deny(_)));

        let ro = DeviceRole::ReadOnly;
        assert_eq!(decide(&m, ro, "plugin:notes|list_notes"), Allow);
        assert_eq!(decide(&m, ro, "plugin:systems|run_backtest"), Allow);
        assert!(matches!(decide(&m, ro, "plugin:notes|create_note"), Deny(_)));
        assert!(matches!(decide(&m, ro, "plugin:algo|start_bot"), Deny(_)));
    }

    #[test]
    fn the_bundled_manifest_is_complete_enough_to_trust() {
        let m = Manifest::bundled();
        assert!(m.command_count() > 600, "{}", m.command_count());
        assert_ne!(m.hash(), "invalid");
        assert_eq!(m.lookup("plugin:algo|wallet_export_key"), Some((Placement::Deny, Effect::Read)));
        assert_eq!(m.lookup("plugin:algo|start_bot").map(|e| e.0), Some(Placement::Server));
        assert_eq!(m.lookup("plugin:qs|server_status"), Some((Placement::Server, Effect::Read)));
        assert_eq!(m.lookup("plugin:fs|read_file").map(|e| e.0), Some(Placement::Client));
        assert!(m.events().iter().any(|e| e == "bot:log"));
        // A manifest is the same whatever line endings the checkout has.
        assert_eq!(Manifest::parse(&TEST_MANIFEST.replace('\n', "\r\n")).unwrap().hash(), Manifest::parse(TEST_MANIFEST).unwrap().hash());
    }

    #[test]
    fn core_data_only_for_the_servers_modules() {
        let m = Manifest::parse(r#"{"commands":{},"data":{"modules":["notes","algo"],"scopes":["notes","algo","todos"]}}"#).unwrap();
        let ok = |cmd: &str, args: Value| check_data(&m, cmd, &args).is_ok();
        assert!(ok("plugin:qs|get_setting", serde_json::json!({ "scope": "notes", "key": "x" })));
        assert!(ok("plugin:qs|set_setting", serde_json::json!({ "scope": "todos", "key": "sections", "value": [] })));
        assert!(!ok("plugin:qs|set_setting", serde_json::json!({ "scope": "core", "key": "server.role", "value": "local" })), "the server's own settings");
        assert!(!ok("plugin:qs|get_settings", serde_json::json!({})));
        assert!(ok("plugin:qs|upsert_entity", serde_json::json!({ "entity": { "id": "notes:note:1", "module": "notes" } })));
        assert!(!ok("plugin:qs|upsert_entity", serde_json::json!({ "entity": { "id": "core:workspace:1", "module": "notes" } })), "id and module agree");
        assert!(!ok("plugin:qs|list_entities", serde_json::json!({})), "everything is not the server's module data");
        assert!(ok("plugin:qs|list_entities", serde_json::json!({ "module": "algo" })));
        assert!(!ok("plugin:qs|delete_entity", serde_json::json!({ "id": "core:workspace:1" })));
        assert!(ok("plugin:qs|link_entities", serde_json::json!({ "link": { "src": "notes:note:1", "dst": "core:workspace:1", "rel": "x" } })));
        assert!(ok("plugin:notes|list_notes", serde_json::json!({})), "other commands are not data commands");
        let found = serde_json::json!([{ "id": "notes:note:1", "module": "notes" }, { "id": "core:workspace:1", "module": "core" }]);
        assert_eq!(filter_result(&m, "plugin:qs|search_entities", found).as_array().unwrap().len(), 1);
    }

    /// Commands that run code the caller supplies (a script's import, a
    /// strategy file, the interpreter path) and the export of every secret
    /// need Full trust and the PIN; reading, computing on the server's own
    /// code and linting (an AST, no import) stay open.
    #[test]
    fn code_and_secrets_need_full_trust_and_the_pin() {
        let m = Manifest::bundled();
        use Decision::*;
        for cmd in [
            "plugin:script|check_script",
            "plugin:script|save_script",
            "plugin:script|research_candidate",
            "plugin:algo|save_strategy",
            "plugin:algo|update_settings",
            "plugin:qs|bundle_export",
        ] {
            assert_eq!(decide(m, DeviceRole::Full, cmd), StepUp, "{cmd}");
            assert!(matches!(decide(m, DeviceRole::NoTrading, cmd), Deny(_)), "{cmd}");
            assert!(matches!(decide(m, DeviceRole::ReadOnly, cmd), Deny(_)), "{cmd}");
        }
        for cmd in ["plugin:script|lint_script", "plugin:algo|run_backtest", "plugin:algo|validate_strategy", "plugin:script|read_script"] {
            assert_eq!(decide(m, DeviceRole::ReadOnly, cmd), Allow, "{cmd}");
        }
        // The full check runs longer than an external call's default.
        assert_eq!(m.timeout("plugin:script|check_script"), Some(std::time::Duration::from_secs(1800)));
    }

    #[test]
    fn an_export_from_another_device_lands_in_the_transfers_folder() {
        let dir = std::env::temp_dir().join(format!("qs-authz-{}", std::process::id()));
        let transfers = dir.join("transfers");
        std::fs::create_dir_all(&transfers).unwrap();
        let export = |dest: &Path| check_paths(Some(&transfers), "plugin:qs|bundle_export", &serde_json::json!({ "dest_dir": dest }));
        assert!(export(&transfers).is_ok());
        assert!(export(&transfers.join("exports").join("today")).is_ok(), "a new folder inside");
        assert!(export(&dir).is_err(), "beside the transfers folder");
        assert!(export(&dir.join("Desktop")).is_err());
        assert!(export(&transfers.join("..").join("elsewhere")).is_err(), "no way out with ..");
        assert!(export(Path::new("transfers")).is_err(), "relative paths mean nothing remotely");
        assert!(check_paths(Some(&transfers), "plugin:qs|bundle_export", &serde_json::json!({})).is_err(), "no folder named");
        assert!(check_paths(None, "plugin:qs|bundle_export", &serde_json::json!({ "dest_dir": transfers })).is_err());
        assert!(check_paths(None, "plugin:notes|list_notes", &serde_json::json!({})).is_ok(), "other calls carry no paths");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A research report is read from the server's disk (and the CSV files beside it): from another device only
    /// one uploaded into the transfers folder. Network shares and device paths are refused before any lookup.
    #[test]
    fn a_report_import_from_another_device_reads_only_the_transfers_folder() {
        let dir = std::env::temp_dir().join(format!("qs-authz-import-{}", std::process::id()));
        let transfers = dir.join("transfers");
        std::fs::create_dir_all(&transfers).unwrap();
        let import = |source: &Path| check_paths(Some(&transfers), "plugin:script|research_import", &serde_json::json!({ "source": source }));
        assert!(import(&transfers.join("report.html")).is_ok());
        assert!(import(&dir.join("Documents").join("report.html")).is_err(), "the server's own files");
        assert!(import(&transfers.join("..").join("report.html")).is_err());
        let err = import(&dir.join("report.html")).unwrap_err();
        assert!(err.contains("reads only from"), "{err}");
        for share in [r"\\host\share\transfers\report.html", "//host/share/report.html", r"\\?\UNC\host\share\r.html", r"\\.\pipe\r.html"] {
            assert!(import(Path::new(share)).is_err(), "{share}");
            assert!(!inside(&transfers, Path::new(share)), "{share}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn roles_round_trip() {
        for r in [DeviceRole::Full, DeviceRole::NoTrading, DeviceRole::ReadOnly] {
            assert_eq!(DeviceRole::parse(r.as_str()), Some(r));
        }
        assert_eq!(DeviceRole::parse("admin"), None);
    }
}
