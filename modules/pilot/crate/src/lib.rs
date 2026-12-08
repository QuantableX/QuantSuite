//! QuantPilot — the suite's agent harness (docs/PLAN-QUANTPILOT.md, V2).
//!
//! A session is a terminal in the general memory vault or in a registered
//! workspace, from the console's PTY registry. Inside it, `claude`,
//! `codex`, `pi`, `omp`, `opencode`, `gemini` and any custom adapter are
//! wrapper commands that start the real CLI on this row's session — the
//! id, the permission mode, QuantMCP where the CLI takes it, the hooks,
//! the resume flag — and the user decides what runs by typing it.
//!
//! What the face and the panel know comes back as [`signals::Signal`]s:
//! from Claude's hooks through the relay, from a Codex or pi session file
//! through the watcher, or not at all — then the UI reads output activity
//! and the bell. This file is the plugin glue: commands, the session list,
//! the sink that forwards signals to the webview.

mod acp;
mod adapters;
mod agent_icons;
mod agent_tools;
mod auto_model;
mod browser;
mod browser_profiles;
mod checkpoints;
mod claude;
mod codex;
mod context;
mod contexts;
mod crew;
mod deploy;
mod db;
mod documents;
mod driver;
mod elicitation;
mod events;
mod files;
mod git;
mod github;
mod guides;
mod import;
mod lifecycle;
mod gitlab;
mod gitops;
mod hosts;
mod notify;
mod phone;
mod pi;
mod progress;
mod prompt;
mod providers;
mod relay;
mod review;
mod run_project;
mod runtime;
mod schedules;
mod settings;
mod shell;
mod skills;
mod stacks;
mod signals;
mod terminals;
mod threads;
mod telegram;
mod tracking;
mod triggers;
mod usage;
mod watch;

use adapters::{LaunchInput, SessionFiles};
use contexts::Context;
use db::{Database, SessionMeta};
use providers::AdapterStatus;
use qs_mod_console::{ConsoleState, OpenSessionRequest};
use serde::{Deserialize, Serialize};
use serde_json::json;
use settings::Settings;
use signals::{Signal, Sink};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;
use tauri::{
    plugin::{Builder, TauriPlugin},
    AppHandle, Emitter, Manager, State, Wry,
};

/// The Tauri event every signal rides on: `{ sessionId, event }`.
const EVENT_NAME: &str = "pilot-event";
const PTY_OWNER: &str = "pilot";

/// A launched session: its PTY in the console registry and its watcher.
struct Live {
    pty_id: String,
    watch: watch::Watch,
    display: String,
}

pub struct PilotState {
    data_dir: PathBuf,
    db: Arc<Database>,
    settings: Mutex<Settings>,
    relay_port: u16,
    live: Mutex<HashMap<String, Live>>,
    sink: Sink,
    /// V3: the provider processes behind chat threads.
    runtime: Arc<runtime::Runtime>,
    /// `@` search: one index per checkout (card 9).
    files: context::FileIndex,
    /// The terminal drawer's shells and Run terminals (card 13).
    drawer: terminals::Drawer,
    /// Threads open in their CLI's terminal UI: thread → its PTY (card 15).
    tui: Mutex<HashMap<String, String>>,
    /// Wakes the scheduled-resume task when a schedule changes (card 15).
    wake: Arc<tokio::sync::Notify>,
    /// Terminal sessions that start their agent at the first launch (round 2, card 11).
    autostart: Mutex<std::collections::HashSet<String>>,
    /// Threads whose current turn is the one repair a failed check queued (round 2, card 12).
    repairs: Mutex<std::collections::HashSet<String>>,
    /// Thread → the token in its QuantMCP URL; it names the caller of a `quantsuite.pilot.*` tool (card 22).
    mcp_tokens: Mutex<HashMap<String, String>>,
    /// The thread on screen with its inspector, as the frontend reports it.
    ui_visible: Mutex<Option<String>>,
    /// Wakes the schedule engine when a schedule changes (round 3, card 03).
    schedule_wake: Arc<tokio::sync::Notify>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// QuantMCP's port: 3100 in release, 3101 in dev builds — the mcp module's
/// own rule, so a dev suite talks to its own server.
fn mcp_url() -> String {
    let port: u16 = if cfg!(debug_assertions) { 3101 } else { 3100 };
    format!("http://localhost:{port}/mcp")
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Envelope<'a> {
    session_id: &'a str,
    event: &'a Signal,
}

fn context_of(meta: &SessionMeta) -> Context {
    Context {
        id: meta.context_id.clone(),
        name: meta.context_name.clone(),
        path: meta.cwd.clone(),
        kind: if meta.context_id == contexts::GENERAL_ID { "general".into() } else { "workspace".into() },
    }
}

fn pty_alive(console: &ConsoleState, pty_id: &str) -> bool {
    console.sessions().iter().any(|m| m.id == pty_id && !m.exited)
}

// ── Persistence: what the panel shows when nothing is running ──

fn persist(db: &Database, sid: &str, signal: &Signal) {
    let result: Result<(), String> = match signal {
        Signal::Bound { provider_session_id, .. } => {
            db.set_provider_session(sid, provider_session_id).map_err(|e| e.to_string())
        }
        // The model a CLI reports is a display name, not a launch value —
        // the row's own `model` stays what the user set.
        Signal::Vitals { cost_usd, input_tokens, output_tokens, .. } => {
            db.set_usage(sid, *input_tokens, *output_tokens, *cost_usd).map_err(|e| e.to_string())
        }
        Signal::Title { title } => match db.get_session(sid) {
            Ok(Some(meta)) if meta.title.trim().is_empty() => db.set_title(sid, title).map_err(|e| e.to_string()),
            Ok(_) => Ok(()),
            Err(e) => Err(e.to_string()),
        },
        Signal::State { state, detail } if state == "error" => db.set_error(sid, detail.as_deref()).map_err(|e| e.to_string()),
        Signal::Turn { status } if status == "completed" => db.touch(sid).map_err(|e| e.to_string()),
        _ => Ok(()),
    };
    if let Err(e) = result {
        eprintln!("pilot: persisting a signal failed: {e}");
    }
}

/// The user typed an adapter's command in the session's terminal: the row
/// belongs to that adapter now, and the watcher tails its session file.
fn on_launched(state: &PilotState, session_id: &str, adapter_id: &str) {
    let settings = lock(&state.settings).clone();
    let Some(adapter) = adapters::find(&settings, adapter_id) else {
        return;
    };
    let changed = state.db.set_provider(session_id, adapter_id).unwrap_or(false);
    let known = state
        .db
        .get_session(session_id)
        .ok()
        .flatten()
        .and_then(|m| m.provider_session_id)
        .filter(|s| !s.is_empty());
    let known_id = if changed { None } else { known };
    if known_id.is_none() {
        if let Some(binding) = adapter.immediate_binding(session_id) {
            let _ = state.db.set_provider_session(session_id, &binding);
        }
    }
    let _ = state.db.set_error(session_id, None);
    let _ = state.db.touch(session_id);
    if let Some(l) = lock(&state.live).get(session_id) {
        l.watch.set_target(watch::Target { store: adapter.store(), known_id, launched_at: SystemTime::now() });
    }
}

// ── Commands ──

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PilotStatus {
    adapters: Vec<AdapterStatus>,
    /// More accounts of Claude Code and Codex (round 3, card 02).
    instances: Vec<providers::InstanceStatus>,
    shell: String,
    mcp_url: String,
    general_path: String,
    data_dir: String,
    relay_port: u16,
}

#[tauri::command(async)]
fn pilot_status(app: AppHandle, state: State<'_, PilotState>) -> PilotStatus {
    let settings = lock(&state.settings).clone();
    let adapters = adapters::all(&settings);
    PilotStatus {
        adapters: providers::status_all(&adapters, &settings),
        instances: providers::instances_status(&adapters, &settings),
        shell: shell::resolve(&settings.shell),
        mcp_url: mcp_url(),
        general_path: contexts::general_vault(&app).to_string_lossy().into_owned(),
        data_dir: state.data_dir.to_string_lossy().into_owned(),
        relay_port: state.relay_port,
    }
}

#[tauri::command(async)]
fn pilot_contexts(app: AppHandle) -> Vec<Context> {
    contexts::list(&app)
}

#[tauri::command(async)]
fn pilot_settings_get(state: State<'_, PilotState>) -> Settings {
    lock(&state.settings).clone()
}

#[tauri::command(async)]
fn pilot_settings_set(state: State<'_, PilotState>, settings: Settings) -> Result<Settings, String> {
    // The last choices stay the app's own record (round 2, card 03).
    let settings = settings.with_account_homes(&state.data_dir).normalized().merged_into(&lock(&state.settings));
    // An account's folder exists before its CLI is pointed at it (Codex
    // refuses a CODEX_HOME that does not); what is inside stays the CLI's.
    for i in &settings.instances {
        std::fs::create_dir_all(&i.home).map_err(|e| format!("could not create the folder of the account {}: {e}", i.label))?;
    }
    settings::write(&state.data_dir, &settings)?;
    agent_icons::prune(&state.data_dir, &custom_ids(&settings));
    github::set_enabled(settings.github);
    gitlab::set_enabled(settings.gitlab);
    *lock(&state.settings) = settings.clone();
    Ok(settings)
}

fn custom_ids(settings: &Settings) -> Vec<String> {
    settings.custom.iter().map(|c| c.id.clone()).collect()
}

/// Round 2, card 01: the images the user chose for their own agents, id →
/// data URL (the built-in agents' logos are bundled with the app).
#[tauri::command(async)]
fn pilot_agent_icons(state: State<'_, PilotState>) -> std::collections::BTreeMap<String, String> {
    let ids = custom_ids(&lock(&state.settings));
    agent_icons::all(&state.data_dir, &ids)
}

/// Check an image file and store it as a custom agent's icon (PNG, JPEG or
/// WebP, at most 256 KB); returns its data URL.
#[tauri::command(async)]
fn pilot_agent_icon_set(state: State<'_, PilotState>, id: String, path: String) -> Result<String, String> {
    agent_icons::set(&state.data_dir, &id, Path::new(&path))
}

/// The custom agent shows its letter again.
#[tauri::command(async)]
fn pilot_agent_icon_clear(state: State<'_, PilotState>, id: String) -> Result<(), String> {
    agent_icons::clear(&state.data_dir, &id)
}

/// Settings → Keybindings (card 17): the user's rules, a JSON array in the
/// data dir (`keybindings.json`). The app checks each rule and skips the
/// invalid ones; `None` when there is no file.
#[tauri::command(async)]
fn pilot_keybindings_get(state: State<'_, PilotState>) -> Result<Option<String>, String> {
    match std::fs::read_to_string(state.data_dir.join("keybindings.json")) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

#[tauri::command(async)]
fn pilot_keybindings_set(state: State<'_, PilotState>, rules: serde_json::Value) -> Result<(), String> {
    let list = rules.as_array().ok_or("keybindings are a list of rules")?;
    if list.len() > 256 {
        return Err("at most 256 keybinding rules".into());
    }
    let text = serde_json::to_string_pretty(&rules).map_err(|e| e.to_string())?;
    let path = state.data_dir.join("keybindings.json");
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

/// Update an agent CLI (card 19). A dry run says how it would update; a run
/// executes the installer and reads the version again.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateResult {
    plan: providers::UpdatePlan,
    ran: bool,
    ok: bool,
    before: Option<String>,
    after: Option<String>,
    /// The end of what the installer printed.
    output: String,
}

#[tauri::command(async)]
fn pilot_provider_update(state: State<'_, PilotState>, id: String, dry_run: Option<bool>) -> Result<UpdateResult, String> {
    let settings = lock(&state.settings).clone();
    let adapter = adapters::find(&settings, &id).ok_or_else(|| format!("unknown agent '{id}'"))?;
    let exe = providers::resolve(&adapter, &settings).ok_or_else(|| format!("{} is not installed", adapter.label))?;
    let found = std::path::PathBuf::from(&exe.found);
    let plan = providers::update_plan_for(&adapter, &found).ok_or_else(|| format!("{} has no update command QuantPilot knows", adapter.label))?;
    let before = providers::version_of(&found);
    if dry_run.unwrap_or(true) {
        return Ok(UpdateResult { plan, ran: false, ok: true, before, after: None, output: String::new() });
    }
    let cmd = if cfg!(windows) && plan.program == "npm" {
        // npm is a .cmd shim.
        let mut c = std::process::Command::new("cmd");
        c.arg("/C").arg("npm").args(&plan.args);
        c
    } else {
        let mut c = std::process::Command::new(&plan.program);
        c.args(&plan.args);
        c
    };
    #[cfg(windows)]
    let cmd = {
        use std::os::windows::process::CommandExt;
        let mut cmd = cmd;
        cmd.creation_flags(0x0800_0000);
        cmd
    };
    let (ok, out, err) = providers::run_capture_split(cmd, std::time::Duration::from_secs(600))?;
    let text = format!("{out}{err}");
    let tail: String = text.chars().rev().take(4000).collect::<Vec<_>>().into_iter().rev().collect();
    let after = providers::version_of(&found);
    Ok(UpdateResult { plan, ran: true, ok, before, after, output: tail })
}

/// Settings → Source control (card 19): is `gh` installed and signed in.
#[tauri::command(async)]
fn pilot_gh_status() -> Result<(), String> {
    github::ready()
}

/// Settings → Advanced (card 19): what a bug report needs, without secrets —
/// variable names, never their values.
fn diagnostics(state: &PilotState) -> String {
    let s = lock(&state.settings).clone();
    let names = |m: &std::collections::BTreeMap<String, String>| m.keys().cloned().collect::<Vec<_>>().join(", ");
    let mut out = format!(
        "QuantPilot {}\nOS: {} {}\nData: {}\nSettings: v{}, default agent {}, mode {}, workspace {}, QuantMCP {}, saved Claude login {}\nGlobal env: {}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        state.data_dir.display(),
        s.version,
        s.default_provider,
        s.default_mode,
        s.new_thread_workspace,
        s.attach_quantmcp,
        s.prefer_saved_claude_login,
        names(&s.env),
    );
    for (id, p) in &s.providers {
        out.push_str(&format!("Agent {id}: args {:?}, env {}, models {}, disabled {}\n", p.args, names(&p.env), p.models.len(), p.disabled));
    }
    for a in adapters::all(&s) {
        match providers::resolve(&a, &s) {
            Some(exe) => out.push_str(&format!("{}: {} ({})\n", a.label, exe.found, providers::version_of(std::path::Path::new(&exe.found)).unwrap_or_else(|| "version unreadable".into()))),
            None => out.push_str(&format!("{}: not found\n", a.label)),
        }
    }
    out.push_str(&format!("Threads: {}\n", state.db.list_sessions().map(|l| l.len()).unwrap_or(0)));
    out
}

#[tauri::command(async)]
fn pilot_diagnostics(state: State<'_, PilotState>) -> String {
    diagnostics(&state)
}

/// The diagnostics and the newest part of the suite's log, saved to
/// Downloads and shown in Explorer.
// ── Storage (parity 19) ──

#[tauri::command(async)]
fn pilot_storage_inventory(state: State<'_, PilotState>) -> Vec<db::StorageCategory> {
    state.db.storage_inventory(&state.data_dir)
}

/// The dry run of `policy`; `drafts` are the paths the composer still holds.
#[tauri::command(async)]
fn pilot_storage_plan(state: State<'_, PilotState>, policy: db::StoragePolicy, drafts: Vec<String>) -> db::StoragePlan {
    state.db.storage_plan(&state.data_dir, &policy, &drafts, &state.runtime.busy_threads(), now())
}

/// Cleans up by `policy`: only the `shown` items of its plan when given (the
/// Settings preview), else the whole plan (the daily run, which also records
/// when it ran).
#[tauri::command(async)]
fn pilot_storage_clean(state: State<'_, PilotState>, policy: db::StoragePolicy, drafts: Vec<String>, shown: Option<Vec<String>>, daily: Option<bool>) -> Result<db::StorageCleanResult, String> {
    let daily = daily.unwrap_or(false);
    if daily {
        let current = lock(&state.settings).storage.clone();
        if !current.auto || current.last_run.is_some_and(|t| now() - t < 23 * 60 * 60 * 1000) {
            return Ok(db::StorageCleanResult::default());
        }
    }
    let plan = state.db.storage_plan(&state.data_dir, &policy, &drafts, &state.runtime.busy_threads(), now());
    let shown: Option<std::collections::HashSet<String>> = shown.map(|s| s.into_iter().collect());
    let when = chrono::Local::now();
    let result = state.db.storage_clean(&state.data_dir, &plan, shown.as_ref(), &when.format("%Y-%m-%d").to_string());
    db::log_storage_run(&state.data_dir, &when.format("%Y-%m-%dT%H:%M").to_string(), &plan, &result);
    if daily {
        let mut settings = lock(&state.settings).clone();
        settings.storage.last_run = Some(now());
        settings::write(&state.data_dir, &settings)?;
        *lock(&state.settings) = settings;
    }
    Ok(result)
}

/// The taskbar badge (parity 20): how many threads wait on the user.
#[tauri::command(async)]
fn pilot_attention_badge(app: AppHandle, count: u32) -> Result<(), String> {
    notify::set_badge(&app, count)
}

#[tauri::command(async)]
fn pilot_export_logs(state: State<'_, PilotState>) -> Result<String, String> {
    let mut text = diagnostics(&state);
    let log = qs_core::paths::logs_dir().join("quantsuite.log");
    if let Ok(bytes) = std::fs::read(&log) {
        let start = bytes.len().saturating_sub(512 * 1024);
        text.push_str(&format!("\n--- {} (last {} KB) ---\n", log.display(), (bytes.len() - start) / 1024));
        text.push_str(&String::from_utf8_lossy(&bytes[start..]));
    }
    let dir = dirs::download_dir().unwrap_or_else(std::env::temp_dir);
    let path = dir.join(format!("quantpilot-diagnostics-{}.txt", chrono::Local::now().format("%Y%m%d-%H%M%S")));
    std::fs::write(&path, text).map_err(|e| e.to_string())?;
    reveal(&path);
    Ok(path.to_string_lossy().into_owned())
}

/// The pilot's data folder in Explorer.
#[tauri::command(async)]
fn pilot_open_data_dir(state: State<'_, PilotState>) {
    let _ = std::process::Command::new("explorer").arg(&state.data_dir).spawn();
}

fn reveal(path: &std::path::Path) {
    let _ = std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
}

#[tauri::command(async)]
fn pilot_sessions_list(app: AppHandle, state: State<'_, PilotState>) -> Result<Vec<SessionMeta>, String> {
    // Threads nobody touched for the configured days move to Settled (card 7).
    let days = lock(&state.settings).auto_settle_days;
    match state.db.auto_settle(days, &state.runtime.busy_threads()) {
        // Their "run on settle" actions run (card 13).
        Ok(settled) => settled.iter().for_each(|id| threads::on_settled(&app, &state, id)),
        Err(e) => eprintln!("pilot: auto-settle failed: {e}"),
    }
    state.db.list_sessions().map_err(|e| e.to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateSession {
    context_id: Option<String>,
    mode: Option<String>,
    title: Option<String>,
    /// Start this agent in the new terminal right away (round 2, card 11:
    /// agents without a chat protocol, from the agent menu).
    provider: Option<String>,
}

/// A new row: a terminal in a context. Which agent runs in it is decided
/// in the terminal.
#[tauri::command(async)]
fn pilot_session_create(app: AppHandle, state: State<'_, PilotState>, req: CreateSession) -> Result<SessionMeta, String> {
    let settings = lock(&state.settings).clone();
    let context_id = req.context_id.unwrap_or_else(|| contexts::GENERAL_ID.into());
    let ctx = contexts::resolve(&app, &context_id).ok_or_else(|| format!("unknown context '{context_id}'"))?;
    let mode = req.mode.filter(|m| settings::valid_mode(m)).unwrap_or_else(|| settings.default_mode.clone());
    let start = req.provider.map(|p| p.trim().to_string()).filter(|p| !p.is_empty());
    if let Some(p) = &start {
        if adapters::find(&settings, p).is_none() {
            return Err(format!("unknown agent '{p}'"));
        }
    }
    let stamp = now();
    let meta = SessionMeta {
        id: uuid::Uuid::new_v4().to_string(),
        provider: start.clone().unwrap_or_default(),
        provider_session_id: None,
        title: req.title.unwrap_or_default().trim().to_string(),
        context_id: ctx.id,
        context_name: ctx.name,
        cwd: ctx.path,
        model: String::new(),
        mode,
        created_at: stamp,
        updated_at: stamp,
        cost_usd: 0.0,
        input_tokens: 0,
        output_tokens: 0,
        last_error: None,
        kind: "terminal".into(),
        effort: String::new(),
        title_source: "auto".into(),
        fast: false,
        auto_model: false,
        notice: None,
        tags: Vec::new(),
        instance: String::new(), parent_id: None,
        state: "idle".into(),
        context_tokens: None,
        context_window: None,
        last_activity_at: stamp,
        pinned: false,
        sort_key: stamp as f64,
        settled_at: None,
        snoozed_until: None,
        auto_settle: true,
        workspace_mode: "local".into(),
        base_branch: String::new(),
        branch: String::new(),
        worktree_path: None,
    };
    state.db.insert_session(&meta).map_err(|e| e.to_string())?;
    if start.is_some() {
        lock(&state.autostart).insert(meta.id.clone());
    }
    Ok(meta)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionDetail {
    meta: SessionMeta,
    /// The console PTY to attach to, while the process lives.
    pty_id: Option<String>,
    alive: bool,
    display: Option<String>,
}

fn live_of(app: &AppHandle, state: &PilotState, id: &str) -> (Option<String>, bool, Option<String>) {
    let live = lock(&state.live);
    let Some(l) = live.get(id) else {
        return (None, false, None);
    };
    let alive = app.try_state::<ConsoleState>().map(|c| pty_alive(&c, &l.pty_id)).unwrap_or(false);
    (Some(l.pty_id.clone()), alive, Some(l.display.clone()))
}

#[tauri::command(async)]
fn pilot_session_open(app: AppHandle, state: State<'_, PilotState>, id: String) -> Result<SessionDetail, String> {
    let meta = state
        .db
        .get_session(&id)
        .map_err(|e| e.to_string())?
        .ok_or("unknown session")?;
    let (pty_id, alive, display) = live_of(&app, &state, &id);
    Ok(SessionDetail { meta, pty_id, alive, display })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LaunchResult {
    pty_id: String,
    /// The bound adapter's wrapper resumes its session when typed.
    resumed: bool,
    /// The shell and the commands defined in it, for the header.
    display: String,
    /// `true` when the PTY was already running and was handed back as is.
    attached: bool,
}

/// The files a session's wrappers point at, rewritten at every launch.
fn write_session_files(dir: &Path, system_append: &str, mcp_url: Option<&str>, relay_port: u16) -> Result<SessionFiles, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("session dir: {e}"))?;
    let context = dir.join("context.txt");
    std::fs::write(&context, system_append).map_err(|e| format!("context.txt: {e}"))?;
    let mcp = match mcp_url {
        Some(url) => {
            let p = dir.join("mcp.json");
            let cfg = json!({ "mcpServers": { "quantsuite": { "type": "http", "url": url } } });
            qs_core::paths::write_atomic(&p, cfg.to_string().as_bytes()).map_err(|e| format!("mcp.json: {e}"))?;
            Some(p)
        }
        None => None,
    };
    let claude_settings = dir.join("claude-settings.json");
    qs_core::paths::write_atomic(&claude_settings, adapters::claude_settings_json(relay_port).as_bytes())
        .map_err(|e| format!("claude-settings.json: {e}"))?;
    Ok(SessionFiles { context, mcp, claude_settings })
}

/// Open the session's terminal — or hand back the PTY it already runs in.
/// A dead PTY (the shell exited, the app did not) is replaced.
#[tauri::command(async)]
fn pilot_session_launch(
    app: AppHandle,
    state: State<'_, PilotState>,
    webview: tauri::Webview,
    id: String,
    cols: Option<u16>,
    rows: Option<u16>,
) -> Result<LaunchResult, String> {
    let console = app.try_state::<ConsoleState>().ok_or("the console module is not loaded")?;
    let meta = state
        .db
        .get_session(&id)
        .map_err(|e| e.to_string())?
        .ok_or("unknown session")?;

    if let Some(l) = lock(&state.live).get(&id) {
        if pty_alive(&console, &l.pty_id) {
            return Ok(LaunchResult { pty_id: l.pty_id.clone(), resumed: false, display: l.display.clone(), attached: true });
        }
    }
    if let Some(old) = lock(&state.live).remove(&id) {
        old.watch.stop();
        let _ = console.ptys.close(&old.pty_id);
        console.remove_meta(&old.pty_id);
    }

    let settings = lock(&state.settings).clone();
    let ctx = context_of(&meta);
    if ctx.kind == "general" {
        std::fs::create_dir_all(&ctx.path).map_err(|e| format!("general vault: {e}"))?;
    }
    let general = contexts::general_vault(&app);
    let mcp = settings.attach_quantmcp.then(mcp_url);
    let system_append = prompt::system_append(&ctx, &general, mcp.as_deref(), false);
    let dir = shell::session_dir(&state.data_dir, &id);
    let files = write_session_files(&dir, &system_append, mcp.as_deref(), state.relay_port)?;
    let input = LaunchInput {
        meta: &meta,
        ctx: &ctx,
        general_vault: &general,
        mcp_url: mcp.as_deref(),
        settings: &settings,
        files: &files,
    };

    // One wrapper per adapter this machine has; the bound one resumes.
    let mut wrappers = Vec::new();
    let mut resumed = false;
    for adapter in adapters::all(&settings) {
        let Some(exe) = providers::resolve(&adapter, &settings) else {
            continue;
        };
        let (w, r) = adapters::wrapper(&adapter, &exe, &input);
        if adapter.id == meta.provider {
            resumed = r;
        }
        wrappers.push(w);
    }
    let names: Vec<&str> = wrappers.iter().map(|w| w.command.as_str()).collect();
    let commands = if names.is_empty() { "no agent CLI found".to_string() } else { names.join(", ") };

    let shell_path = shell::resolve(&settings.shell);
    let kind = shell::kind_of(&shell_path);
    let shell_name = Path::new(&shell_path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| shell_path.clone());
    let hint = format!("QuantPilot · this terminal is one session (permissions: {}) · {commands} start here as it", meta.mode);
    let args = match shell::init_file_name(kind) {
        Some(name) => {
            let init = dir.join(name);
            // A session made for one agent starts it at its first launch (round 2, card 11).
            let mut script = shell::init_script(kind, &id, state.relay_port, &wrappers, &hint);
            if lock(&state.autostart).remove(&id) && wrappers.iter().any(|w| w.command == meta.provider) {
                script = shell::with_start(kind, script, &meta.provider);
            }
            std::fs::write(&init, script)
                .map_err(|e| format!("{name}: {e}"))?;
            shell::shell_args(kind, &init, &hint)
        }
        None => Vec::new(),
    };
    let env = vec![
        ("QS_PILOT_SESSION".to_string(), id.clone()),
        ("QS_PILOT_PORT".to_string(), state.relay_port.to_string()),
        ("QS_PILOT_DIR".to_string(), dir.to_string_lossy().into_owned()),
        ("QS_PILOT_VAULT".to_string(), general.to_string_lossy().replace('\\', "/")),
    ];

    let pty_id = qs_mod_console::spawn_session(
        &app,
        &console,
        webview.label(),
        OpenSessionRequest {
            cwd: meta.cwd.clone(),
            shell: Some(shell_path.clone()),
            cols,
            rows,
            owner: Some(PTY_OWNER.into()),
            args,
            env,
        },
    )?;
    let _ = state.db.set_error(&id, None);
    let _ = state.db.touch(&id);

    let watch = watch::start(
        app.clone(),
        state.sink.clone(),
        watch::WatchSpec { session_id: id.clone(), pty_id: pty_id.clone(), cwd: meta.cwd.clone() },
    );
    let display = format!("{shell_name} · {commands}");
    lock(&state.live).insert(id.clone(), Live { pty_id: pty_id.clone(), watch, display: display.clone() });

    (state.sink)(&id, Signal::State { state: "idle".into(), detail: None });
    let _ = qs_core::bus::publish(
        &app,
        qs_core::bus::Event::new("pilot.session.launched", "pilot", json!({ "sessionId": id, "shell": shell_name })),
    );
    Ok(LaunchResult { pty_id, resumed, display, attached: false })
}

fn stop_live(app: &AppHandle, state: &PilotState, id: &str) {
    let Some(l) = lock(&state.live).remove(id) else {
        return;
    };
    l.watch.stop();
    if let Some(console) = app.try_state::<ConsoleState>() {
        let _ = console.ptys.close(&l.pty_id);
        console.remove_meta(&l.pty_id);
    }
    (state.sink)(id, Signal::State { state: "offline".into(), detail: None });
    (state.sink)(id, Signal::Exited);
}

/// End the terminal; the session stays in the list and resumes on the next open.
#[tauri::command(async)]
fn pilot_session_stop(app: AppHandle, state: State<'_, PilotState>, id: String) -> Result<(), String> {
    stop_live(&app, &state, &id);
    Ok(())
}

#[tauri::command(async)]
fn pilot_session_delete(app: AppHandle, state: State<'_, PilotState>, id: String) -> Result<(), String> {
    // A crew goes with its orchestrator; a worker's task fails (round 2, card 07).
    crew::on_thread_deleted(&app, &state, &id);
    stop_live(&app, &state, &id);
    state.runtime.stop(&id);
    // Its drawer terminals (shells, dev servers, project actions) go with it.
    terminals::close_thread(&app, &state.drawer, &id);
    // The thread's checkpoints go with it (card 11).
    if let Some(root) = state.db.get_session(&id).ok().flatten().and_then(|m| checkpoints::repo_root(Path::new(&m.cwd))) {
        checkpoints::prune(&root, &id);
    }
    state.db.delete_session(&id).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_dir_all(shell::session_dir(&state.data_dir, &id));
    Ok(())
}

/// Title now; model and mode at the next launch — the wrappers bake both in.
#[tauri::command(async)]
fn pilot_session_update(
    state: State<'_, PilotState>,
    id: String,
    title: Option<String>,
    model: Option<String>,
    mode: Option<String>,
) -> Result<SessionMeta, String> {
    if let Some(t) = title.as_deref() {
        state.db.set_title(&id, t.trim()).map_err(|e| e.to_string())?;
    }
    if let Some(m) = model.as_deref() {
        state.db.set_model(&id, m.trim()).map_err(|e| e.to_string())?;
    }
    if let Some(m) = mode.as_deref().filter(|m| settings::valid_mode(m)) {
        state.db.set_mode(&id, m).map_err(|e| e.to_string())?;
    }
    state
        .db
        .get_session(&id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "unknown session".into())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeInfo {
    pty_id: Option<String>,
    alive: bool,
}

/// Every session's PTY, for a webview that reloaded while the terminals kept running.
#[tauri::command(async)]
fn pilot_runtime_state(app: AppHandle, state: State<'_, PilotState>) -> Result<HashMap<String, RuntimeInfo>, String> {
    let sessions = state.db.list_sessions().map_err(|e| e.to_string())?;
    Ok(sessions
        .iter()
        .map(|m| {
            let (pty_id, alive, _) = live_of(&app, &state, &m.id);
            (m.id.clone(), RuntimeInfo { pty_id, alive })
        })
        .collect())
}

// ── Plugin ──

pub fn init() -> TauriPlugin<Wry> {
    Builder::<Wry>::new("pilot")
        // Parity 20: coming forward after a flash opens the thread that asked.
        .on_event(|app, event| {
            if let tauri::RunEvent::WindowEvent { label, event: tauri::WindowEvent::Focused(true), .. } = event {
                if label == "main" {
                    notify::activated(app);
                }
            }
        })
        .setup(|app, _api| {
            let data_dir = qs_core::paths::ensure_module("pilot")?;
            documents::init(data_dir.join("attachments").join(".documents"));
            let db = Arc::new(Database::open(&data_dir.join("pilot.db"))?);
            let settings = settings::read(&data_dir);
            github::set_enabled(settings.github);
            gitlab::set_enabled(settings.gitlab);

            let sink: Sink = {
                let app = app.clone();
                let db = db.clone();
                Arc::new(move |session_id: &str, signal: Signal| {
                    persist(&db, session_id, &signal);
                    if let Signal::Launched { adapter } = &signal {
                        if let Some(state) = app.try_state::<PilotState>() {
                            on_launched(&state, session_id, adapter);
                        }
                    }
                    let _ = app.emit(EVENT_NAME, Envelope { session_id, event: &signal });
                    if let Signal::Turn { status } = &signal {
                        if status == "completed" {
                            let _ = qs_core::bus::publish(
                                &app,
                                qs_core::bus::Event::new("pilot.turn.completed", "pilot", json!({ "sessionId": session_id })),
                            );
                        }
                    }
                })
            };

            let relay_port = match relay::start(sink.clone()) {
                Ok(port) => port,
                Err(e) => {
                    eprintln!("pilot: {e} — the wrappers cannot report and Claude Code hooks will not arrive");
                    0
                }
            };

            let thread_sink: runtime::EventSink = {
                let app = app.clone();
                Arc::new(move |thread_id: &str, seq: u64, event: &events::ThreadEvent| {
                    let _ = app.emit(events::EVENT_NAME, events::Envelope { thread_id, seq, event });
                    // An open phone page looks again (round 4, card 1).
                    if matches!(event, events::ThreadEvent::Item { .. } | events::ThreadEvent::Turn { .. } | events::ThreadEvent::State { .. } | events::ThreadEvent::Title { .. }) {
                        if let Some(phone) = app.try_state::<phone::PhoneState>() {
                            phone.ping(thread_id);
                        }
                    }
                    // The Telegram bot hears of waits and turn ends (round 4, card 2).
                    if let Some(bot) = app.try_state::<telegram::TelegramAppState>() {
                        bot.on_thread_event(thread_id, event);
                    }
                    if let events::ThreadEvent::State { state, .. } = event {
                        if state == "waiting" {
                            if let Some(pilot) = app.try_state::<PilotState>() {
                                let mode = lock(&pilot.settings).notify.clone();
                                let title = pilot.db.get_session(thread_id).ok().flatten().map(|t| t.title).unwrap_or_default();
                                let detail = pilot.db.pending_request_line(thread_id).unwrap_or_else(|| "Waiting for you".into());
                                notify::needs_you(&app, &mode, thread_id, &title, &detail);
                            }
                        }
                    }
                    if let events::ThreadEvent::Turn { status, .. } = event {
                        if status == "completed" {
                            let _ = qs_core::bus::publish(
                                &app,
                                qs_core::bus::Event::new(
                                    "pilot.turn.completed",
                                    "pilot",
                                    json!({ "sessionId": thread_id, "threadId": thread_id }),
                                ),
                            );
                        }
                    }
                })
            };
            let runtime = runtime::Runtime::new(db.clone(), thread_sink);
            {
                let app = app.clone();
                runtime.set_turn_end_hook(Arc::new(move |thread_id: &str, status: driver::TurnStatus| {
                    threads::after_turn(&app, thread_id, status);
                }));
            }
            {
                let app = app.clone();
                runtime.set_queue_ready_hook(Arc::new(move |thread_id: &str| {
                    if let Some(state) = app.try_state::<PilotState>() {
                        let _ = threads::send_next(&app, &state, thread_id);
                    }
                }));
            }
            {
                let runtime = runtime.clone();
                qs_core::shutdown::on_shutdown(app, "pilot", Box::new(move || runtime.stop_all()));
            }

            app.manage(PilotState {
                data_dir,
                db,
                settings: Mutex::new(settings),
                relay_port,
                live: Mutex::new(HashMap::new()),
                sink,
                runtime,
                files: context::FileIndex::default(),
                drawer: terminals::Drawer::default(),
                tui: Mutex::new(HashMap::new()),
                wake: Arc::new(tokio::sync::Notify::new()),
                autostart: Mutex::new(Default::default()),
                repairs: Mutex::new(Default::default()),
                mcp_tokens: Mutex::new(HashMap::new()),
                ui_visible: Mutex::new(None),
                schedule_wake: Arc::new(tokio::sync::Notify::new()),
            });
            app.manage(phone::PhoneState::default());
            phone::start_saved(app);
            app.manage(telegram::TelegramAppState::default());
            telegram::start_saved(app);
            if let Some(state) = app.try_state::<PilotState>() {
                deploy::after_restart(&state.db);
            }
            app.manage(triggers::TriggersState::default());
            triggers::start_saved(app);
            tauri::async_runtime::spawn(threads::resume_scheduler(app.clone()));
            // Crews (round 2, card 07): workers the close interrupted are stalled; timeouts.
            if let Some(state) = app.try_state::<PilotState>() {
                crew::after_restart(&state.db);
            }
            tauri::async_runtime::spawn(crew::watchdog(app.clone()));
            // Scheduled prompts (round 3, card 03): one task, asleep until the next slot.
            tauri::async_runtime::spawn(schedules::scheduler(app.clone()));
            tauri::async_runtime::spawn(triggers::poller(app.clone()));
            app.manage(browser::BrowserState::default());

            qs_core::tray::register_entry(
                app,
                qs_core::tray::TrayEntry {
                    module: "pilot".into(),
                    label: "QuantPilot".into(),
                    route: "/pilot".into(),
                    toggle_window: None,
                },
            );
            Ok(())
        })
        .invoke_handler(qs_core::diagnostics::traced(tauri::generate_handler![
            pilot_status,
            pilot_contexts,
            pilot_settings_get,
            pilot_settings_set,
            pilot_sessions_list,
            pilot_session_create,
            pilot_session_open,
            pilot_session_launch,
            pilot_session_stop,
            pilot_session_delete,
            pilot_session_update,
            pilot_runtime_state,
            threads::pilot_thread_create,
            threads::pilot_thread_snapshot,
            threads::pilot_thread_send,
            threads::pilot_thread_answer,
            threads::pilot_thread_interrupt,
            threads::pilot_thread_update,
            threads::pilot_provider_catalog,
            threads::pilot_queue_list,
            threads::pilot_queue_add,
            threads::pilot_queue_update,
            threads::pilot_queue_remove,
            threads::pilot_queue_send_now,
            threads::pilot_queue_resume,
            threads::pilot_thread_steer,
            threads::pilot_attachment_save_text,
            threads::pilot_thread_arrange,
            threads::pilot_files_search,
            threads::pilot_attachment_save_image,
            threads::pilot_attachment_save_file,
            threads::pilot_document_extract,
            threads::pilot_document_cancel,
            threads::pilot_skills,
            threads::pilot_diff_list,
            threads::pilot_diff_file,
            threads::pilot_diff_patches,
            threads::pilot_editors,
            threads::pilot_open_in,
            threads::pilot_diff_action,
            threads::pilot_thread_revert,
            threads::pilot_git_info,
            threads::pilot_git_branches,
            threads::pilot_git_checkout,
            threads::pilot_thread_set_workspace,
            threads::pilot_worktree_previous,
            threads::pilot_worktree_check,
            threads::pilot_worktree_remove,
            threads::pilot_worktree_recreate,
            threads::pilot_thread_regenerate_title,
            threads::pilot_git_status,
            threads::pilot_git_generate,
            threads::pilot_git_commit,
            threads::pilot_git_push,
            threads::pilot_git_pull,
            threads::pilot_git_merge,
            threads::pilot_git_discard_all,
            threads::pilot_pr_create,
            threads::pilot_links,
            threads::pilot_card_link,
            agent_tools::pilot_ui_visible,
            agent_tools::pilot_agent_set_title,
            agent_tools::pilot_agent_open_file,
            agent_tools::pilot_agent_open_preview,
            agent_tools::pilot_agent_render_page,
            agent_tools::pilot_agent_list_threads,
            agent_tools::pilot_agent_read_thread,
            agent_tools::pilot_agent_read_thread_item,
            threads::pilot_attachment_media,
            threads::pilot_paths_exist,
            review::pilot_review_load,
            review::pilot_review_draft_save,
            review::pilot_review_draft_delete,
            review::pilot_review_submit,
            review::pilot_review_resolve,
            github::pilot_gh_browse,
            github::pilot_gh_clone,
            github::pilot_gh_clone_cancel,
            skills::pilot_skill_library,
            skills::pilot_skill_import,
            skills::pilot_skill_activate,
            skills::pilot_skill_deactivate,
            skills::pilot_skill_remove,
            import::pilot_import_list,
            import::pilot_import,
            import::pilot_import_cancel,
            agent_tools::pilot_agent_run_project,
            agent_tools::pilot_agent_project_status,
            agent_tools::pilot_agent_browser,
            agent_tools::pilot_agent_track_files,
            threads::pilot_history_page,
            threads::pilot_history_item,
            threads::pilot_history_around,
            threads::pilot_thread_find,
            agent_tools::pilot_agent_start_thread,
            agent_tools::pilot_agent_message_thread,
            threads::pilot_pr_refresh,
            github::pilot_gh_repo,
            github::pilot_gh_refs,
            github::pilot_gh_repos,
            hosts::pilot_gh_pulls,
            hosts::pilot_gh_issues,
            hosts::pilot_gh_merge,
            hosts::pilot_stack_plan,
            hosts::pilot_stack_update,
            hosts::pilot_gl_status,
            github::pilot_gh_link,
            threads::pilot_files_list,
            threads::pilot_file_read,
            threads::pilot_file_write,
            threads::pilot_file_save_as,
            threads::pilot_text_search,
            threads::pilot_messages_search,
            pilot_keybindings_get,
            pilot_keybindings_set,
            pilot_agent_icons,
            pilot_agent_icon_set,
            pilot_agent_icon_clear,
            threads::pilot_new_thread_setup,
            threads::pilot_thread_apply_setup,
            threads::pilot_thread_move_to_project,
            threads::pilot_restart_interrupted,
            threads::pilot_thread_set_parent,
            crew::pilot_agent_crew_dispatch,
            crew::pilot_agent_crew_ask,
            crew::pilot_agent_crew_reply,
            crew::pilot_agent_crew_report,
            crew::pilot_agent_crew_done,
            crew::pilot_agent_crew_wait,
            crew::pilot_agent_crew_gate,
            crew::pilot_agent_crew_retry,
            crew::pilot_agent_crew_stop,
            crew::pilot_crews,
            crew::pilot_crew_log,
            crew::pilot_crew_decide,
            crew::pilot_crew_retry,
            crew::pilot_crew_stop,
            schedules::pilot_schedules,
            schedules::pilot_schedule_save,
            schedules::pilot_schedule_set_enabled,
            schedules::pilot_schedule_delete,
            schedules::pilot_schedule_run_now,
            schedules::pilot_schedule_runs,
            phone::pilot_phone_status,
            phone::pilot_phone_set,
            phone::pilot_phone_set_pin,
            phone::pilot_phone_pair,
            phone::pilot_phone_pair_cancel,
            phone::pilot_phone_revoke,
            telegram::pilot_telegram_status,
            telegram::pilot_telegram_set_token,
            telegram::pilot_telegram_set,
            telegram::pilot_telegram_pair,
            telegram::pilot_telegram_pair_cancel,
            telegram::pilot_telegram_unlink,
            telegram::pilot_telegram_forget_token,
            triggers::pilot_triggers_status,
            triggers::pilot_triggers_listen,
            triggers::pilot_trigger_new_secret,
            deploy::pilot_deploy_view,
            deploy::pilot_deploy_save,
            deploy::pilot_deploy_delete,
            deploy::pilot_deploy_run,
            deploy::pilot_agent_deploy,
            guides::pilot_guide_get,
            guides::pilot_guide_write,
            progress::pilot_progress,
            progress::pilot_progress_thumbs,
            progress::pilot_progress_image,
            progress::pilot_progress_pin,
            crew::pilot_crew_resume,
            pilot_provider_update,
            pilot_gh_status,
            pilot_diagnostics,
            pilot_export_logs,
            pilot_attention_badge,
            pilot_storage_inventory,
            pilot_storage_plan,
            pilot_storage_clean,
            pilot_open_data_dir,
            usage::pilot_usage_report,
            usage::pilot_usage_limits,
            threads::pilot_ports_alive,
            threads::pilot_port_owner,
            threads::pilot_port_stop,
            threads::pilot_terminal_open,
            threads::pilot_terminals,
            threads::pilot_terminal_close,
            threads::pilot_browser_open,
            threads::pilot_browser_bounds,
            threads::pilot_browser_action,
            threads::pilot_browser_zoom,
            threads::pilot_browser_close,
            threads::pilot_browser_profiles,
            threads::pilot_browser_profile_create,
            threads::pilot_browser_profile_rename,
            threads::pilot_browser_profile_default,
            threads::pilot_browser_profile_clear,
            threads::pilot_browser_profile_delete,
            threads::pilot_browser_import_sources,
            threads::pilot_browser_pick,
            threads::pilot_browser_capture,
            threads::pilot_listeners,
            threads::pilot_thread_resume,
            threads::pilot_thread_schedule,
            threads::pilot_thread_fork,
            threads::pilot_thread_restart,
            threads::pilot_thread_tui,
            threads::pilot_thread_tui_done,
            threads::pilot_thread_life,
        ]))
        .build()
}
