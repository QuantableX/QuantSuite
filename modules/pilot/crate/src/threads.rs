//! V3 thread commands (docs/PLAN-QUANTPILOT.md §4): create, read, send,
//! answer, interrupt, update — and how a Claude Code process is started for
//! a thread. The process work itself is `runtime.rs`; the protocol is
//! `claude.rs`.

use crate::auto_model;
use crate::checkpoints::{self, FileChange};
use crate::claude::{self, ClaudeDriver, LaunchOptions, SessionRef};
use crate::codex::{self, CodexDriver, CodexOptions};
use crate::db::{Arrangement, QueueItem, QueuePayload, ThreadMeta};
use crate::context::{self, Attachment, AttachmentArg, Chip, FileHit, SkillInfo};
use crate::driver::{Answer, Catalog, ImageInput, SkillRef, TurnInput, TurnStatus};
use crate::events::{Item, ItemKind, ThreadEvent};
use crate::git::{self, BranchInfo, CleanupCheck, RepoInfo};
use crate::gitops::{self, Generated, GitStatus, Link};
use crate::files::{self, DirEntry, FileContent, PortOwner, SearchResult};
use crate::terminals::{self, DrawerTerm, Hook};
use crate::browser::{self, BrowserState, Listener};
use crate::db::TurnRow;
use crate::lifecycle;
use crate::runtime::{self, LaunchPlan};
use crate::settings::{self, Settings};
use crate::{adapters, agent_tools, browser_profiles, context_of, contexts, documents, github, lock, now, prompt, providers, shell, PilotState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager, State};

use crate::acp::{AcpDriver, AcpOptions};
use crate::pi::{PiDriver, PiOptions};

const PAGE: i64 = 100;
const TITLE_MAX: usize = 60;

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CreateThread {
    pub(crate) context_id: Option<String>,
    pub(crate) provider: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    /// Claude Code's fast mode (round 2, card 02).
    pub(crate) fast: Option<bool>,
    pub(crate) mode: Option<String>,
    pub(crate) title: Option<String>,
    /// `local` | `worktree`; absent = the setting (Local outside git).
    pub(crate) workspace_mode: Option<String>,
    pub(crate) base_branch: Option<String>,
    /// An existing worktree to work in ("New thread in this worktree").
    pub(crate) worktree_path: Option<String>,
    /// The user picked this setup in a menu: new threads start with it from
    /// now on (round 2, card 03).
    pub(crate) remember: Option<bool>,
    /// A side chat of this thread (round 2, card 10).
    pub(crate) parent_id: Option<String>,
    /// The agent account (round 3, card 02); absent or unknown = the default account.
    pub(crate) instance: Option<String>,
}

/// Whether an agent's CLI can start here (installed or set in Settings).
fn agent_available(settings: &Settings, id: &str) -> bool {
    adapters::find(settings, id).is_some_and(|a| providers::resolve(&a, settings).is_some())
}

fn agent_label(settings: &Settings, id: &str) -> String {
    adapters::find(settings, id).map(|a| a.label).unwrap_or_else(|| id.to_string())
}

/// The one defaults resolver (round 2, card 03): what a new thread in
/// `project` starts with — the project's pin, else the user's last choice,
/// else Settings.
pub(crate) fn new_setup(settings: &Settings, project: &str) -> settings::NewSetup {
    settings.new_thread_setup(project, &|id| agent_available(settings, id), &|id| agent_label(settings, id))
}

/// Keep the user's choice for the next new thread (round 2, card 03).
pub(crate) fn remember(state: &PilotState, f: impl FnOnce(&mut settings::Sticky)) {
    let mut s = lock(&state.settings);
    let before = s.sticky.clone();
    f(&mut s.sticky);
    if s.sticky != before {
        if let Err(e) = settings::write(&state.data_dir, &s) {
            eprintln!("[pilot] could not save the last setup: {e}");
        }
    }
}

#[tauri::command(async)]
pub fn pilot_thread_create(app: AppHandle, state: State<'_, PilotState>, req: CreateThread) -> Result<ThreadMeta, String> {
    create(&app, &state, req)
}

/// A new thread — the composer's, or one an agent starts (card 22).
pub(crate) fn create(app: &AppHandle, state: &PilotState, req: CreateThread) -> Result<ThreadMeta, String> {
    let settings = lock(&state.settings).clone();
    let context_id = req.context_id.unwrap_or_else(|| contexts::GENERAL_ID.into());
    let ctx = contexts::resolve(app, &context_id).ok_or_else(|| format!("unknown context '{context_id}'"))?;
    // What the request leaves open: the project's pin, else the user's last
    // choice, else Settings — one resolver for every way in (round 2, card 03).
    let setup = new_setup(&settings, &ctx.id);
    let explicit = req.provider.is_some();
    let provider = req.provider.clone().unwrap_or_else(|| setup.provider.clone());
    if !settings.is_chat_provider(&provider) {
        return Err(format!("'{provider}' cannot run a chat thread yet"));
    }
    let own = setup.agent(&provider);
    if req.remember == Some(true) {
        remember(state, |st| {
            st.provider = provider.clone();
            if let Some(m) = req.model.as_deref() {
                st.model.insert(provider.clone(), m.trim().to_string());
            }
            if let Some(e) = req.effort.as_deref() {
                st.effort.insert(provider.clone(), e.trim().to_string());
            }
        });
    }
    let stamp = now();
    let title = req.title.unwrap_or_default().trim().to_string();
    let in_repo = git::repo_info(Path::new(&ctx.path)).is_some();
    let worktree = req.worktree_path.filter(|p| Path::new(p).is_dir());
    let workspace_mode = match (&worktree, req.workspace_mode.as_deref()) {
        (Some(_), _) => "worktree".to_string(),
        (None, _) if !in_repo => "local".to_string(),
        (None, Some(m)) if matches!(m, "local" | "worktree") => m.to_string(),
        (None, _) => setup.workspace.clone(),
    };
    // A new worktree starts from the base the user chose last in this project.
    let base_branch = match req.base_branch.as_deref().map(str::trim) {
        Some(b) => b.to_string(),
        None if workspace_mode == "worktree" && worktree.is_none() => setup.base_branch.clone(),
        None => String::new(),
    };
    let wt_branch = worktree.as_deref().and_then(|p| git::repo_info(Path::new(p))).map(|r| r.branch).unwrap_or_default();
    // Fast mode only where the agent has it: Claude Code (round 2, card 02).
    let fast = req.fast.unwrap_or(false) && provider == "claude";
    let instance = req.instance.as_deref().map(str::trim).filter(|i| settings.instance(&provider, i).is_some()).unwrap_or_default().to_string();
    let meta = ThreadMeta {
        id: uuid::Uuid::new_v4().to_string(),
        provider,
        provider_session_id: None,
        title_source: if title.is_empty() { "auto".into() } else { "user".into() },
        fast,
        auto_model: false,
        notice: None,
        tags: Vec::new(),
        instance,
        parent_id: None,
        title,
        context_id: ctx.id,
        context_name: ctx.name,
        cwd: worktree.clone().unwrap_or(ctx.path),
        model: req.model.map(|m| m.trim().to_string()).unwrap_or(own.model),
        mode: req.mode.filter(|m| settings::valid_mode(m)).unwrap_or(setup.mode),
        created_at: stamp,
        updated_at: stamp,
        cost_usd: 0.0,
        input_tokens: 0,
        output_tokens: 0,
        last_error: None,
        kind: "chat".into(),
        effort: req.effort.map(|e| e.trim().to_string()).unwrap_or(own.effort),
        state: "idle".into(),
        context_tokens: None,
        context_window: None,
        last_activity_at: stamp,
        pinned: false,
        sort_key: stamp as f64,
        settled_at: None,
        snoozed_until: None,
        auto_settle: true,
        workspace_mode,
        base_branch,
        branch: wt_branch,
        worktree_path: worktree,
    };
    state.db.insert_session(&meta).map_err(|e| e.to_string())?;
    if let Some(parent) = req.parent_id.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        if state.db.get_session(parent).map_err(|e| e.to_string())?.is_none() {
            let _ = state.db.delete_session(&meta.id);
            return Err("the main thread of this side chat is gone".into());
        }
        state.db.set_parent(&meta.id, Some(parent)).map_err(|e| e.to_string())?;
    }
    let meta = state.db.get_session(&meta.id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    // The fallback is said where it happened: in the new thread's composer.
    Ok(ThreadMeta { notice: if explicit { None } else { setup.notice }, ..meta })
}

/// What a new thread in `context_id` starts with (round 2, card 03): the
/// menus show it, so they never claim another setup than the thread gets.
#[tauri::command(async)]
pub fn pilot_new_thread_setup(app: AppHandle, state: State<'_, PilotState>, context_id: Option<String>) -> Result<settings::NewSetup, String> {
    let settings = lock(&state.settings).clone();
    let id = context_id.unwrap_or_else(|| contexts::GENERAL_ID.into());
    let ctx = contexts::resolve(&app, &id).ok_or_else(|| format!("unknown context '{id}'"))?;
    Ok(new_setup(&settings, &ctx.id))
}

/// An untouched draft that New thread opens again takes the current setup —
/// the user's last choice and the project's pins — plus what the request
/// names (round 2, card 03). A thread that has started is never changed.
#[tauri::command(async)]
pub fn pilot_thread_apply_setup(state: State<'_, PilotState>, id: String, req: CreateThread) -> Result<ThreadMeta, String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    if meta.kind != "chat" || meta.provider_session_id.as_deref().is_some_and(|s| !s.trim().is_empty()) || state.runtime.active_turn(&id).is_some() || state.db.user_messages(&id).unwrap_or(0) > 0 {
        return Err("This thread has started — start a new one for another setup.".into());
    }
    let settings = lock(&state.settings).clone();
    let setup = new_setup(&settings, &meta.context_id);
    let explicit = req.provider.is_some();
    let provider = req.provider.clone().unwrap_or_else(|| setup.provider.clone());
    if !settings.is_chat_provider(&provider) {
        return Err(format!("'{provider}' cannot run a chat thread yet"));
    }
    let own = setup.agent(&provider);
    let model = req.model.as_deref().map(str::trim).map(str::to_string).unwrap_or(own.model);
    let effort = req.effort.as_deref().map(str::trim).map(str::to_string).unwrap_or(own.effort);
    let mode = req.mode.clone().filter(|m| settings::valid_mode(m)).unwrap_or(setup.mode.clone());
    let fast = req.fast.unwrap_or(false) && provider == "claude";
    let db = |r: rusqlite::Result<()>| r.map_err(|e| e.to_string());
    state.db.set_provider(&id, &provider).map_err(|e| e.to_string())?;
    db(state.db.set_model(&id, &model))?;
    db(state.db.set_effort(&id, &effort))?;
    db(state.db.set_mode(&id, &mode))?;
    db(state.db.set_fast(&id, fast))?;
    // The account (round 3, card 02): one this agent has, else the default.
    let instance = req.instance.as_deref().map(str::trim).filter(|i| settings.instance(&provider, i).is_some()).unwrap_or_default();
    db(state.db.set_instance(&id, instance))?;
    // Local or worktree, and the base, unless the draft already works in a worktree.
    if meta.worktree_path.is_none() {
        let project = context_of(&meta).path;
        if git::repo_info(Path::new(&project)).is_some() {
            let ws = req.workspace_mode.clone().filter(|w| matches!(w.as_str(), "local" | "worktree")).unwrap_or(setup.workspace.clone());
            let base = if ws == "worktree" { req.base_branch.clone().unwrap_or(setup.base_branch.clone()) } else { String::new() };
            if ws != meta.workspace_mode || base.trim() != meta.base_branch.trim() {
                let cwd = (ws == "local").then_some(project.as_str());
                db(state.db.set_workspace(&id, &ws, base.trim(), "", None, cwd))?;
            }
        }
    }
    if req.remember == Some(true) {
        remember(&state, |st| {
            st.provider = provider.clone();
            if req.model.is_some() {
                st.model.insert(provider.clone(), model.clone());
            }
            if req.effort.is_some() {
                st.effort.insert(provider.clone(), effort.clone());
            }
        });
    }
    let after = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    Ok(ThreadMeta { notice: if explicit { None } else { setup.notice }, ..after })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    thread: ThreadMeta,
    items: Vec<Item>,
    /// Live events up to this seq are already in `items`.
    seq: u64,
    /// Older items exist before the first one returned.
    has_more: bool,
    turn_id: Option<String>,
    process_alive: bool,
    queue: QueueState,
    /// Whether a message can join the running turn (the provider steers).
    can_steer: bool,
    /// Scheduled continuation, limit reset, owed history, open TUI (card 15).
    life: Life,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Life {
    resume_at: Option<i64>,
    limit_reset_at: Option<i64>,
    /// The provider the next message carries the conversation from.
    handoff_from: Option<String>,
    /// The conversation is open in the CLI's terminal UI.
    tui: bool,
    /// The provider's goal for the thread (card 16).
    goal: Option<Value>,
}

fn life_of(state: &PilotState, id: &str) -> Life {
    let (resume_at, limit_reset_at) = state.db.schedule(id).unwrap_or_default();
    let handoff_from = state
        .db
        .handoff(id)
        .ok()
        .flatten()
        .and_then(|h| serde_json::from_str::<Value>(&h).ok())
        .and_then(|v| v["from"].as_str().map(str::to_string));
    let goal = state.db.goal(id).ok().flatten().and_then(|g| serde_json::from_str(&g).ok());
    Life { resume_at, limit_reset_at, handoff_from, tui: lock(&state.tui).contains_key(id), goal }
}

/// The thread and a page of its timeline: the newest [`PAGE`] items, or
/// the page before `before_seq` when scrolling back.
#[tauri::command(async)]
pub fn pilot_thread_snapshot(
    state: State<'_, PilotState>,
    id: String,
    before_seq: Option<i64>,
    limit: Option<i64>,
) -> Result<Snapshot, String> {
    let limit = limit.unwrap_or(PAGE).clamp(1, 500);
    let (items, seq) = state.runtime.snapshot(&id, before_seq, limit + 1).map_err(|e| e.to_string())?;
    let thread = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let has_more = items.len() as i64 > limit;
    let items = if has_more { items[1..].to_vec() } else { items };
    let can_steer = thread_can_steer(&thread);
    Ok(Snapshot {
        thread,
        items,
        seq,
        has_more,
        turn_id: state.runtime.active_turn(&id),
        process_alive: state.runtime.process_alive(&id),
        queue: queue_state(&state, &id),
        can_steer,
        life: life_of(&state, &id),
    })
}

/// Whether the thread's provider takes messages mid-turn — known without a
/// running process, so the composer can offer Steer before it starts.
fn thread_can_steer(meta: &ThreadMeta) -> bool {
    use crate::driver::Driver;
    match meta.provider.as_str() {
        "claude" | "" => ClaudeDriver::new().can_steer(),
        "codex" => CodexDriver::new(CodexOptions::default()).can_steer(),
        _ => false,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageArg {
    media_type: String,
    base64: String,
}

/// Openers a title does without ("Please can you fix …" → "Fix …").
const FILLER: [&str; 18] = [
    "please", "pls", "hey", "hi", "hello", "ok", "okay", "so", "can you", "could you", "would you", "will you",
    "i want you to", "i need you to", "i'd like you to", "bitte", "kannst du", "könntest du",
];

/// The local cleanup of a first-prompt title: filler openers go, the first
/// letter is upper case.
fn tidy_title(line: &str) -> String {
    let mut rest = line.trim();
    loop {
        let lower = rest.to_lowercase();
        let Some(word) = FILLER.iter().find(|w| {
            lower.starts_with(*w) && lower.get(w.len()..).and_then(|t| t.chars().next()).is_some_and(|c| c == ' ' || c == ',' || c == '!')
        }) else {
            break;
        };
        // Lower-casing can change byte lengths; such a line keeps its opener.
        let Some(next) = rest.get(word.len()..).map(|t| t.trim_start_matches([' ', ',', '!'])) else {
            break;
        };
        if next.is_empty() {
            break;
        }
        rest = next;
    }
    let mut chars = rest.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The first line of the first prompt, tidied and cut at a word near [`TITLE_MAX`].
pub fn title_from_prompt(text: &str) -> String {
    let first = text
        .lines()
        .map(|l| l.trim_start_matches(['#', '>', '-', '*', ' ']).trim())
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let tidy = tidy_title(first);
    let line = tidy.as_str();
    if line.chars().count() <= TITLE_MAX {
        return line.to_string();
    }
    let cut: String = line.chars().take(TITLE_MAX).collect();
    let at_word = cut.rfind(' ').filter(|&i| i > TITLE_MAX / 2).map(|i| &cut[..i]).unwrap_or(&cut);
    format!("{}…", at_word.trim_end())
}

/// What decides whether a warm process can take the next turn.
fn plan_key(meta: &ThreadMeta, settings: &Settings) -> String {
    format!(
        "{}@{}|{}|{}|{}|{}|{}|{}|{}",
        meta.provider,
        meta.instance,
        effective_model(meta, settings),
        effective_effort(meta, settings),
        meta.fast,
        meta.mode,
        settings.attach_quantmcp,
        settings.include_general_vault,
        settings.launch_fingerprint(&meta.provider)
    )
}

fn effective_model(meta: &ThreadMeta, settings: &Settings) -> String {
    if !meta.model.trim().is_empty() {
        return meta.model.trim().to_string();
    }
    settings.model_in(&meta.context_id, &meta.provider).unwrap_or_default().to_string()
}

/// The base environment of an agent process plus what the settings add
/// (card 19) and the account's config home (round 3, card 02; `""` = default).
fn agent_env(settings: &Settings, provider: &str, instance: &str, base: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut env = base;
    env.extend(settings.launch_env_for(provider, instance));
    env
}

/// The user's own model ids join the CLI's list in the picker (card 19).
fn with_custom_models(mut catalog: Catalog, settings: &Settings) -> Catalog {
    if let Some(p) = settings.providers.get(&catalog.provider) {
        for id in &p.models {
            if !catalog.models.iter().any(|m| &m.id == id) {
                catalog.models.push(crate::driver::ModelInfo { id: id.clone(), display_name: id.clone(), description: "Your own model id".into(), ..Default::default() });
            }
        }
    }
    catalog
}

fn effective_effort(meta: &ThreadMeta, settings: &Settings) -> String {
    if !meta.effort.trim().is_empty() {
        meta.effort.trim().to_string()
    } else {
        settings.effort.trim().to_string()
    }
}

/// `context.txt` and, with QuantMCP attached, `mcp.json` in the thread's own folder.
fn write_thread_files(dir: &Path, system_append: &str, mcp: Option<&str>) -> Result<(PathBuf, Option<PathBuf>), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("thread folder: {e}"))?;
    let context = dir.join("context.txt");
    std::fs::write(&context, system_append).map_err(|e| format!("context.txt: {e}"))?;
    let mcp_path = match mcp {
        Some(url) => {
            let p = dir.join("mcp.json");
            let cfg = json!({ "mcpServers": { "quantsuite": { "type": "http", "url": url } } });
            qs_core::paths::write_atomic(&p, cfg.to_string().as_bytes()).map_err(|e| format!("mcp.json: {e}"))?;
            Some(p)
        }
        None => None,
    };
    Ok((context, mcp_path))
}

fn claude_plan(app: &AppHandle, state: &PilotState, meta: &ThreadMeta, settings: &Settings) -> Result<LaunchPlan, String> {
    let adapter = adapters::find(settings, "claude").ok_or("Claude Code is not a known adapter")?;
    let exe = providers::resolve(&adapter, settings)
        .ok_or("Claude Code was not found. Install it, then sign in with `claude auth login`.")?;
    let ctx = context_of(meta);
    if ctx.kind == "general" {
        std::fs::create_dir_all(&ctx.path).map_err(|e| format!("general vault: {e}"))?;
    }
    let general = contexts::general_vault(app);
    let mcp = settings.attach_quantmcp.then(|| agent_tools::thread_mcp_url(state, &meta.id));
    let system = prompt::system_append(&ctx, &general, mcp.as_deref(), true);
    let (context_file, mcp_file) = write_thread_files(&shell::session_dir(&state.data_dir, &meta.id), &system, mcp.as_deref())?;
    let rewind = pending_rewind(state, &meta.id);
    let portable = state.db.handoff(&meta.id).map_err(|e| e.to_string())?.is_some();
    let session = match meta.provider_session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => SessionRef::Resume(id.to_string()),
        // Returning to Claude must not reuse the thread ID: its original
        // Claude session still exists. Once bound, retries resume the new ID.
        None if rewind.is_some() || portable => SessionRef::New(uuid::Uuid::new_v4().to_string()),
        None => SessionRef::New(meta.id.clone()),
    };
    let resume_at = rewind.and_then(|r| r.get("at").and_then(Value::as_str).map(str::to_string));
    let add_dirs = if ctx.kind != "general" && settings.include_general_vault {
        vec![general.to_string_lossy().into_owned()]
    } else {
        Vec::new()
    };
    let mut args = exe.prefix.clone();
    args.extend(claude::launch_args(&LaunchOptions {
        session,
        model: effective_model(meta, settings),
        effort: effective_effort(meta, settings),
        fast: meta.fast,
        mode: meta.mode.clone(),
        mcp_config: mcp_file,
        append_prompt_file: Some(context_file),
        add_dirs,
        resume_at,
    }));
    args.extend(settings.extra_args("claude"));
    Ok(LaunchPlan {
        key: plan_key(meta, settings),
        program: exe.program,
        args,
        cwd: meta.cwd.clone(),
        env: agent_env(
            settings,
            "claude",
            &meta.instance,
            vec![
                ("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned()),
                ("QS_PILOT_THREAD".into(), meta.id.clone()),
                // Headless Claude Code 2.1.x has its task tools (TaskCreate,
                // TaskUpdate) only with this set — verified live 2026-10-30 (card 16).
                ("CLAUDE_CODE_ENABLE_TODO_TOOLS".into(), "1".into()),
            ],
        ),
        driver: Box::new(ClaudeDriver::new()),
    })
}

/// Codex runs `codex app-server`; the thread starts (or resumes) inside the
/// protocol, with the suite's context as developer instructions and
/// QuantMCP as a per-run config override.
fn codex_plan(app: &AppHandle, state: &PilotState, meta: &ThreadMeta, settings: &Settings) -> Result<LaunchPlan, String> {
    let adapter = adapters::find(settings, "codex").ok_or("Codex is not a known adapter")?;
    let exe = providers::resolve(&adapter, settings).ok_or("Codex was not found. Install it, then sign in with `codex login`.")?;
    let ctx = context_of(meta);
    if ctx.kind == "general" {
        std::fs::create_dir_all(&ctx.path).map_err(|e| format!("general vault: {e}"))?;
    }
    let general = contexts::general_vault(app);
    let mcp = settings.attach_quantmcp.then(|| agent_tools::thread_mcp_url(state, &meta.id));
    let instructions = prompt::system_append(&ctx, &general, mcp.as_deref(), true);
    let writable_roots = if ctx.kind != "general" && settings.include_general_vault {
        vec![general.to_string_lossy().into_owned()]
    } else {
        Vec::new()
    };
    let mut args = exe.prefix.clone();
    // Global options (`-c key=value`) go before the subcommand.
    args.extend(settings.extra_args("codex"));
    args.extend(codex::launch_args());
    let driver = CodexDriver::new(CodexOptions {
        cwd: meta.cwd.clone(),
        resume: meta.provider_session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        model: effective_model(meta, settings),
        effort: effective_effort(meta, settings),
        mode: meta.mode.clone(),
        instructions,
        mcp_url: mcp,
        writable_roots,
        revert_before: pending_rewind(state, &meta.id).and_then(|r| r.get("before").and_then(Value::as_str).map(str::to_string)),
        fork: pending_rewind(state, &meta.id)
            .and_then(|r| r.get("fork").and_then(Value::as_str).map(|src| (src.to_string(), r.get("last").and_then(Value::as_str).map(str::to_string)))),
    });
    Ok(LaunchPlan {
        key: plan_key(meta, settings),
        program: exe.program,
        args,
        cwd: meta.cwd.clone(),
        env: agent_env(
            settings,
            "codex",
            &meta.instance,
            vec![
                ("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned()),
                ("QS_PILOT_THREAD".into(), meta.id.clone()),
            ],
        ),
        driver: Box::new(driver),
    })
}

/// An agent id as the runtime keeps it (`&'static str`): the built-ins are
/// literals, a user's own agent is interned once.
fn static_id(id: &str) -> &'static str {
    static IDS: std::sync::OnceLock<std::sync::Mutex<Vec<&'static str>>> = std::sync::OnceLock::new();
    let mut ids = lock(IDS.get_or_init(Default::default));
    if let Some(known) = ids.iter().find(|k| **k == id) {
        return known;
    }
    let leaked: &'static str = Box::leak(id.to_string().into_boxed_str());
    ids.push(leaked);
    leaked
}

/// Gemini CLI, OpenCode, Copilot and the user's own agents over the Agent
/// Client Protocol (card 20). QuantMCP goes in as an HTTP server under a
/// name of this thread's own, so threads in one folder never share it.
fn acp_plan(app: &AppHandle, state: &PilotState, meta: &ThreadMeta, settings: &Settings) -> Result<LaunchPlan, String> {
    let adapter = adapters::find(settings, &meta.provider).ok_or_else(|| format!("unknown agent '{}'", meta.provider))?;
    let exe = providers::resolve(&adapter, settings).ok_or_else(|| format!("{} was not found. Install it, or set its path in Settings → Providers.", adapter.label))?;
    let ctx = context_of(meta);
    if ctx.kind == "general" {
        std::fs::create_dir_all(&ctx.path).map_err(|e| format!("general vault: {e}"))?;
    }
    let general = contexts::general_vault(app);
    let mcp = settings.attach_quantmcp.then(|| agent_tools::thread_mcp_url(state, &meta.id));
    let instructions = prompt::system_append(&ctx, &general, mcp.as_deref(), true);
    let mut args = exe.prefix.clone();
    args.extend(adapter.acp_args());
    args.extend(settings.extra_args(&meta.provider));
    let short: String = meta.id.chars().take(8).collect();
    let driver = AcpDriver::new(AcpOptions {
        provider: static_id(&meta.provider),
        label: adapter.label.clone(),
        cwd: meta.cwd.clone(),
        resume: meta.provider_session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        mode: meta.mode.clone(),
        model: effective_model(meta, settings),
        mcp: mcp.map(|url| (format!("quantsuite-{short}"), url)),
        instructions: Some(instructions),
    });
    Ok(LaunchPlan {
        key: plan_key(meta, settings),
        program: exe.program,
        args,
        cwd: meta.cwd.clone(),
        env: agent_env(
            settings,
            &meta.provider,
            &meta.instance,
            vec![
                ("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned()),
                ("QS_PILOT_THREAD".into(), meta.id.clone()),
            ],
        ),
        driver: Box::new(driver),
    })
}

/// pi and omp in RPC mode (card 20), with QuantPilot's mode extension and
/// the suite's context appended to their system prompt.
fn pi_plan(app: &AppHandle, state: &PilotState, meta: &ThreadMeta, settings: &Settings) -> Result<LaunchPlan, String> {
    let adapter = adapters::find(settings, &meta.provider).ok_or_else(|| format!("unknown agent '{}'", meta.provider))?;
    if !crate::pi::supports(&meta.mode) {
        return Err(format!("{} has no automatic reviewer — choose another permission mode.", adapter.label));
    }
    let exe = providers::resolve(&adapter, settings).ok_or_else(|| format!("{} was not found. Install it, or set its path in Settings → Providers.", adapter.label))?;
    let ctx = context_of(meta);
    if ctx.kind == "general" {
        std::fs::create_dir_all(&ctx.path).map_err(|e| format!("general vault: {e}"))?;
    }
    let general = contexts::general_vault(app);
    let system = prompt::system_append(&ctx, &general, None, false);
    let dir = shell::session_dir(&state.data_dir, &meta.id);
    let (context_file, _) = write_thread_files(&dir, &system, None)?;
    let extension = dir.join("qp-modes.ts");
    std::fs::write(&extension, crate::pi::MODES_EXTENSION).map_err(|e| format!("qp-modes.ts: {e}"))?;
    let mut args = exe.prefix.clone();
    let session = meta.provider_session_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    args.extend(crate::pi::launch_args(&extension.to_string_lossy(), session, &effective_model(meta, settings)));
    args.extend(["--append-system-prompt".to_string(), context_file.to_string_lossy().into_owned()]);
    args.extend(settings.extra_args(&meta.provider));
    Ok(LaunchPlan {
        key: plan_key(meta, settings),
        program: exe.program,
        args,
        cwd: meta.cwd.clone(),
        env: agent_env(
            settings,
            &meta.provider,
            &meta.instance,
            vec![
                ("PATH".into(), qs_core::system_path::current().to_string_lossy().into_owned()),
                ("QS_PILOT_THREAD".into(), meta.id.clone()),
                ("QP_PILOT_MODE".into(), meta.mode.clone()),
            ],
        ),
        driver: Box::new(PiDriver::new(PiOptions { provider: static_id(&meta.provider), label: adapter.label.clone(), mode: meta.mode.clone(), model: effective_model(meta, settings) })),
    })
}

/// The message as the provider gets it (chips and documents expanded,
/// images read from their saved copies) and what the timeline keeps: the
/// typed text with its chips, the attachments with thumbnails.
fn prepare(provider: &str, text: String, images: Vec<ImageInput>, chips: Vec<Chip>, attachments: Vec<AttachmentArg>) -> Result<(TurnInput, Value), String> {
    if attachments.len() > context::MAX_ATTACHMENTS {
        return Err(format!("a message can carry up to {} attachments", context::MAX_ATTACHMENTS));
    }
    let mut images = images;
    let mut shown = Vec::new();
    for a in &attachments {
        if !matches!(a.kind.as_str(), "image" | "file" | "folder") {
            return Err(format!("unsupported attachment kind '{}'", a.kind));
        }
        let metadata = std::fs::metadata(&a.path).map_err(|e| format!("{} is unavailable: {e}. Reattach it or remove it before retrying.", a.name))?;
        if (a.kind == "folder") != metadata.is_dir() {
            return Err(format!("{} is no longer the expected file or folder", a.name));
        }
        if a.kind == "image" {
            if metadata.len() > context::IMAGE_MAX_BYTES as u64 { return Err(format!("{} exceeds the image size limit", a.name)); }
            let bytes = std::fs::read(&a.path).map_err(|e| format!("{} could not be read: {e}", a.name))?;
            images.push(ImageInput { media_type: "image/png".into(), base64: context::b64(&bytes), path: Some(a.path.clone()) });
        }
        let thumb = a.thumb.clone().filter(|t| t.len() < 96 * 1024);
        shown.push(json!({ "kind": a.kind, "name": a.name, "path": a.path, "thumb": thumb, "mediaType": (a.kind == "image").then_some("image/png") }));
    }
    for c in &chips {
        let content: String = c.content.chars().take(4000).collect();
        shown.push(json!({ "kind": "chip", "chipKind": c.kind, "label": c.label, "content": content, "path": c.path, "comment": c.comment }));
    }
    let files: Vec<Attachment> = attachments.iter().map(|a| Attachment { kind: a.kind.clone(), name: a.name.clone(), path: a.path.clone() }).collect();
    let read = |p: &str| std::fs::read(p).ok();
    let tree = |p: &str| context::folder_tree(Path::new(p));
    // PDF and Office documents (parity 16): their text, from the cache the
    // composer filled, or read now with the same limits — queued or not.
    let doc = |name: &str, p: &str| documents::kind_of(name).map(|_| documents::message_block(name, p, &documents::extract(Path::new(p), name)));
    let composed = context::compose(&text, &chips, &files, provider, &read, &tree, &doc);
    let skills: Vec<SkillRef> = chips
        .iter()
        .filter(|c| c.kind == "skill")
        .filter_map(|c| c.path.clone().map(|path| SkillRef { name: c.content.clone(), path }))
        .collect();
    // A skill deactivated between picking and sending (parity 09).
    if let Some(gone) = skills.iter().find(|s| !Path::new(&s.path).exists()) {
        return Err(format!("The skill \"{}\" is no longer installed — remove its chip and send again.", gone.name));
    }
    let display = (composed != text).then_some(text);
    if composed.trim().is_empty() && images.is_empty() {
        return Err("nothing to send".into());
    }
    Ok((TurnInput { text: composed, images, display, skills, ..Default::default() }, Value::Array(shown)))
}

#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
pub fn pilot_thread_send(
    app: AppHandle,
    state: State<'_, PilotState>,
    id: String,
    text: String,
    images: Option<Vec<ImageArg>>,
    chips: Option<Vec<Chip>>,
    attachments: Option<Vec<AttachmentArg>>,
) -> Result<String, String> {
    let images: Vec<ImageInput> = images
        .unwrap_or_default()
        .into_iter()
        .map(|i| ImageInput { media_type: i.media_type, base64: i.base64, path: None })
        .collect();
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let (input, shown) = prepare(&meta.provider, text, images, chips.unwrap_or_default(), attachments.unwrap_or_default())?;
    // A new message resumes a held queue: it runs after this turn.
    if state.db.queue_held(&id).unwrap_or(false) {
        let _ = state.db.set_queue_held(&id, false);
        emit_queue(&state, &id);
    }
    start_input(&app, &state, &id, input, shown)
}

/// Start a turn on a thread with plain text — a dequeued follow-up, an answer.
pub(crate) fn start_turn(app: &AppHandle, state: &PilotState, id: &str, text: String, images: Vec<ImageInput>) -> Result<String, String> {
    start_input(app, state, id, TurnInput { text, images, ..Default::default() }, json!([]))
}

/// Start a turn on a thread — the composer's send, a dequeued follow-up.
fn start_input(app: &AppHandle, state: &PilotState, id: &str, input: TurnInput, shown: Value) -> Result<String, String> {
    if input.text.trim().is_empty() && input.images.is_empty() {
        return Err("nothing to send".into());
    }
    let mut meta = state.db.get_session(id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let id = id.to_string();
    if meta.kind != "chat" {
        // A V2 terminal row continues as a chat when its CLI can.
        let provider = if meta.provider.is_empty() { "claude".to_string() } else { meta.provider.clone() };
        if !lock(&state.settings).is_chat_provider(&provider) {
            return Err(format!("this {provider} session can only continue in its terminal for now"));
        }
        state.db.make_chat(&id, &provider).map_err(|e| e.to_string())?;
        meta.kind = "chat".into();
        meta.provider = provider;
    }
    if meta.workspace_mode == "worktree" {
        let fresh = meta.worktree_path.is_none();
        ensure_worktree(state, &mut meta, input.display.as_deref().unwrap_or(&input.text))?;
        if fresh && meta.worktree_path.is_some() {
            // The project's "run on worktree create" actions (card 13).
            let settings = lock(&state.settings).clone();
            let shell = shell::resolve(&settings.shell);
            state.drawer.run_hook(app, &settings, &shell, &meta, Hook::WorktreeCreate);
        }
    }
    if meta.title.trim().is_empty() {
        let typed = input.display.as_deref().unwrap_or(&input.text).replace([context::CHIP_OPEN, context::CHIP_CLOSE], "");
        let title = title_from_prompt(&typed);
        if !title.is_empty() && state.db.set_title_from(&id, &title, "auto").unwrap_or(false) {
            state.runtime.emit(&id, ThreadEvent::Title { title });
        }
    }
    // Card 15: the terminal UI owns the session while it is open; a message
    // replaces a scheduled continuation; a provider new to the conversation
    // gets it (bounded) with this message.
    tui_check(app, state, &id)?;
    if state.db.schedule(&id).map(|s| s.0.is_some()).unwrap_or(false) {
        let _ = state.db.set_resume_at(&id, None);
    }
    let mut input = input;
    // `#123` in what the user typed goes along as a GitHub context block, resolved once (card 23).
    if let Some(block) = github::context_for(Path::new(&meta.cwd), input.display.as_deref().unwrap_or(&input.text)) {
        if input.display.is_none() {
            input.display = Some(input.text.clone());
        }
        input.text = format!("{}\n\n{block}", input.text.trim_end());
    }
    let mut transfer = None;
    if let Some(raw) = state.db.handoff(&id).map_err(|e| e.to_string())? {
        let owed: Value = serde_json::from_str(&raw).map_err(|e| format!("Cannot read the owed handoff: {e}"))?;
        let from = owed["from"].as_str().ok_or("Saved handoff has no source provider")?;
        // A new destination has no reliable capacity telemetry yet. Default
        // aliases may route to another model, so never borrow their old usage.
        let trusted = !meta.model.is_empty() && meta.model != "default"
            && meta.provider_session_id.as_deref().is_some_and(|s| !s.is_empty());
        let budget = lifecycle::history_budget(&input.text, input.images.len(),
            trusted.then_some(meta.context_window).flatten(), trusted.then_some(meta.context_tokens).flatten());
        let (items, total) = state.db.handoff_items(&id)?;
        let history = lifecycle::pack_history(&id, &items, total, budget)?;
        if input.display.is_none() { input.display = Some(input.text.clone()); }
        input.text = lifecycle::handoff_prompt(&history, from, &input.text);
        transfer = Some(history);
    }
    let settings = lock(&state.settings).clone();
    // Round 4, card 5: Auto picks the model for this message.
    let auto_notice = if meta.auto_model && state.runtime.active_turn(&id).is_none() {
        let count = shown.as_array().map_or(0, Vec::len).max(input.images.len());
        auto_pick(app, state, &mut meta, &settings, &input, count)
    } else {
        None
    };
    let key = plan_key(&meta, &settings);
    // Images sent without a saved copy (pasted base64) still show up as images.
    let attachments = if shown.as_array().is_some_and(|a| !a.is_empty()) {
        shown
    } else {
        json!(input.images.iter().map(|i| json!({ "kind": "image", "mediaType": i.media_type })).collect::<Vec<_>>())
    };
    // The checkout before the turn: what its changes and a revert compare to (card 11).
    let root = checkpoints::repo_root(Path::new(&meta.cwd));
    let before = root.as_ref().and_then(|r| checkpoints::snapshot(r).ok());
    let rewinding = pending_rewind(state, &id).is_some();
    let provider = meta.provider.clone();
    let started = state.runtime.send(
        &id,
        input,
        attachments,
        || match adapters::find(&settings, &provider).and_then(|a| a.protocol()) {
            Some(adapters::Protocol::Codex) => codex_plan(app, state, &meta, &settings),
            Some(adapters::Protocol::Acp) => acp_plan(app, state, &meta, &settings),
            Some(adapters::Protocol::PiRpc) => pi_plan(app, state, &meta, &settings),
            _ => claude_plan(app, state, &meta, &settings),
        },
        &key,
    )?;
    if let Some(text) = auto_notice {
        state.runtime.append_item(&id, &started, ItemKind::Notice, json!({ "text": text, "marker": "setup" }));
    }
    if let Some(history) = transfer {
        state.runtime.append_item(&id, &started, ItemKind::Notice, json!({ "text": format!(
            "Handoff sent: {} items included, {} shortened, {} omitted; {} saved attachment references. Full saved text is retrievable through history tools. Binary media and native tool state stay in the source.{}",
            history.included, history.shortened, history.omitted, history.attachments,
            if history.fallback { " Used a conservative context budget because destination capacity is unknown." } else { "" }
        ) }));
    }
    // What the turn writes is captured file by file (parity 01): inside Git
    // against the checkpoint, outside it through the agent's track_files.
    let track_root = root.clone().unwrap_or_else(|| PathBuf::from(&meta.cwd));
    crate::tracking::start_turn(&id, &started, &track_root, before.clone());
    if let (Some(root), Some(before)) = (root, before) {
        let root_s = root.to_string_lossy().into_owned();
        if checkpoints::keep(&root, &id, &started, "before", &before).is_ok() {
            let _ = state.db.set_checkpoint(&started, &id, &root_s, &before);
        }
    }
    if rewinding {
        let _ = state.db.set_rewind(&id, None);
    }
    Ok(started)
}

/// Auto's pick for one message: the rules choose a tier, the settings say which
/// model that means, and the thread goes onto it. Returns what the thread says
/// about it. Only the model changes, never the account.
fn auto_pick(app: &AppHandle, state: &PilotState, meta: &mut ThreadMeta, settings: &Settings, input: &TurnInput, attachments: usize) -> Option<String> {
    let prefs = settings.providers.get(&meta.provider).map(|p| &p.auto_tiers);
    let tiers = auto_model::tiers_for(&meta.provider, prefs)?;
    let decision = if input.keep_model {
        auto_model::Decision::Keep("a follow-up, same model".into())
    } else {
        auto_model::decide(&auto_model::Facts {
            text: input.display.as_deref().unwrap_or(&input.text),
            attachments,
            mode: &meta.mode,
            user_messages: state.db.user_messages(&meta.id).unwrap_or(0),
            context_tokens: meta.context_tokens.unwrap_or(0),
        })
    };
    if decision == auto_model::Decision::Skip {
        return None;
    }
    // The list as last seen; the CLI is only asked when none was seen yet.
    let catalog = state
        .runtime
        .last_catalog(&meta.provider)
        .map(|c| with_custom_models(c, settings))
        .or_else(|| pilot_provider_catalog(app.clone(), app.state::<PilotState>(), meta.provider.clone(), None).ok());
    let models = catalog.as_ref().map_or(&[][..], |c| c.models.as_slice());
    let choice = auto_model::choose(&decision, &tiers, models, &meta.model)?;
    if choice.model != meta.model.trim() {
        let started_with = plan_key(meta, settings);
        state.db.set_model(&meta.id, &choice.model).ok()?;
        meta.model = choice.model.clone();
        // A live process takes the model when nothing else differs (effort
        // cannot switch live); otherwise the send below starts a fresh one.
        if state.runtime.warm_key(&meta.id).as_deref() == Some(started_with.as_str()) {
            state.runtime.reconfigure(&meta.id, &plan_key(meta, settings), None, Some(&effective_model(meta, settings)));
        }
        state.runtime.emit(&meta.id, ThreadEvent::Model { model: choice.model });
    }
    Some(choice.notice)
}

/// The rewind the next launch applies (`{"provider", "at" | "before"}`).
fn pending_rewind(state: &PilotState, id: &str) -> Option<Value> {
    state.db.rewind(id).ok().flatten().and_then(|r| serde_json::from_str(&r).ok())
}

/// After a turn: keep what the turn's own writes changed (parity 01:
/// tracked captures and reported edits, each frozen when it was written),
/// with a "changes" item under the answer. The after-checkpoint is still
/// taken inside Git — reverting and rewinding restore from it.
/// Saves the turn's changes; true when it changed files.
fn record_changes(state: &PilotState, thread_id: &str) -> bool {
    let Some(turn) = state.db.turn_refs(thread_id).ok().and_then(|t| t.last().map(|x| x.0.clone())) else {
        return false;
    };
    if let Ok(Some((root, _, None))) = state.db.checkpoint(&turn) {
        let root = PathBuf::from(root);
        if let Ok(after) = checkpoints::snapshot(&root) {
            if checkpoints::keep(&root, thread_id, &turn, "after", &after).is_ok() {
                let _ = state.db.finish_checkpoint(&turn, &after);
            }
        }
    }
    let Some(finished) = crate::tracking::finish(&turn) else {
        return false;
    };
    if finished.files.is_empty() && finished.notes.is_empty() {
        return false;
    }
    let _ = state.db.save_captured(&turn, thread_id, &finished.files);
    let changed: Vec<FileChange> = finished.files.iter().map(|f| f.change.clone()).collect();
    let added: i64 = changed.iter().map(|c| c.added).sum();
    let removed: i64 = changed.iter().map(|c| c.removed).sum();
    // Never "no files changed" when a capture was incomplete: the item says so.
    state.runtime.append_item(
        thread_id,
        &turn,
        ItemKind::Changes,
        json!({ "files": changed, "added": added, "removed": removed, "partial": finished.partial(), "notes": finished.notes }),
    );
    !changed.is_empty()
}

// ── Follow-ups: queue and steer (card 4) ──

/// Native UI reads use the same bounded storage API as authenticated agent reads.
#[tauri::command(async)]
pub fn pilot_history_page(state: State<'_, PilotState>, thread_id: String, request: crate::db::HistoryRequest) -> Result<crate::db::HistoryPage, String> {
    state.db.history_page(&thread_id, request)
}

#[tauri::command(async)]
pub fn pilot_history_item(state: State<'_, PilotState>, thread_id: String, item_id: String, cursor: Option<String>, limit: Option<i64>) -> Result<crate::db::HistoryChunk, String> {
    state.db.history_chunk(&thread_id, &item_id, cursor.as_deref(), limit)
}

/// Find in one thread (parity 15): matching items with counts, however old.
#[tauri::command(async)]
pub fn pilot_thread_find(state: State<'_, PilotState>, thread_id: String, query: String) -> Result<crate::db::FindResult, String> {
    state.db.find_in_thread(&thread_id, &query)
}

#[tauri::command(async)]
pub fn pilot_history_around(state: State<'_, PilotState>, thread_id: String, item_id: String) -> Result<Vec<crate::events::Item>, String> {
    state.db.history_around(&thread_id, &item_id)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueState {
    items: Vec<QueueItem>,
    held: bool,
}

fn queue_state(state: &PilotState, thread_id: &str) -> QueueState {
    QueueState {
        items: state.db.queue(thread_id).unwrap_or_default(),
        held: state.db.queue_held(thread_id).unwrap_or(false),
    }
}

pub(crate) fn emit_queue(state: &PilotState, thread_id: &str) {
    let q = queue_state(state, thread_id);
    state.runtime.emit(thread_id, ThreadEvent::Queue { items: q.items, held: q.held });
}

/// After every turn: a completed one hands the thread its next follow-up;
/// a stopped, failed or limited one holds the queue until Resume.
pub fn after_turn(app: &AppHandle, thread_id: &str, status: TurnStatus) {
    let Some(state) = app.try_state::<PilotState>() else {
        return;
    };
    let changed = record_changes(&state, thread_id);
    if status == TurnStatus::Completed && changed {
        start_checks(app, thread_id);
    } else if status == TurnStatus::Completed {
        // A repair turn that changed nothing ends the repair: the next
        // failing check may queue one again.
        lock(&state.repairs).remove(thread_id);
    }
    link_agent_prs(&state, thread_id);
    after_turn_life(&state, thread_id, status);
    let _ = state.db.queue_settle(thread_id);
    emit_queue(&state, thread_id);
    // A crew worker that stopped without reporting wakes its orchestrator (round 2, card 07).
    crate::crew::after_turn(app, &state, thread_id, status);
    let queue = state.db.queue(thread_id).unwrap_or_default();
    if queue.is_empty() {
        return;
    }
    if status != TurnStatus::Completed {
        let _ = state.db.set_queue_held(thread_id, true);
        emit_queue(&state, thread_id);
        return;
    }
    if state.db.queue_held(thread_id).unwrap_or(false) || state.runtime.active_turn(thread_id).is_some() {
        return;
    }
    let _ = send_next(app, &state, thread_id);
}

// ── Turn-end project checks (round 2, card 12) ──

const CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);
const CHECK_OUTPUT_LINES: usize = 60;

/// The last lines of a check's output, for the notice and the repair.
pub(crate) fn check_tail(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let from = lines.len().saturating_sub(CHECK_OUTPUT_LINES);
    let tail = lines[from..].join("\n");
    let tail: String = tail.chars().rev().take(6000).collect::<Vec<_>>().into_iter().rev().collect();
    tail.trim().to_string()
}

/// The one repair a failed check queues.
pub(crate) fn repair_message(name: &str, command: &str, output: &str) -> String {
    format!(
        "The project check \"{name}\" (`{command}`) failed after your last turn:\n\n```\n{}\n```\n\nFix the cause. QuantPilot runs the check again after this turn and queues no further repair.",
        check_tail(output)
    )
}

/// What to do after the checks of a turn: `None` when they passed.
pub(crate) fn check_outcome(failed: &[(String, String, String)], was_repair: bool) -> (String, Option<String>) {
    match failed.first() {
        None => ("Project checks passed.".to_string(), None),
        Some((name, command, output)) if !was_repair => (
            format!("Project check \"{name}\" failed — one repair is queued."),
            Some(repair_message(name, command, output)),
        ),
        Some((name, _, _)) => (format!("Project check \"{name}\" still fails after the repair — no further repair is queued."), None),
    }
}

fn run_check(shell: &str, cwd: &str, command: &str) -> (bool, String) {
    let kind = shell::kind_of(shell);
    let mut cmd = std::process::Command::new(shell);
    match kind {
        shell::ShellKind::PowerShell => {
            cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", command]);
        }
        shell::ShellKind::Cmd => {
            cmd.args(["/D", "/C", command]);
        }
        _ => {
            cmd.args(["-lc", command]);
        }
    }
    cmd.current_dir(cwd);
    cmd.env("PATH", qs_core::system_path::current());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    match providers::run_capture(cmd, CHECK_TIMEOUT) {
        Ok((ok, out)) => (ok, out),
        Err(e) => (false, e),
    }
}

/// Runs the project's after-turn checks in the background; a failure
/// queues one repair (never a second in a row) and every run leaves a
/// notice in the thread.
fn start_checks(app: &AppHandle, thread_id: &str) {
    let Some(state) = app.try_state::<PilotState>() else { return };
    let Ok(Some(meta)) = state.db.get_session(thread_id) else { return };
    let settings = lock(&state.settings).clone();
    let checks: Vec<(String, String)> = terminals::actions_of(&settings, &meta.context_id)
        .iter()
        .filter(|a| a.check_after_turn && !a.command.trim().is_empty())
        .map(|a| (a.name.clone(), a.command.clone()))
        .collect();
    if checks.is_empty() || !Path::new(&meta.cwd).is_dir() {
        return;
    }
    let shell = shell::resolve(&settings.shell);
    let (app, id) = (app.clone(), thread_id.to_string());
    std::thread::spawn(move || {
        let Some(state) = app.try_state::<PilotState>() else { return };
        let turn = last_turn(&state, &id);
        state.runtime.append_item(&id, &turn, ItemKind::Notice, json!({ "text": format!("Running project checks: {}…", checks.iter().map(|c| c.0.as_str()).collect::<Vec<_>>().join(", ")), "marker": "checks" }));
        let mut failed = Vec::new();
        for (name, command) in &checks {
            let (ok, out) = run_check(&shell, &meta.cwd, command);
            if !ok {
                failed.push((name.clone(), command.clone(), out));
                break;
            }
        }
        let was_repair = lock(&state.repairs).remove(&id);
        let (text, repair) = check_outcome(&failed, was_repair);
        let detail = failed.first().map(|f| check_tail(&f.2)).unwrap_or_default();
        state.runtime.append_item(&id, &turn, ItemKind::Notice, json!({ "text": text, "detail": detail, "marker": "checks" }));
        if let Some(message) = repair {
            lock(&state.repairs).insert(id.clone());
            if let Err(e) = enqueue(&app, &state, &id, QueuePayload::text(&message)) {
                lock(&state.repairs).remove(&id);
                state.runtime.append_item(&id, &turn, ItemKind::Notice, json!({ "text": format!("The repair could not be queued: {e}") }));
            }
        }
    });
}

fn validate_payload(payload: &QueuePayload) -> Result<(), String> {
    if payload.version != 1 { return Err("This queued payload needs a newer QuantSuite version.".into()); }
    if payload.text.trim().is_empty() && payload.chips.is_empty() && payload.attachments.is_empty() {
        return Err("A queued message needs text or an attachment.".into());
    }
    if payload.attachments.len() > context::MAX_ATTACHMENTS {
        return Err(format!("a message can carry up to {} attachments", context::MAX_ATTACHMENTS));
    }
    if payload.attachments.iter().any(|a| !matches!(a.kind.as_str(), "image" | "file" | "folder") || a.path.trim().is_empty()) {
        return Err("An attachment has no saved path or an unsupported kind. Save it again before queueing.".into());
    }
    if payload.attachments.iter().any(|a| a.thumb.as_ref().is_some_and(|t| t.len() > 96 * 1024)) {
        return Err("An attachment thumbnail is too large. Reattach it before queueing.".into());
    }
    if serde_json::to_vec(payload).map_err(|e| e.to_string())?.len() > runtime::MAX_FRAME {
        return Err("This queued draft is too large. Save large text as an attachment.".into());
    }
    Ok(())
}

fn send_queued(app: &AppHandle, state: &PilotState, item: QueueItem, steer: bool) -> Result<(), String> {
    let result = (|| {
        validate_payload(&item.payload)?;
        let meta = state.db.get_session(&item.thread_id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
        let (mut input, shown) = prepare(&meta.provider, item.payload.text.clone(), Vec::new(), item.payload.chips.clone(), item.payload.attachments.clone())?;
        input.queue_id = Some(item.id.clone());
        if steer && state.runtime.active_turn(&item.thread_id).is_some() {
            return match state.runtime.steer_prepared(&item.thread_id, input.clone(), shown.clone()) {
                Err(e) if e == "nothing is running in this thread" || e == "The turn ended before steering; the message stays queued." =>
                    start_input(app, state, &item.thread_id, input, shown).map(|_| ()),
                result => result,
            };
        }
        start_input(app, state, &item.thread_id, input, shown).map(|_| ())
    })();
    match &result {
        Ok(()) => { state.db.queue_settle(&item.thread_id).map_err(|e| e.to_string())?; }
        Err(error) => { state.db.queue_fail(&item.id, error).map_err(|e| e.to_string())?; }
    }
    emit_queue(state, &item.thread_id);
    result
}

pub(crate) fn send_next(app: &AppHandle, state: &PilotState, thread_id: &str) -> Result<(), String> {
    // A provider can finish immediately. Recheck after acknowledgement instead
    // of depending on which side of that completion the enqueue callback saw.
    loop {
        if state.runtime.active_turn(thread_id).is_some() || state.db.queue_held(thread_id).map_err(|e| e.to_string())? { return Ok(()); }
        let Some(first) = state.db.queue(thread_id).map_err(|e| e.to_string())?.into_iter().next() else { return Ok(()); };
        if first.state == "uncertain" {
            state.db.set_queue_held(thread_id, true).map_err(|e| e.to_string())?;
            emit_queue(state, thread_id);
            return Err(first.error.unwrap_or_else(|| "Check the interrupted delivery, then use Send now to retry or remove it.".into()));
        }
        let Some(item) = state.db.queue_claim(&first.id, false).map_err(|e| e.to_string())? else { return Ok(()); };
        emit_queue(state, thread_id);
        send_queued(app, state, item, false)?;
    }
}

#[tauri::command(async)]
pub fn pilot_queue_list(state: State<'_, PilotState>, id: String) -> QueueState {
    queue_state(&state, &id)
}

/// Persist before attempting a send. Turn completion racing enqueue therefore
/// cannot drop the payload or bypass the same delivery claim as Send now.
#[tauri::command(async)]
pub fn pilot_queue_add(
    app: AppHandle,
    state: State<'_, PilotState>,
    id: String,
    text: String,
    chips: Option<Vec<Chip>>,
    attachments: Option<Vec<AttachmentArg>>,
) -> Result<QueueState, String> {
    let payload = QueuePayload { version:1,text,chips:chips.unwrap_or_default(),attachments:attachments.unwrap_or_default() };
    enqueue(&app, &state, &id, payload)
}

pub(crate) fn enqueue(app: &AppHandle, state: &PilotState, id: &str, payload: QueuePayload) -> Result<QueueState, String> {
    if state.db.get_session(id).map_err(|e| e.to_string())?.is_none() { return Err("unknown thread".into()); }
    validate_payload(&payload)?;
    state.db.queue_add_payload(id, &payload).map_err(|e| e.to_string())?;
    emit_queue(state, id);
    // A failed prepare/start is now a saved queue error, not a lost draft.
    let _ = send_next(app, state, id);
    Ok(queue_state(state, id))
}

#[tauri::command(async)]
pub fn pilot_queue_update(state: State<'_, PilotState>, item_id: String, text: String, chips: Option<Vec<Chip>>, attachments: Option<Vec<AttachmentArg>>, revision: Option<i64>) -> Result<(), String> {
    let item = state.db.queue_item(&item_id).map_err(|e| e.to_string())?.ok_or("This message was already sent or removed.")?;
    // Legacy text-only callers retain the structured extras instead of erasing them.
    let payload = QueuePayload { version:1,text,chips:chips.unwrap_or(item.payload.chips),attachments:attachments.unwrap_or(item.payload.attachments) };
    validate_payload(&payload)?;
    if !state.db.queue_update_payload(&item_id, &payload, revision).map_err(|e| e.to_string())? {
        return Err("This queued message started sending or was edited elsewhere. Your draft is still in the composer.".into());
    }
    emit_queue(&state, &item.thread_id);
    Ok(())
}

#[tauri::command(async)]
pub fn pilot_queue_remove(state: State<'_, PilotState>, item_id: String) -> Result<(), String> {
    let Some(thread_id) = state.db.queue_thread(&item_id).map_err(|e| e.to_string())? else { return Ok(()); };
    if !state.db.queue_remove(&item_id).map_err(|e| e.to_string())? {
        return Err("This message is sending. Stop the turn before removing it.".into());
    }
    if state.db.queue(&thread_id).map_err(|e| e.to_string())?.is_empty() {
        state.db.set_queue_held(&thread_id, false).map_err(|e| e.to_string())?;
    }
    emit_queue(&state, &thread_id);
    Ok(())
}

#[tauri::command(async)]
pub fn pilot_queue_send_now(app: AppHandle, state: State<'_, PilotState>, item_id: String) -> Result<(), String> {
    let thread_id = state.db.queue_thread(&item_id).map_err(|e| e.to_string())?.ok_or("This message was already sent or removed.")?;
    if state.runtime.active_turn(&thread_id).is_some() && !state.runtime.can_steer(&thread_id) {
        return Err("This agent cannot take a message while it works; it stays queued.".into());
    }
    let item = state.db.queue_claim(&item_id, true).map_err(|e| e.to_string())?.ok_or("A queued message is already sending. Wait for it to finish.")?;
    emit_queue(&state, &thread_id);
    send_queued(&app, &state, item, true)
}

#[tauri::command(async)]
pub fn pilot_queue_resume(app: AppHandle, state: State<'_, PilotState>, id: String) -> Result<(), String> {
    state.db.set_queue_held(&id, false).map_err(|e| e.to_string())?;
    emit_queue(&state, &id);
    send_next(&app, &state, &id)
}

/// A message into the running turn. With nothing running it starts a turn.
#[tauri::command(async)]
pub fn pilot_thread_steer(
    app: AppHandle,
    state: State<'_, PilotState>,
    id: String,
    text: String,
    chips: Option<Vec<Chip>>,
    attachments: Option<Vec<AttachmentArg>>,
) -> Result<(), String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let (input, shown) = prepare(&meta.provider, text, Vec::new(), chips.unwrap_or_default(), attachments.unwrap_or_default())?;
    if state.runtime.active_turn(&id).is_some() {
        return state.runtime.steer_prepared(&id, input, shown);
    }
    start_input(&app, &state, &id, input, shown).map(|_| ())
}

// ── Branch toolbar and worktrees (card 10) ──

/// The first message of a Worktree thread creates its worktree — QuantMCP's
/// implementation, on the planned branch (`quantpilot/<title>` unless the
/// user named one) from the chosen base. A worktree that went missing
/// blocks sending until it is recreated or the thread is settled.
fn ensure_worktree(state: &PilotState, meta: &mut ThreadMeta, prompt: &str) -> Result<(), String> {
    if let Some(path) = meta.worktree_path.clone() {
        if Path::new(&path).is_dir() {
            return Ok(());
        }
        return Err(format!("The worktree {path} is missing — recreate it or settle this thread."));
    }
    let repo = git::repo_info(Path::new(&meta.cwd)).ok_or("Worktree threads need a git repository — this project has none.")?;
    let settings = lock(&state.settings).clone();
    let branch = if meta.branch.trim().is_empty() {
        let words = if meta.title.trim().is_empty() { title_from_prompt(prompt) } else { meta.title.clone() };
        let wanted = git::suggest_branch(&settings.worktree_prefix, &words);
        unique_branch(Path::new(&repo.root), &wanted)
    } else {
        meta.branch.trim().to_string()
    };
    git::validate_branch(&branch)?;
    let base = Some(meta.base_branch.as_str()).filter(|b| !b.trim().is_empty());
    let (wt, _) = qs_mod_mcp::worktree::create_on_branch(&repo.root, &branch, base)?;
    state.db.set_workspace(&meta.id, "worktree", &wt.base, &wt.branch, Some(&wt.path), Some(&wt.path)).map_err(|e| e.to_string())?;
    meta.cwd = wt.path.clone();
    meta.branch = wt.branch;
    meta.base_branch = wt.base;
    meta.worktree_path = Some(wt.path);
    Ok(())
}

/// An auto-named branch never takes over an existing one: `-2`, `-3`, …
fn unique_branch(repo: &Path, wanted: &str) -> String {
    let taken: Vec<String> = git::branches(repo).unwrap_or_default().into_iter().map(|b| b.name).collect();
    if !taken.iter().any(|b| b == wanted) {
        return wanted.to_string();
    }
    (2..).map(|n| format!("{wanted}-{n}")).find(|c| !taken.contains(c)).unwrap_or_else(|| wanted.to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitInfo {
    /// The checkout the thread works in (its worktree once there is one).
    repo: Option<RepoInfo>,
    mode: String,
    base_branch: String,
    /// The worktree's branch, or the name it will get.
    branch: String,
    worktree_path: Option<String>,
    worktree_missing: bool,
    /// The thread has had its first message: mode and base are fixed.
    started: bool,
}

#[tauri::command(async)]
pub fn pilot_git_info(state: State<'_, PilotState>, id: String) -> Result<GitInfo, String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let missing = meta.worktree_path.as_deref().is_some_and(|p| !Path::new(p).is_dir());
    let repo = if missing { None } else { git::repo_info(Path::new(&meta.cwd)) };
    let settings = lock(&state.settings).clone();
    let branch = if meta.branch.is_empty() && meta.workspace_mode == "worktree" {
        let words = if meta.title.trim().is_empty() { "new thread".to_string() } else { meta.title.clone() };
        git::suggest_branch(&settings.worktree_prefix, &words)
    } else {
        meta.branch.clone()
    };
    Ok(GitInfo {
        repo,
        mode: meta.workspace_mode.clone(),
        base_branch: meta.base_branch.clone(),
        branch,
        worktree_path: meta.worktree_path.clone(),
        worktree_missing: missing,
        // A conversation that moved to another agent (card 15) has no session yet, but it has started.
        started: meta.provider_session_id.as_deref().is_some_and(|s| !s.trim().is_empty())
            || state.runtime.active_turn(&id).is_some()
            || state.db.user_messages(&id).unwrap_or(0) > 0,
    })
}

#[tauri::command(async)]
pub fn pilot_git_branches(state: State<'_, PilotState>, id: String) -> Result<Vec<BranchInfo>, String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    git::branches(Path::new(&meta.cwd))
}

/// Switch (or create) the branch of a Local thread's checkout.
#[tauri::command(async)]
pub fn pilot_git_checkout(state: State<'_, PilotState>, id: String, branch: String, create: bool, base: Option<String>) -> Result<RepoInfo, String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    if state.runtime.active_turn(&id).is_some() {
        return Err("the agent is working in this checkout — switch when it is done".into());
    }
    let cwd = Path::new(&meta.cwd);
    git::checkout(cwd, branch.trim(), create, base.as_deref())?;
    git::repo_info(cwd).ok_or_else(|| "not a git repository".into())
}

/// Local or Worktree, the base branch and the branch name — only before
/// the first message; afterwards the thread's checkout is fixed.
#[tauri::command(async)]
pub fn pilot_thread_set_workspace(
    state: State<'_, PilotState>,
    id: String,
    mode: String,
    base_branch: Option<String>,
    branch: Option<String>,
    worktree_path: Option<String>,
) -> Result<ThreadMeta, String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    if meta.provider_session_id.as_deref().is_some_and(|s| !s.trim().is_empty()) || state.runtime.active_turn(&id).is_some() || state.db.user_messages(&id).unwrap_or(0) > 0 {
        return Err("This thread has started — its checkout is fixed. Start a new thread to work elsewhere.".into());
    }
    if !matches!(mode.as_str(), "local" | "worktree") {
        return Err(format!("unknown workspace mode '{mode}'"));
    }
    let ctx = context_of(&meta);
    let project = ctx.path.clone();
    if mode == "worktree" && git::repo_info(Path::new(&project)).is_none() {
        return Err("Worktree threads need a git repository — this project has none.".into());
    }
    let branch = branch.unwrap_or_default().trim().to_string();
    if !branch.is_empty() {
        git::validate_branch(&branch)?;
    }
    // Reusing a worktree: the thread works in it right away.
    let reuse = worktree_path.filter(|p| Path::new(p).is_dir());
    let cwd = reuse.clone().or_else(|| (meta.worktree_path.is_some() || mode == "local").then(|| project.clone()));
    let branch = match &reuse {
        Some(p) => git::repo_info(Path::new(p)).map(|r| r.branch).unwrap_or(branch),
        None => branch,
    };
    let mode = if reuse.is_some() { "worktree".to_string() } else { mode };
    state
        .db
        .set_workspace(&id, &mode, base_branch.as_deref().unwrap_or("").trim(), &branch, reuse.as_deref(), cwd.as_deref())
        .map_err(|e| e.to_string())?;
    // Local or worktree, and the base in this project, for the next new thread (round 2, card 03).
    if reuse.is_none() {
        remember(&state, |st| {
            st.workspace = mode.clone();
            if mode == "worktree" {
                if let Some(b) = base_branch.as_deref() {
                    st.base_branch.insert(meta.context_id.clone(), b.trim().to_string());
                }
            }
        });
    }
    state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or_else(|| "unknown thread".into())
}

/// The newest worktree another thread of this project used (Ctrl+Shift+L).
#[tauri::command(async)]
pub fn pilot_worktree_previous(state: State<'_, PilotState>, id: String) -> Result<Option<ThreadMeta>, String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let ctx = context_of(&meta);
    let Some(repo) = git::repo_info(Path::new(&ctx.path)) else {
        return Ok(None);
    };
    Ok(state
        .db
        .latest_worktree(&repo.root)
        .map_err(|e| e.to_string())?
        .filter(|t| t.id != id && t.worktree_path.as_deref().is_some_and(|p| Path::new(p).is_dir())))
}

fn worktree_of(state: &PilotState, id: &str) -> Result<(ThreadMeta, String, String), String> {
    let meta = state.db.get_session(id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let path = meta.worktree_path.clone().ok_or("this thread has no worktree")?;
    let ctx = context_of(&meta);
    let root = git::repo_info(Path::new(&ctx.path)).map(|r| r.root).ok_or("the project is not a git repository")?;
    Ok((meta, path, root))
}

/// What settling may clean up (dialog defaults: `CleanupCheck::defaults`).
#[tauri::command(async)]
pub fn pilot_worktree_check(state: State<'_, PilotState>, id: String) -> Result<CleanupCheck, String> {
    let (meta, path, root) = worktree_of(&state, &id)?;
    // Another thread working in the same worktree keeps it.
    let shared = state
        .db
        .list_sessions()
        .map_err(|e| e.to_string())?
        .into_iter()
        .any(|t| t.id != id && t.settled_at.is_none() && t.worktree_path.as_deref() == Some(path.as_str()));
    let mut check = git::cleanup_check(Path::new(&root), Path::new(&path), &meta.branch, &meta.base_branch);
    if shared {
        check.exists = false;
        (check.suggest_remove, check.suggest_delete_branch) = check.defaults();
    }
    Ok(check)
}

/// Remove the worktree (never with uncommitted changes) and, when asked, its branch.
#[tauri::command(async)]
pub fn pilot_worktree_remove(state: State<'_, PilotState>, id: String, delete_branch: bool, unmerged_ok: bool) -> Result<(), String> {
    let (meta, path, root) = worktree_of(&state, &id)?;
    if state.runtime.active_turn(&id).is_some() {
        return Err("the agent is still working in this worktree".into());
    }
    state.runtime.stop(&id);
    git::remove_worktree(Path::new(&root), Path::new(&path), &meta.branch, delete_branch, unmerged_ok)
}

/// A worktree that went missing comes back on its branch (or a fresh one).
#[tauri::command(async)]
pub fn pilot_worktree_recreate(state: State<'_, PilotState>, id: String) -> Result<ThreadMeta, String> {
    let (meta, _path, root) = worktree_of(&state, &id)?;
    let base = Some(meta.base_branch.as_str()).filter(|b| !b.trim().is_empty());
    let branch = if meta.branch.is_empty() { git::suggest_branch(&lock(&state.settings).worktree_prefix, &meta.title) } else { meta.branch.clone() };
    let (wt, _) = qs_mod_mcp::worktree::create_on_branch(&root, &branch, base)?;
    state.runtime.stop(&id);
    state.db.set_workspace(&id, "worktree", &wt.base, &wt.branch, Some(&wt.path), Some(&wt.path)).map_err(|e| e.to_string())?;
    state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or_else(|| "unknown thread".into())
}

// ── Diff inspector and revert (card 11) ──

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffList {
    pub(crate) files: Vec<FileChange>,
    /// Files staged in the user's index (Uncommitted).
    staged: Vec<String>,
    /// What the scope compares: commit ids or labels, for the header.
    pub(crate) from: String,
    pub(crate) to: String,
    /// The thread's turns that have changes, newest first: `(turn id, label)`.
    turns: Vec<(String, String)>,
}

/// "Turn 3 · Make it friendlier": the turn's number and the start of its prompt.
fn turn_label(n: usize, prompt: &str) -> String {
    let plain: String = prompt.chars().filter(|c| *c != context::CHIP_OPEN && *c != context::CHIP_CLOSE).collect();
    let line = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return format!("Turn {n}");
    }
    let short: String = line.chars().take(48).collect();
    let more = if line.chars().count() > 48 { "…" } else { "" };
    format!("Turn {n} · {short}{more}")
}

fn repo_of(meta: &ThreadMeta) -> Result<PathBuf, String> {
    checkpoints::repo_root(Path::new(&meta.cwd)).ok_or_else(|| "this thread's folder is not a git repository".into())
}

/// The files of a scope: `turn` (a turn's own changes), `uncommitted`
/// (working tree against HEAD, untracked included) or `branch` (HEAD
/// against its merge base with the base branch).
#[tauri::command(async)]
pub fn pilot_diff_list(state: State<'_, PilotState>, id: String, scope: String, turn: Option<String>) -> Result<DiffList, String> {
    diff_list(&state, &id, &scope, turn)
}

/// [`pilot_diff_list`] for the crate (review guides, round 3, card 04).
pub(crate) fn diff_list(state: &PilotState, id: &str, scope: &str, turn: Option<String>) -> Result<DiffList, String> {
    let id = id.to_string();
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let root = repo_of(&meta);
    let mut prompts: HashMap<String, String> = HashMap::new();
    for i in state.db.items(&id, None, 2000).unwrap_or_default() {
        if i.kind == ItemKind::User && i.data.get("steer").is_none() {
            prompts.entry(i.turn_id.clone()).or_insert_with(|| i.data["text"].as_str().unwrap_or_default().to_string());
        }
    }
    let turns = state
        .db
        .turn_refs(&id)
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .filter(|(_, (t, _))| state.db.turn_changes(t).map(|c| !c.is_empty()).unwrap_or(false))
        .map(|(n, (t, _))| {
            let label = turn_label(n + 1, prompts.get(&t).map(String::as_str).unwrap_or_default());
            (t, label)
        })
        .rev()
        .collect::<Vec<_>>();
    match scope {
        // A turn's saved, frozen records — no repository needed (parity 01).
        "turn" => {
            let turn = turn.or_else(|| turns.first().map(|t| t.0.clone())).ok_or("no turn has changed files yet")?;
            let saved = format!("{SAVED}{turn}");
            Ok(DiffList { files: state.db.turn_changes(&turn).map_err(|e| e.to_string())?, staged: Vec::new(), from: saved.clone(), to: saved, turns })
        }
        "uncommitted" => {
            let root = root?;
            let now = checkpoints::snapshot(&root)?;
            let files = checkpoints::changes(&root, "HEAD", &now, &[])?;
            Ok(DiffList { files, staged: checkpoints::staged(&root), from: "HEAD".into(), to: "working tree".into(), turns })
        }
        "branch" => {
            let root = root?;
            let base = if meta.base_branch.trim().is_empty() { qs_mod_mcp::worktree::default_branch(&root) } else { meta.base_branch.clone() };
            let from = checkpoints::merge_base(&root, &base).ok_or_else(|| format!("no common history with {base}"))?;
            let files = checkpoints::changes(&root, &from, "HEAD", &[])?;
            Ok(DiffList { files, staged: Vec::new(), from, to: "HEAD".into(), turns })
        }
        other => Err(format!("unknown diff scope '{other}'")),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffSides {
    original: String,
    modified: String,
}

#[derive(Serialize)]
pub struct FilePatch {
    pub(crate) path: String,
    pub(crate) patch: String,
}

/// The Diff tab's all-files view (card 24): unified diffs of the files that
/// scrolled in, each cut like a turn's — one working-tree snapshot for all.
#[tauri::command(async)]
pub fn pilot_diff_patches(state: State<'_, PilotState>, id: String, from: String, to: String, paths: Vec<String>) -> Result<Vec<FilePatch>, String> {
    if paths.len() > 50 {
        return Err("at most 50 files at a time".into());
    }
    diff_patches(&state, &id, &from, to, paths)
}

/// [`pilot_diff_patches`] without the page limit, for the crate.
pub(crate) fn diff_patches(state: &PilotState, id: &str, from: &str, to: String, paths: Vec<String>) -> Result<Vec<FilePatch>, String> {
    // A turn's saved patches: what was frozen, never the files as they are now.
    if let Some(turn) = from.strip_prefix(SAVED) {
        return Ok(paths
            .into_iter()
            .map(|path| {
                let patch = state.db.turn_change_saved(turn, &path).ok().flatten().map(|s| s.0).unwrap_or_default();
                FilePatch { patch, path }
            })
            .collect());
    }
    let meta = state.db.get_session(id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let root = repo_of(&meta)?;
    let to = if to == "working tree" { checkpoints::snapshot(&root)? } else { to };
    Ok(paths.into_iter().map(|path| FilePatch { patch: checkpoints::patch(&root, from, &to, &path), path }).collect())
}

/// Both sides of one file for the diff editor.
#[tauri::command(async)]
pub fn pilot_diff_file(state: State<'_, PilotState>, id: String, from: String, to: String, path: String) -> Result<DiffSides, String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    if let Some(turn) = from.strip_prefix(SAVED) {
        return saved_sides(&state, &meta, turn, &path);
    }
    let root = repo_of(&meta)?;
    let original = checkpoints::show(&root, &from, &path);
    let modified = if to == "working tree" { checkpoints::working(&root, &path) } else { checkpoints::show(&root, &to, &path) };
    Ok(DiffSides { original, modified })
}

/// The `from`/`to` of a turn's saved diff: `saved:<turn id>`.
const SAVED: &str = "saved:";

/// Both sides of a turn's file as they were frozen. Turns saved before
/// parity 01 kept no sides: their Git checkpoints answer instead.
fn saved_sides(state: &PilotState, meta: &ThreadMeta, turn: &str, path: &str) -> Result<DiffSides, String> {
    if let Some((_, Some(original), Some(modified))) = state.db.turn_change_saved(turn, path).map_err(|e| e.to_string())? {
        return Ok(DiffSides { original, modified });
    }
    match (state.db.checkpoint(turn).map_err(|e| e.to_string())?, repo_of(meta)) {
        (Some((_, before, Some(after))), Ok(root)) => Ok(DiffSides { original: checkpoints::show(&root, &before, path), modified: checkpoints::show(&root, &after, path) }),
        _ => Err("this file's contents were not kept (binary, too large or without a baseline) — its summary is all there is".into()),
    }
}

/// Stage, unstage or discard one file (Uncommitted). Discard is asked for in the app first.
#[tauri::command(async)]
pub fn pilot_diff_action(state: State<'_, PilotState>, id: String, path: String, action: String) -> Result<(), String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let root = repo_of(&meta)?;
    match action.as_str() {
        "stage" => checkpoints::stage(&root, &path, true),
        "unstage" => checkpoints::stage(&root, &path, false),
        "discard" => {
            if state.runtime.active_turn(&id).is_some() {
                return Err("the agent is working — discard when it is done".into());
            }
            checkpoints::discard(&root, &path)
        }
        other => Err(format!("unknown action '{other}'")),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Reverted {
    /// The prompt of the turn reverted from, back in the composer.
    prompt: String,
    /// Its chips and attachments, as the timeline kept them.
    attachments: Value,
    files: Vec<String>,
}

/// "Edit from here": the turn of `item_id` and every later one leave the
/// thread; the provider resumes before it (Claude: at the previous turn's
/// last message, forked; Codex: `thread/revert`). With `files`, the
/// checkout goes back to the turn's checkpoint — only in a worktree
/// thread, and never while another live thread works in the same folder.
/// A provider that cannot rewind is refused before anything changes.
#[tauri::command(async)]
pub fn pilot_thread_revert(state: State<'_, PilotState>, id: String, item_id: String, files: bool) -> Result<Reverted, String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    if state.runtime.active_turn(&id).is_some() {
        return Err("stop the agent first — it is still working".into());
    }
    let item = state.db.get_item(&item_id).map_err(|e| e.to_string())?.ok_or("this message is gone")?;
    let turns = state.db.turn_refs(&id).map_err(|e| e.to_string())?;
    let at = turns.iter().position(|(t, _)| *t == item.turn_id).ok_or("this message has no turn to rewind")?;
    let rewind = match meta.provider.as_str() {
        "claude" | "" => {
            if at == 0 {
                json!({ "provider": "claude", "at": null })
            } else {
                let prev = turns[at - 1].1.clone().ok_or("Claude Code did not report where to resume before this message")?;
                json!({ "provider": "claude", "at": prev })
            }
        }
        "codex" => {
            let this = turns[at].1.clone().ok_or("Codex did not report this turn's id — it cannot rewind to it")?;
            json!({ "provider": "codex", "before": this })
        }
        other => return Err(format!("{other} cannot rewind a conversation")),
    };
    let mut restored = Vec::new();
    if files {
        if meta.worktree_path.is_none() {
            return Err("Files are reverted only in a worktree thread — the project's own checkout keeps them.".into());
        }
        let shared = state
            .db
            .list_sessions()
            .map_err(|e| e.to_string())?
            .into_iter()
            .any(|t| t.id != id && t.cwd == meta.cwd && state.runtime.active_turn(&t.id).is_some());
        if shared {
            return Err("another thread is working in this folder — files stay as they are".into());
        }
        let (root, before, _) = state.db.checkpoint(&item.turn_id).map_err(|e| e.to_string())?.ok_or("this turn has no checkpoint to go back to")?;
        restored = checkpoints::restore(Path::new(&root), &before, &[])?;
    }
    let first = state
        .db
        .items(&id, None, 2000)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|i| i.turn_id == item.turn_id && i.kind == ItemKind::User);
    let prompt = first.as_ref().and_then(|i| i.data["text"].as_str().map(str::to_string)).unwrap_or_default();
    let attachments = first.map(|i| i.data["attachments"].clone()).filter(Value::is_array).unwrap_or_else(|| json!([]));
    state.runtime.stop(&id);
    let dropped: Vec<String> = turns[at..].iter().map(|(t, _)| t.clone()).collect();
    state.db.drop_turns_from(&id, &dropped).map_err(|e| e.to_string())?;
    if rewind["provider"] == "claude" && at == 0 {
        let _ = state.db.clear_provider_session(&id);
    }
    state.db.set_rewind(&id, Some(&rewind.to_string())).map_err(|e| e.to_string())?;
    Ok(Reverted { prompt, attachments, files: restored })
}

// ── Git actions (card 12) ──

/// A thread whose checkout git can act on.
fn git_thread(state: &PilotState, id: &str) -> Result<(ThreadMeta, PathBuf), String> {
    let meta = state.db.get_session(id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    if meta.worktree_path.as_deref().is_some_and(|p| !Path::new(p).is_dir()) {
        return Err("this thread's worktree is missing".into());
    }
    let cwd = PathBuf::from(&meta.cwd);
    Ok((meta, cwd))
}

/// Nothing changes a checkout under a working agent — this thread's, or another live thread's in the same folder.
fn checkout_idle(state: &PilotState, id: &str, folder: &str) -> Result<(), String> {
    if state.runtime.active_turn(id).is_some() {
        return Err("the agent is working — wait for it to finish, or stop it".into());
    }
    let norm = |p: &str| p.replace('\\', "/").trim_end_matches('/').to_lowercase();
    let busy = state
        .db
        .list_sessions()
        .unwrap_or_default()
        .into_iter()
        .any(|t| t.id != id && norm(&t.cwd) == norm(folder) && state.runtime.active_turn(&t.id).is_some());
    if busy {
        return Err("another thread is working in this folder — try again when it is done".into());
    }
    Ok(())
}

#[tauri::command(async)]
pub fn pilot_git_status(state: State<'_, PilotState>, id: String) -> Result<GitStatus, String> {
    let (meta, cwd) = git_thread(&state, &id)?;
    gitops::status(&cwd, &meta.base_branch, meta.worktree_path.is_some())
}

/// The CLI that writes a message: the thread's own provider when it can, else the other one.
fn helper_exe(state: &PilotState, provider: &str) -> Result<(String, Vec<String>, String), String> {
    let settings = lock(&state.settings).clone();
    let order = if provider == "codex" { ["codex", "claude"] } else { ["claude", "codex"] };
    for p in order {
        if let Some(exe) = adapters::find(&settings, p).and_then(|a| providers::resolve(&a, &settings)) {
            return Ok((exe.program, exe.prefix, p.to_string()));
        }
    }
    Err("writing a message needs Claude Code or Codex".into())
}

/// A commit message (`kind` = `commit`, of the selected files) or a pull
/// request's title and description (`pr`, against `base`), written by a
/// short helper run; never with AI credits.
#[tauri::command(async)]
pub fn pilot_git_generate(state: State<'_, PilotState>, id: String, kind: String, files: Option<Vec<String>>, base: Option<String>) -> Result<Generated, String> {
    let (meta, cwd) = git_thread(&state, &id)?;
    let style = lock(&state.settings).commit_style.clone();
    let (prompt, key) = if kind == "pr" {
        let base = match base.filter(|b| !b.trim().is_empty()) {
            Some(b) => b,
            None => gitops::status(&cwd, &meta.base_branch, meta.worktree_path.is_some())?.base,
        };
        let (first, last) = state.db.title_material(&id).unwrap_or_default();
        let clip = |s: &str, n: usize| s.chars().take(n).collect::<String>();
        let thread = format!("The user asked:\n{}\n\nThe latest answer:\n{}", clip(&first, 3000), clip(&last, 3000));
        (gitops::pr_request(&cwd, &base, &thread)?, "title")
    } else {
        (gitops::commit_request(&cwd, &style, files.as_deref())?, "subject")
    };
    let (program, prefix, provider) = helper_exe(&state, &meta.provider)?;
    let model = if provider == meta.provider { meta.model.clone() } else { String::new() };
    let raw = gitops::helper_run(Path::new(&program), &prefix, &provider, &model, &prompt)?;
    let g = gitops::parse_generated(&raw, key);
    if g.title.is_empty() {
        return Err("the answer had no subject — try again, or write it yourself".into());
    }
    Ok(g)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitDone {
    message: String,
    /// The action half-succeeded: committed, but the push failed.
    error: Option<String>,
}

fn done(message: String) -> GitDone {
    GitDone { message, error: None }
}

#[tauri::command(async)]
pub fn pilot_git_commit(state: State<'_, PilotState>, id: String, message: String, files: Option<Vec<String>>, push: Option<bool>) -> Result<GitDone, String> {
    let (meta, cwd) = git_thread(&state, &id)?;
    checkout_idle(&state, &id, &meta.cwd)?;
    let sha = gitops::commit(&cwd, &message, files.as_deref())?;
    let committed = format!("Committed {sha}.");
    if !push.unwrap_or(false) {
        return Ok(done(committed));
    }
    let pushed = gitops::status(&cwd, &meta.base_branch, meta.worktree_path.is_some()).and_then(|st| {
        let remote = st.remote.ok_or("this repository has no remote to push to")?;
        gitops::push(&cwd, &remote, &st.branch, st.upstream.is_none())
    });
    Ok(match pushed {
        Ok(m) => done(format!("{committed} {m}")),
        Err(e) => GitDone { message: committed, error: Some(format!("The push failed: {e}")) },
    })
}

#[tauri::command(async)]
pub fn pilot_git_push(state: State<'_, PilotState>, id: String) -> Result<GitDone, String> {
    let (meta, cwd) = git_thread(&state, &id)?;
    let st = gitops::status(&cwd, &meta.base_branch, meta.worktree_path.is_some())?;
    let remote = st.remote.ok_or("this repository has no remote to push to")?;
    gitops::push(&cwd, &remote, &st.branch, st.upstream.is_none()).map(done)
}

#[tauri::command(async)]
pub fn pilot_git_pull(state: State<'_, PilotState>, id: String) -> Result<GitDone, String> {
    let (meta, cwd) = git_thread(&state, &id)?;
    checkout_idle(&state, &id, &meta.cwd)?;
    gitops::pull(&cwd).map(done)
}

/// Merge a worktree thread's branch into its base in the project's checkout.
#[tauri::command(async)]
pub fn pilot_git_merge(state: State<'_, PilotState>, id: String) -> Result<GitDone, String> {
    let (meta, path, root) = worktree_of(&state, &id)?;
    checkout_idle(&state, &id, &meta.cwd)?;
    // The merge writes into the project's own checkout.
    checkout_idle(&state, &id, &root)?;
    let wt = Path::new(&path);
    let branch = qs_mod_mcp::worktree::current_branch(wt).unwrap_or_else(|_| meta.branch.clone());
    let base = if meta.base_branch.trim().is_empty() { qs_mod_mcp::worktree::default_branch(Path::new(&root)) } else { meta.base_branch.clone() };
    gitops::merge_into_base(&root, &path, &branch, &base).map(done)
}

#[tauri::command(async)]
pub fn pilot_git_discard_all(state: State<'_, PilotState>, id: String) -> Result<(), String> {
    let (meta, cwd) = git_thread(&state, &id)?;
    checkout_idle(&state, &id, &meta.cwd)?;
    gitops::discard_all(&cwd)
}

/// Push when needed, open the pull request with `gh`, link it to the thread.
#[tauri::command(async)]
pub fn pilot_pr_create(state: State<'_, PilotState>, id: String, base: String, title: String, body: String, draft: Option<bool>) -> Result<Link, String> {
    let (meta, cwd) = git_thread(&state, &id)?;
    checkout_idle(&state, &id, &meta.cwd)?;
    let st = gitops::status(&cwd, &meta.base_branch, meta.worktree_path.is_some())?;
    if st.github.is_none() {
        return Err("pull requests need a GitHub remote".into());
    }
    if let Some(why) = st.pr_blocked {
        return Err(why);
    }
    if st.branch.is_empty() || st.branch == base {
        return Err(format!("work on a branch other than {base} to open a pull request"));
    }
    if !st.files.is_empty() {
        return Err("commit or discard the changed files first".into());
    }
    github::ready()?;
    let remote = st.remote.ok_or("this repository has no remote to push to")?;
    if st.upstream.is_none() || st.ahead > 0 {
        gitops::push(&cwd, &remote, &st.branch, st.upstream.is_none())?;
    }
    let draft = draft.unwrap_or(false);
    // A linked issue is closed by the pull request (card 23).
    let mut body = body;
    for issue in state.db.links(Some(&id)).unwrap_or_default().iter().filter(|l| l.kind == "issue") {
        if !github::closing_refs(&body).contains(&issue.number) {
            body = format!("{}\n\nCloses #{}", body.trim_end(), issue.number);
        }
    }
    let (url, number) = gitops::pr_create(&cwd, &base, &title, &body, draft)?;
    link_closed_issues(&state, &id, &url, &body);
    let t = now();
    let link = Link {
        thread_id: id,
        kind: "pr".into(),
        url,
        number,
        title: gitops::strip_ai_credits(title.trim()),
        state: if draft { "draft" } else { "open" }.into(),
        checked_at: t,
        created_at: t,
    };
    state.db.add_link(&link).map_err(|e| e.to_string())?;
    Ok(link)
}

/// Every thread's links (the sidebar), or one thread's.
#[tauri::command(async)]
pub fn pilot_links(state: State<'_, PilotState>, id: Option<String>) -> Result<Vec<Link>, String> {
    state.db.links(id.as_deref()).map_err(|e| e.to_string())
}

/// Link a thread to the kanban card it was started from (card 21): the board
/// shows the card's threads, the thread its card.
#[tauri::command(async)]
pub fn pilot_card_link(state: State<'_, PilotState>, id: String, card_id: String, title: String) -> Result<Link, String> {
    state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let card_id = card_id.trim();
    if card_id.is_empty() {
        return Err("no card to link".into());
    }
    let link = gitops::card_link(&id, card_id, &title, now());
    state.db.add_link(&link).map_err(|e| e.to_string())?;
    Ok(link)
}

/// A thread's pull requests from GitHub: open ones at most every five
/// minutes, all of them when forced.
#[tauri::command(async)]
pub fn pilot_pr_refresh(state: State<'_, PilotState>, id: String, force: Option<bool>) -> Result<Vec<Link>, String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let force = force.unwrap_or(false);
    let t = now();
    for mut l in state.db.links(Some(&id)).map_err(|e| e.to_string())? {
        let live = matches!(l.state.as_str(), "open" | "draft");
        if !matches!(l.kind.as_str(), "pr" | "issue") || !(force || (live && t - l.checked_at > 5 * 60 * 1000)) {
            continue;
        }
        // Each host's links ask its own CLI, and only while it is turned on.
        let on_gitlab = crate::gitlab::parse_item_url(&l.url).is_some();
        if !(if on_gitlab { crate::gitlab::enabled() } else { github::enabled() }) {
            continue;
        }
        // One question per item for all threads that link it (parity 10).
        let fresh = github::shared_state(&l.url, || if on_gitlab { crate::gitlab::item_state(Path::new(&meta.cwd), &l.url) } else if l.kind == "issue" { github::issue_state(Path::new(&meta.cwd), &l.url) } else { gitops::pr_view(Path::new(&meta.cwd), &l.url) });
        if let Ok((title, st)) = fresh {
            l.title = title;
            l.state = st;
            l.checked_at = t;
            let _ = state.db.add_link(&l);
        }
    }
    state.db.links(Some(&id)).map_err(|e| e.to_string())
}

/// A pull request the agent opened with `gh pr create` in this turn joins the thread's links.
fn link_agent_prs(state: &PilotState, thread_id: &str) {
    let Some(turn) = state.db.turn_refs(thread_id).ok().and_then(|t| t.last().map(|x| x.0.clone())) else {
        return;
    };
    let t = now();
    for item in state.db.items(thread_id, None, 400).unwrap_or_default() {
        if item.turn_id != turn || item.kind != ItemKind::Tool || !item.data["input"].as_str().unwrap_or_default().contains("gh pr create") {
            continue;
        }
        for (url, number) in gitops::pr_urls(item.data["output"].as_str().unwrap_or_default()) {
            link_closed_issues(state, thread_id, &url, item.data["input"].as_str().unwrap_or_default());
            let link = Link { thread_id: thread_id.into(), kind: "pr".into(), url, number, title: String::new(), state: "open".into(), checked_at: 0, created_at: t };
            let _ = state.db.add_link(&link);
        }
    }
}

/// The issues a new pull request closes (`Closes #12` in its body) join the thread's links (card 23).
fn link_closed_issues(state: &PilotState, thread_id: &str, pr_url: &str, body: &str) {
    let Some(repo) = pr_url.split("/pull/").next().filter(|r| r.starts_with("https://github.com/")) else {
        return;
    };
    let t = now();
    for n in github::closing_refs(body) {
        let url = format!("{repo}/issues/{n}");
        if state.db.links(Some(thread_id)).unwrap_or_default().iter().any(|l| l.url == url) {
            continue;
        }
        let link = Link { thread_id: thread_id.into(), kind: "issue".into(), url, number: n, title: String::new(), state: "open".into(), checked_at: 0, created_at: t };
        let _ = state.db.add_link(&link);
    }
}

// ── Files tab, project search, terminal drawer, dev servers (card 13) ──

fn checkout_of(state: &PilotState, id: &str) -> Result<(ThreadMeta, PathBuf), String> {
    let meta = state.db.get_session(id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let root = PathBuf::from(&meta.cwd);
    if !root.is_dir() {
        return Err(format!("{} is not there any more", meta.cwd));
    }
    Ok((meta, root))
}

#[derive(Serialize)]
pub struct Editor {
    id: &'static str,
    label: &'static str,
}

/// Open in… (card 24): VS Code and Cursor when they are on PATH, and Explorer.
#[tauri::command(async)]
pub fn pilot_editors() -> Vec<Editor> {
    files::editors().into_iter().map(|(id, label)| Editor { id, label }).collect()
}

/// A thread's file (relative to its folder, or absolute) in an editor at a line, or in Explorer.
#[tauri::command(async)]
pub fn pilot_open_in(state: State<'_, PilotState>, id: String, path: String, line: Option<i64>, editor: String) -> Result<(), String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let p = Path::new(path.trim());
    let full = if p.is_absolute() { p.to_path_buf() } else { Path::new(&meta.cwd).join(p) };
    files::open_in(&editor, &full, line)
}

#[tauri::command(async)]
pub fn pilot_files_list(state: State<'_, PilotState>, id: String, rel: Option<String>) -> Result<Vec<DirEntry>, String> {
    let (_, root) = checkout_of(&state, &id)?;
    files::list_dir(&root, rel.as_deref().unwrap_or_default())
}

/// A file for the viewer — relative to the thread's checkout, or absolute (outside it: read-only).
#[tauri::command(async)]
pub fn pilot_file_read(state: State<'_, PilotState>, id: String, path: String) -> Result<FileContent, String> {
    let (_, root) = checkout_of(&state, &id)?;
    files::read(&root, &path)
}

#[tauri::command(async)]
pub fn pilot_file_write(state: State<'_, PilotState>, id: String, path: String, content: String) -> Result<(), String> {
    let (_, root) = checkout_of(&state, &id)?;
    files::write(&root, &path, &content)
}

#[tauri::command(async)]
pub fn pilot_file_save_as(state: State<'_, PilotState>, id: String, path: String, target: String, content: Option<String>) -> Result<(), String> {
    let (_, root) = checkout_of(&state, &id)?;
    files::save_as(&root, &path, &target, content.as_deref())
}

/// The command palette's "In messages" (card 17): at least three letters.
#[tauri::command(async)]
pub fn pilot_messages_search(state: State<'_, PilotState>, query: String, limit: Option<i64>) -> Result<Vec<crate::db::MessageHit>, String> {
    let q = query.trim();
    if q.chars().count() < 3 {
        return Ok(Vec::new());
    }
    state.db.search_messages(q, limit.unwrap_or(20).clamp(1, 50)).map_err(|e| e.to_string())
}

#[tauri::command(async)]
pub fn pilot_text_search(state: State<'_, PilotState>, id: String, query: String, regex: Option<bool>, case: Option<bool>) -> Result<SearchResult, String> {
    let (_, root) = checkout_of(&state, &id)?;
    files::search(&root, &query, regex.unwrap_or(false), case.unwrap_or(false))
}

#[tauri::command(async)]
pub fn pilot_ports_alive(ports: Vec<u16>) -> Vec<u16> {
    files::alive_ports(&ports)
}

#[tauri::command(async)]
pub fn pilot_port_owner(port: u16) -> Result<PortOwner, String> {
    files::port_owner(port)
}

/// Stop a dev server the user picked: the process tree that still holds the port.
#[tauri::command(async)]
pub fn pilot_port_stop(port: u16, pid: u32) -> Result<(), String> {
    files::stop_port(port, pid)
}

/// A shell in the thread's checkout, or a project action's Run terminal (a live one is reused).
#[tauri::command(async)]
pub fn pilot_terminal_open(
    app: AppHandle,
    webview: tauri::Webview,
    state: State<'_, PilotState>,
    id: String,
    action: Option<String>,
    cols: Option<u16>,
    rows: Option<u16>,
) -> Result<DrawerTerm, String> {
    let (meta, root) = checkout_of(&state, &id)?;
    let settings = lock(&state.settings).clone();
    let picked = match action.as_deref() {
        Some(a) => Some(
            terminals::actions_of(&settings, &meta.context_id)
                .iter()
                .find(|x| x.id == a)
                .cloned()
                .ok_or_else(|| format!("the project has no action '{a}'"))?,
        ),
        None => None,
    };
    let shell = shell::resolve(&settings.shell);
    state.drawer.open(&app, webview.label(), &shell, &id, &root.to_string_lossy(), picked.as_ref(), (cols, rows))
}

#[tauri::command(async)]
pub fn pilot_terminals(app: AppHandle, state: State<'_, PilotState>, id: String) -> Result<Vec<DrawerTerm>, String> {
    let console = app.try_state::<qs_mod_console::ConsoleState>().ok_or("the console is not running")?;
    Ok(state.drawer.list(&console, &id))
}

#[tauri::command(async)]
pub fn pilot_terminal_close(app: AppHandle, state: State<'_, PilotState>, pty_id: String) -> Result<(), String> {
    terminals::close(&app, &state.drawer, &pty_id);
    Ok(())
}

// ── Browser tab (card 14) ──

#[tauri::command]
pub async fn pilot_browser_open(app: AppHandle, webview: tauri::Webview, url: String, bounds: browser::Bounds, zoom: Option<f64>, profile: Option<String>) -> Result<browser::Status, String> {
    browser::guard(&webview)?;
    // The page belongs to the thread on screen (parity 06): only its agent may drive it.
    let owner = lock(&app.state::<PilotState>().ui_visible).clone();
    // A browser profile (parity 18): its own kept cookies and site data.
    let data_dir = app.state::<PilotState>().data_dir.clone();
    let profile = match profile.filter(|p| !p.is_empty()) {
        Some(id) if browser_profiles::exists(&data_dir, &id) => Some((id.clone(), browser_profiles::data_dir_of(&data_dir, &id))),
        Some(_) => return Err("That browser profile no longer exists — pick another one.".into()),
        None => None,
    };
    let state = app.state::<BrowserState>();
    let _serial = state.serial().lock().await;
    browser::open(&app, &webview, &url, bounds, zoom.unwrap_or(1.0), owner, profile)
}

// ── Browser profiles (parity 18) ──

#[tauri::command(async)]
pub fn pilot_browser_profiles(app: AppHandle, webview: tauri::Webview) -> Result<Value, String> {
    browser::guard(&webview)?;
    let data_dir = app.state::<PilotState>().data_dir.clone();
    let store = browser_profiles::load(&data_dir);
    Ok(json!({ "profiles": store.profiles, "defaults": store.defaults, "active": browser::active_profile(&app) }))
}

#[tauri::command(async)]
pub fn pilot_browser_profile_create(app: AppHandle, webview: tauri::Webview, name: String) -> Result<browser_profiles::Profile, String> {
    browser::guard(&webview)?;
    browser_profiles::create(&app.state::<PilotState>().data_dir, &name, now())
}

#[tauri::command(async)]
pub fn pilot_browser_profile_rename(app: AppHandle, webview: tauri::Webview, id: String, name: String) -> Result<browser_profiles::Profile, String> {
    browser::guard(&webview)?;
    browser_profiles::rename(&app.state::<PilotState>().data_dir, &id, &name)
}

/// A project's profile; `None` makes its page temporary again.
#[tauri::command(async)]
pub fn pilot_browser_profile_default(app: AppHandle, webview: tauri::Webview, context: String, id: Option<String>) -> Result<(), String> {
    browser::guard(&webview)?;
    browser_profiles::set_default(&app.state::<PilotState>().data_dir, &context, id.as_deref().filter(|i| !i.is_empty()))
}

/// Clearing or deleting the profile of the open page closes the page first.
async fn profile_change(app: &AppHandle, id: &str, delete: bool) -> Result<(), String> {
    let state = app.state::<BrowserState>();
    let _serial = state.serial().lock().await;
    if browser::active_profile(app).as_deref() == Some(id) {
        browser::close(app)?;
    }
    let data_dir = app.state::<PilotState>().data_dir.clone();
    let id = id.to_string();
    tokio::task::spawn_blocking(move || {
        let wait = std::time::Duration::from_secs(8);
        if delete {
            browser_profiles::delete(&data_dir, &id, wait)
        } else {
            browser_profiles::clear(&data_dir, &id, wait)
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn pilot_browser_profile_clear(app: AppHandle, webview: tauri::Webview, id: String) -> Result<(), String> {
    browser::guard(&webview)?;
    profile_change(&app, &id, false).await
}

#[tauri::command]
pub async fn pilot_browser_profile_delete(app: AppHandle, webview: tauri::Webview, id: String) -> Result<(), String> {
    browser::guard(&webview)?;
    profile_change(&app, &id, true).await
}

/// Other browsers on this machine and why their sessions cannot be imported.
#[tauri::command(async)]
pub fn pilot_browser_import_sources(webview: tauri::Webview) -> Result<Vec<browser_profiles::ImportSource>, String> {
    browser::guard(&webview)?;
    let local = dirs::data_local_dir().ok_or("no local app data folder")?;
    let roaming = dirs::data_dir().ok_or("no app data folder")?;
    Ok(browser_profiles::import_sources(&local, &roaming))
}

#[tauri::command]
pub async fn pilot_browser_bounds(app: AppHandle, webview: tauri::Webview, bounds: browser::Bounds, visible: bool) -> Result<(), String> {
    browser::guard(&webview)?;
    let state = app.state::<BrowserState>();
    let _serial = state.serial().lock().await;
    browser::set_bounds(&app, &webview, bounds, visible)
}

#[tauri::command]
pub async fn pilot_browser_action(app: AppHandle, webview: tauri::Webview, action: String) -> Result<(), String> {
    browser::guard(&webview)?;
    browser::action(&app, &action)
}

#[tauri::command]
pub async fn pilot_browser_zoom(app: AppHandle, webview: tauri::Webview, zoom: f64) -> Result<f64, String> {
    browser::guard(&webview)?;
    browser::zoom(&app, zoom)
}

#[tauri::command]
pub async fn pilot_browser_close(app: AppHandle, webview: tauri::Webview) -> Result<(), String> {
    browser::guard(&webview)?;
    let state = app.state::<BrowserState>();
    let _serial = state.serial().lock().await;
    browser::close(&app)
}

#[tauri::command]
pub async fn pilot_browser_pick(app: AppHandle, webview: tauri::Webview, enabled: bool) -> Result<(), String> {
    browser::guard(&webview)?;
    browser::pick(app, enabled).await
}

/// The preview's visible viewport as an image attachment of the thread (5 MiB at most); nothing is sent.
#[tauri::command]
pub async fn pilot_browser_capture(app: AppHandle, webview: tauri::Webview, id: String) -> Result<SavedAttachment, String> {
    browser::guard(&webview)?;
    let png = browser::capture(&app).await?;
    let state = app.state::<PilotState>();
    let saved = save_image(&state, &id, "screenshot", &png)?;
    if saved.size > 5 * 1024 * 1024 {
        let _ = std::fs::remove_file(&saved.path);
        return Err("the screenshot is larger than 5 MiB — make the browser smaller".into());
    }
    Ok(saved)
}

/// Local TCP listeners for the start page — once per open or refresh, never polled.
#[tauri::command(async)]
pub fn pilot_listeners() -> Result<Vec<Listener>, String> {
    browser::listeners()
}

// ── Thread lifecycle (card 15) ──

/// "Claude Code · Work" for an account, the agent's label for the default one.
fn account_label(state: &PilotState, provider: &str, instance: &str) -> String {
    let base = label_of(state, provider);
    match lock(&state.settings).instance(provider, instance) {
        Some(i) => format!("{base} · {}", i.label),
        None => base,
    }
}

fn label_of(state: &PilotState, provider: &str) -> String {
    let settings = lock(&state.settings).clone();
    adapters::find(&settings, if provider.is_empty() { "claude" } else { provider }).map(|a| a.label.to_string()).unwrap_or_else(|| provider.to_string())
}

/// After a turn: owed history counts as delivered once a turn completed
/// with a native session; a limit stop applies the settings' defaults.
fn after_turn_life(state: &PilotState, thread_id: &str, status: TurnStatus) {
    let Ok(Some(meta)) = state.db.get_session(thread_id) else {
        return;
    };
    let native = meta.provider_session_id.as_deref().is_some_and(|s| !s.trim().is_empty());
    if lifecycle::handoff_delivered(status == TurnStatus::Completed, native) && state.db.handoff(thread_id).ok().flatten().is_some() {
        let _ = state.db.set_handoff(thread_id, None);
    }
    if status != TurnStatus::Limited {
        return;
    }
    let Some(reset) = state.db.schedule(thread_id).ok().and_then(|s| s.1) else {
        return;
    };
    let settings = lock(&state.settings).clone();
    if settings.limit_resume {
        // A minute after the reset, so the window has really turned over.
        let _ = state.db.set_resume_at(thread_id, Some(reset + 60_000));
        state.wake.notify_one();
    }
    if settings.limit_snooze {
        let _ = state.db.arrange(thread_id, &Arrangement { snoozed_until: Some(Some(reset)), ..Default::default() });
    }
}

/// Continue an interrupted or limited turn.
fn resume_now(app: &AppHandle, state: &PilotState, id: &str) -> Result<String, String> {
    if state.runtime.active_turn(id).is_some() {
        return Err("the agent is already working".into());
    }
    start_input(app, state, id, TurnInput { text: lifecycle::RESUME_TEXT.into(), keep_model: true, ..Default::default() }, json!([]))
}

/// The thread's lifecycle facts: scheduled continuation, limit reset, owed history, open TUI.
#[tauri::command(async)]
pub fn pilot_thread_life(app: AppHandle, state: State<'_, PilotState>, id: String) -> Life {
    // A TUI that closed on its own hands the session back here.
    if lock(&state.tui).contains_key(&id) {
        let _ = tui_check(&app, &state, &id);
    }
    life_of(&state, &id)
}

#[tauri::command(async)]
pub fn pilot_thread_resume(app: AppHandle, state: State<'_, PilotState>, id: String) -> Result<String, String> {
    resume_now(&app, &state, &id)
}

/// Resume at reset (`at`, Unix ms) or cancel it (`None`).
#[tauri::command(async)]
pub fn pilot_thread_schedule(state: State<'_, PilotState>, id: String, at: Option<i64>) -> Result<(), String> {
    state.db.set_resume_at(&id, at).map_err(|e| e.to_string())?;
    state.wake.notify_one();
    Ok(())
}

/// Runs scheduled continuations when they are due — also those that came
/// due while the app was closed. Sleeps until the next one, or until a
/// schedule changes.
pub async fn resume_scheduler(app: AppHandle) {
    loop {
        let (next, wake) = {
            let Some(state) = app.try_state::<PilotState>() else {
                return;
            };
            let (due, next) = state.db.resumes(now()).unwrap_or_default();
            for id in due {
                let _ = state.db.set_resume_at(&id, None);
                let meta = state.db.get_session(&id).ok().flatten();
                // Settled or snoozed-away threads do not wake up talking.
                if meta.is_some_and(|m| m.settled_at.is_none()) {
                    if let Err(e) = resume_now(&app, &state, &id) {
                        state.runtime.append_item(&id, &last_turn(&state, &id), ItemKind::Notice, json!({ "text": format!("The scheduled continuation did not start: {e}") }));
                    }
                }
            }
            (next, state.wake.clone())
        };
        let wait = next.map(|t| std::time::Duration::from_millis((t - now()).max(0) as u64)).unwrap_or(std::time::Duration::from_secs(3600));
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = wake.notified() => {}
        }
    }
}

/// "Model: sonnet → opus · Effort: high → low · Fast mode on" — what changed
/// between two states of a thread, for its timeline (round 2, card 12).
pub(crate) fn setup_change(before: &ThreadMeta, after: &ThreadMeta) -> Option<String> {
    let name = |v: &str| if v.trim().is_empty() { "default".to_string() } else { v.trim().to_string() };
    let mut parts = Vec::new();
    if before.model.trim() != after.model.trim() {
        parts.push(format!("Model: {} → {}", name(&before.model), name(&after.model)));
    }
    if before.effort.trim() != after.effort.trim() {
        parts.push(format!("Effort: {} → {}", name(&before.effort), name(&after.effort)));
    }
    if before.fast != after.fast {
        parts.push(if after.fast { "Fast mode on".to_string() } else { "Fast mode off".to_string() });
    }
    if before.auto_model != after.auto_model {
        parts.push(if after.auto_model { "Auto on".to_string() } else { "Auto off".to_string() });
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// A side chat becomes a thread of its own, or joins a main thread (round 2, card 10).
#[tauri::command(async)]
pub fn pilot_thread_set_parent(state: State<'_, PilotState>, id: String, parent_id: Option<String>) -> Result<ThreadMeta, String> {
    let parent = parent_id.as_deref().map(str::trim).filter(|p| !p.is_empty());
    if let Some(p) = parent {
        if p == id || state.db.get_session(p).map_err(|e| e.to_string())?.is_none() {
            return Err("no such main thread".into());
        }
    }
    state.db.set_parent(&id, parent).map_err(|e| e.to_string())?;
    state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or_else(|| "unknown thread".into())
}

/// The threads that were working when the app last closed, once — for the
/// Resume offer after a restart (round 2, card 12).
#[tauri::command(async)]
pub fn pilot_restart_interrupted(state: State<'_, PilotState>) -> Vec<ThreadMeta> {
    state
        .db
        .take_interrupted()
        .into_iter()
        .filter_map(|id| state.db.get_session(&id).ok().flatten())
        .filter(|m| m.state == "interrupted" && m.settled_at.is_none())
        .collect()
}

fn last_turn(state: &PilotState, id: &str) -> String {
    state.db.turn_refs(id).ok().and_then(|t| t.last().map(|x| x.0.clone())).unwrap_or_default()
}

/// A new thread from this one, up to and including the turn of `item_id`
/// — in the same checkout, or a new worktree from this one's branch. The
/// provider continues natively where it can (Claude: forked session at
/// that turn, same folder only; Codex: `thread/fork`); otherwise the
/// first message carries the history.
#[tauri::command(async)]
pub fn pilot_thread_fork(state: State<'_, PilotState>, id: String, item_id: String, worktree: bool) -> Result<ThreadMeta, String> {
    let src = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    if state.runtime.active_turn(&id).is_some() {
        return Err("wait for the agent to finish (or stop it) before forking".into());
    }
    let item = state.db.get_item(&item_id).map_err(|e| e.to_string())?.ok_or("that message is gone")?;
    let t = now();
    let mut meta = src.clone();
    meta.id = uuid::Uuid::new_v4().to_string();
    meta.title = format!("{} (fork)", if src.title.trim().is_empty() { "Thread" } else { src.title.trim() });
    meta.title_source = "user".into();
    meta.provider_session_id = None;
    meta.created_at = t;
    meta.updated_at = t;
    meta.last_activity_at = t;
    meta.cost_usd = 0.0;
    meta.input_tokens = 0;
    meta.output_tokens = 0;
    meta.last_error = None;
    meta.state = "idle".into();
    meta.context_tokens = None;
    meta.context_window = None;
    meta.pinned = false;
    meta.sort_key = t as f64;
    meta.settled_at = None;
    meta.snoozed_until = None;
    if worktree {
        let ctx = context_of(&src);
        let branch = git::repo_info(Path::new(&src.cwd)).map(|r| r.branch).filter(|b| !b.is_empty());
        meta.workspace_mode = "worktree".into();
        meta.base_branch = branch.unwrap_or_else(|| src.base_branch.clone());
        meta.branch = String::new();
        meta.worktree_path = None;
        meta.cwd = ctx.path.clone();
    }
    state.db.insert_session(&meta).map_err(|e| e.to_string())?;
    let copied = state.db.copy_turns(&src.id, &meta.id, &item.turn_id).map_err(|e| e.to_string())?;
    let Some((_, last_new, last_ref)) = copied.last().cloned() else {
        let _ = state.db.delete_session(&meta.id);
        return Err("that message has no turn to fork from".into());
    };
    let sid = src.provider_session_id.clone().filter(|s| !s.trim().is_empty());
    let native = match (src.provider.as_str(), sid, last_ref) {
        ("claude" | "", Some(sid), Some(at)) if !worktree => {
            state.db.set_provider_session(&meta.id, &sid).map_err(|e| e.to_string())?;
            Some(json!({ "provider": "claude", "at": at }))
        }
        ("codex", Some(sid), Some(turn)) => Some(json!({ "provider": "codex", "fork": sid, "last": turn })),
        _ => None,
    };
    let note = match native {
        Some(r) => {
            state.db.set_rewind(&meta.id, Some(&r.to_string())).map_err(|e| e.to_string())?;
            format!("Forked from \"{}\" — the conversation continues from here.", src.title)
        }
        None => {
            state.db.set_handoff(&meta.id, Some(&json!({ "from": label_of(&state, &src.provider), "reason": "fork" }).to_string())).map_err(|e| e.to_string())?;
            format!("Forked from \"{}\" — the next message brings the conversation along.", src.title)
        }
    };
    let note = if worktree { format!("{note} A new worktree branches from the source's branch with the next message; uncommitted changes stay behind.") } else { note };
    state.runtime.append_item(&meta.id, &last_new, ItemKind::Notice, json!({ "text": note }));
    state.db.get_session(&meta.id).map_err(|e| e.to_string())?.ok_or_else(|| "the fork was not saved".into())
}

/// Restart the agent's process (after changing skills or MCP config); the conversation continues on the next message.
#[tauri::command(async)]
pub fn pilot_thread_restart(state: State<'_, PilotState>, id: String) -> Result<(), String> {
    if state.runtime.active_turn(&id).is_some() {
        return Err("stop the agent first — it is still working".into());
    }
    state.db.set_queue_held(&id, true).map_err(|e| e.to_string())?;
    emit_queue(&state, &id);
    state.runtime.stop(&id);
    state.runtime.append_item(&id, &last_turn(&state, &id), ItemKind::Notice, json!({ "text": "Agent session restarted — the next message starts it fresh on the same conversation." }));
    Ok(())
}

/// While the CLI's terminal UI has the session, the thread does not send;
/// once it closed, what it added comes into the timeline.
fn tui_check(app: &AppHandle, state: &PilotState, id: &str) -> Result<(), String> {
    let pty = lock(&state.tui).get(id).cloned();
    let console = app.try_state::<qs_mod_console::ConsoleState>();
    match lifecycle::tui_lock(pty.as_deref(), |p| console.as_ref().is_some_and(|c| c.ptys.contains(p))) {
        lifecycle::TuiLock::Free => Ok(()),
        lifecycle::TuiLock::Held => Err("This conversation is open in the terminal — close it there to continue here.".into()),
        lifecycle::TuiLock::Closed => {
            lock(&state.tui).remove(id);
            import_tui(state, id);
            Ok(())
        }
    }
}

/// The conversation in its CLI's own terminal UI, in the drawer, on the
/// same session and permission mode. The thread's own process lets go of
/// the session first.
#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
pub fn pilot_thread_tui(
    app: AppHandle,
    webview: tauri::Webview,
    state: State<'_, PilotState>,
    id: String,
    cols: Option<u16>,
    rows: Option<u16>,
) -> Result<DrawerTerm, String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let sid = meta.provider_session_id.clone().filter(|s| !s.trim().is_empty()).ok_or("Send a message first — the terminal opens the conversation's own session.")?;
    if pending_rewind(&state, &id).is_some() {
        return Err("Send a message first — this thread starts its own session with it.".into());
    }
    if state.runtime.active_turn(&id).is_some() {
        return Err("wait for the agent to finish (or stop it) before opening it in the terminal".into());
    }
    if let Some(pty) = lock(&state.tui).get(&id).cloned() {
        if let Some(console) = app.try_state::<qs_mod_console::ConsoleState>() {
            if let Some(t) = state.drawer.list(&console, &id).into_iter().find(|t| t.pty_id == pty) {
                return Ok(t);
            }
        }
    }
    let settings = lock(&state.settings).clone();
    let provider = if meta.provider.is_empty() { "claude" } else { meta.provider.as_str() };
    let adapter = adapters::find(&settings, provider).ok_or_else(|| format!("{provider} is not a known agent"))?;
    let exe = providers::resolve(&adapter, &settings).ok_or_else(|| format!("{} was not found", adapter.label))?;
    state.runtime.stop(&id);
    let mut args = exe.prefix.clone();
    args.extend(lifecycle::tui_args(provider, &sid, &meta.mode));
    // The thread's account and the PC's login folders, as in the chat (round 3, card 02).
    let env = agent_env(&settings, provider, &meta.instance, vec![("PATH".to_string(), qs_core::system_path::current().to_string_lossy().into_owned())]);
    let term = state.drawer.open_program(&app, webview.label(), &id, &meta.cwd, &format!("{} (terminal)", adapter.label), &exe.program, args, env, (cols, rows))?;
    lock(&state.tui).insert(id, term.pty_id.clone());
    Ok(term)
}

/// The TUI closed: the thread takes its session back and shows what the TUI added.
#[tauri::command(async)]
pub fn pilot_thread_tui_done(app: AppHandle, state: State<'_, PilotState>, id: String) -> Result<usize, String> {
    let Some(pty) = lock(&state.tui).get(&id).cloned() else {
        return Ok(0);
    };
    if app.try_state::<qs_mod_console::ConsoleState>().is_some_and(|c| c.ptys.contains(&pty)) {
        terminals::close(&app, &state.drawer, &pty);
    }
    lock(&state.tui).remove(&id);
    Ok(import_tui(&state, &id))
}

fn home() -> PathBuf {
    std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_default()
}

/// An agent's config home for a thread: its account's (round 3, card 02),
/// else what the suite's environment names, else the CLI's default.
fn config_home(state: &PilotState, provider: &str, instance: &str) -> PathBuf {
    if let Some(i) = lock(&state.settings).instance(provider, instance) {
        return PathBuf::from(&i.home);
    }
    match provider {
        "codex" => std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".codex")),
        _ => std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home().join(".claude")),
    }
}

/// Claude Code's session file: `<config>/projects/<project>/<id>.jsonl`.
fn claude_session_file(root: &Path, sid: &str) -> Option<PathBuf> {
    std::fs::read_dir(root.join("projects")).ok()?.flatten().map(|d| d.path().join(format!("{sid}.jsonl"))).find(|p| p.is_file())
}

/// Claude Code's folder name for a working directory's sessions: every
/// character that is not an ASCII letter or digit becomes `-`
/// (`C:\a b\.x` → `C--a-b--x`).
pub(crate) fn claude_project_dir(cwd: &str) -> String {
    cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// A Claude session follows its thread into another folder: Claude resumes
/// from `<config>/projects/<folder of the cwd>/<id>.jsonl`, so the session
/// file is copied there (the original stays). `false` when there is none.
fn carry_claude_session(root: &Path, sid: &str, cwd: &str) -> bool {
    let Some(src) = claude_session_file(root, sid) else {
        return false;
    };
    let dir = root.join("projects").join(claude_project_dir(cwd));
    let dst = dir.join(format!("{sid}.jsonl"));
    dst.is_file() || (std::fs::create_dir_all(&dir).is_ok() && std::fs::copy(&src, &dst).is_ok())
}

/// How a moved thread's conversation continues in the new folder.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Continuity {
    /// Nothing started at the provider yet.
    Fresh,
    /// The provider resumes its own session there.
    Kept,
    /// A new provider session; the next message brings the conversation (handoff).
    Recap,
}

/// Why a thread cannot move (round 3, card 01), if it cannot.
pub(crate) fn move_refusal(meta: &ThreadMeta, running: bool, tui: bool) -> Option<&'static str> {
    if meta.context_id != contexts::GENERAL_ID {
        Some("Only a thread in General moves into a project.")
    } else if meta.parent_id.is_some() {
        Some("A side chat goes with its main thread — move that one.")
    } else if meta.worktree_path.is_some() {
        Some("A thread in a worktree stays where its worktree is.")
    } else if running {
        Some("Wait for the agent to finish (or stop it) before moving the thread.")
    } else if tui {
        Some("Close the terminal session first.")
    } else {
        None
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Moved {
    pub thread: ThreadMeta,
    pub continuity: Continuity,
    /// Its side chats, moved along.
    pub side_chats: Vec<ThreadMeta>,
}

/// Round 3, card 01: a General thread moves into a project. The transcript
/// stays; the next turn runs in the project folder. Claude's session file is
/// copied into the folder's session directory and Codex resumes by id; other
/// agents start a new session there and the next message brings the
/// conversation along (the handoff of an agent switch). Its side chats follow.
#[tauri::command(async)]
pub fn pilot_thread_move_to_project(app: AppHandle, state: State<'_, PilotState>, id: String, context_id: String) -> Result<Moved, String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let all = state.db.list_sessions().map_err(|e| e.to_string())?;
    let sides: Vec<ThreadMeta> = all.into_iter().filter(|t| t.parent_id.as_deref() == Some(id.as_str())).collect();
    let busy = |t: &ThreadMeta| state.runtime.active_turn(&t.id).is_some();
    let tui = |t: &ThreadMeta| lock(&state.tui).contains_key(&t.id);
    if let Some(why) = move_refusal(&meta, busy(&meta), tui(&meta)) {
        return Err(why.into());
    }
    if sides.iter().any(|s| busy(s) || tui(s)) {
        return Err("A side chat of this thread is still working — wait for it first.".into());
    }
    let ctx = contexts::resolve(&app, &context_id)
        .filter(|c| c.kind == "workspace")
        .ok_or("That project is not registered.")?;
    if !Path::new(&ctx.path).is_dir() {
        return Err(format!("{} is not a folder on this machine.", ctx.path));
    }
    let continuity = move_one(&state, &meta, &ctx)?;
    let mut moved_sides = Vec::new();
    for side in &sides {
        move_one(&state, side, &ctx)?;
        if let Some(t) = state.db.get_session(&side.id).map_err(|e| e.to_string())? {
            moved_sides.push(t);
        }
    }
    let thread = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    Ok(Moved { thread, continuity, side_chats: moved_sides })
}

fn move_one(state: &PilotState, meta: &ThreadMeta, ctx: &contexts::Context) -> Result<Continuity, String> {
    // A warm process still works in the old folder.
    state.runtime.stop(&meta.id);
    let sid = meta.provider_session_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let continuity = match (meta.provider.as_str(), sid) {
        (_, None) => Continuity::Fresh,
        ("claude", Some(s)) if carry_claude_session(&config_home(state, "claude", &meta.instance), s, &ctx.path) => Continuity::Kept,
        ("codex", Some(_)) => Continuity::Kept,
        _ => Continuity::Recap,
    };
    state.db.set_context_of(&meta.id, &ctx.id, &ctx.name, &ctx.path).map_err(|e| e.to_string())?;
    let label = label_of(state, &meta.provider);
    if continuity == Continuity::Recap && state.db.user_messages(&meta.id).unwrap_or(0) > 0 {
        let _ = state.db.clear_provider_session(&meta.id);
        state.db.set_handoff(&meta.id, Some(&json!({ "from": label, "reason": "move" }).to_string())).map_err(|e| e.to_string())?;
    }
    let text = match continuity {
        Continuity::Kept => format!("Moved to {} — the conversation continues there.", ctx.name),
        Continuity::Recap => format!("Moved to {} — {label} starts a new session there; the next message brings the conversation along.", ctx.name),
        Continuity::Fresh => format!("Moved to {}.", ctx.name),
    };
    state.runtime.append_item(&meta.id, &last_turn(state, &meta.id), ItemKind::Notice, json!({ "text": text }));
    Ok(continuity)
}

/// Codex's rollout file: `<home>/sessions/YYYY/MM/DD/rollout-…-<id>.jsonl`, newest days first.
fn codex_rollout_file(codex_home: &Path, sid: &str) -> Option<PathBuf> {
    let root = codex_home.join("sessions");
    let desc = |p: &Path| {
        let mut v: Vec<PathBuf> = std::fs::read_dir(p).map(|r| r.flatten().map(|d| d.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
        v.sort();
        v.reverse();
        v
    };
    let suffix = format!("-{sid}.jsonl");
    let mut checked = 0;
    for year in desc(&root) {
        for month in desc(&year) {
            for day in desc(&month) {
                checked += 1;
                if checked > 400 {
                    return None;
                }
                if let Some(f) = std::fs::read_dir(&day).ok()?.flatten().map(|d| d.path()).find(|p| p.to_string_lossy().ends_with(&suffix)) {
                    return Some(f);
                }
            }
        }
    }
    None
}

/// What the terminal session added, as turns of the thread. Display only:
/// the provider resumes its own session natively either way.
fn import_tui(state: &PilotState, id: &str) -> usize {
    let Ok(Some(meta)) = state.db.get_session(id) else {
        return 0;
    };
    let Some(sid) = meta.provider_session_id.clone().filter(|s| !s.trim().is_empty()) else {
        return 0;
    };
    let read = |p: PathBuf| std::fs::read_to_string(p).map(|t| t.lines().map(str::to_string).collect::<Vec<_>>()).unwrap_or_default();
    let turns = if meta.provider == "codex" {
        let lines = codex_rollout_file(&config_home(state, "codex", &meta.instance), &sid).map(read).unwrap_or_default();
        lifecycle::codex_tail(&lifecycle::codex_messages(&lines), state.db.user_messages(id).unwrap_or(0))
    } else {
        let after = state.db.turn_refs(id).unwrap_or_default().into_iter().rev().find_map(|(_, r)| r);
        let lines = claude_session_file(&config_home(state, "claude", &meta.instance), &sid).map(read).unwrap_or_default();
        lifecycle::claude_tail(&lines, after.as_deref())
    };
    for t in &turns {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let _ = state.db.insert_turn(&TurnRow {
            id: turn_id.clone(),
            thread_id: id.to_string(),
            status: "completed".into(),
            started_at: now(),
            ended_at: Some(now()),
            duration_ms: None,
            cost_usd: None,
            error: None,
        });
        state.runtime.append_item(id, &turn_id, ItemKind::User, json!({ "text": t.user, "attachments": [], "provider": meta.provider, "fromTerminal": true }));
        for a in &t.answers {
            state.runtime.append_item(id, &turn_id, ItemKind::Assistant, json!({ "text": a, "streaming": false }));
        }
        if let Some(r) = &t.provider_ref {
            let _ = state.db.set_provider_ref(&turn_id, r);
        }
    }
    if !turns.is_empty() {
        let n = turns.len();
        state.runtime.append_item(
            id,
            &last_turn(state, id),
            ItemKind::Notice,
            json!({ "text": format!("{n} message{} from the terminal session.", if n == 1 { "" } else { "s" }) }),
        );
    }
    turns.len()
}

// ── Composer context (card 9) ──

/// `@` in the composer: files and folders of the thread's checkout.
#[tauri::command(async)]
pub fn pilot_files_search(state: State<'_, PilotState>, id: String, query: String) -> Result<Vec<FileHit>, String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    let root = PathBuf::from(&meta.cwd);
    if !root.is_dir() {
        return Err(format!("{} is not there any more", meta.cwd));
    }
    Ok(state.files.search(&root, &query))
}

/// A transcript image at full size (parity 12): only the thread's own
/// attachments (its attachment folder, or a path one of its messages names).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Media {
    mime: String,
    data: String,
    size: u64,
    width: Option<u32>,
    height: Option<u32>,
}

/// Full-size images up to this, read only when the viewer asks.
const MEDIA_MAX: u64 = 32 * 1024 * 1024;

fn thread_names(state: &PilotState, id: &str, path: &str) -> bool {
    let dir = state.data_dir.join("attachments").join(id);
    let p = Path::new(path);
    if p.starts_with(&dir) {
        return true;
    }
    let norm = |s: &str| s.replace('\\', "/").to_lowercase();
    let want = norm(path);
    state.db.items(id, None, 5000).unwrap_or_default().iter().any(|i| {
        i.data["attachments"].as_array().is_some_and(|a| a.iter().any(|x| x["path"].as_str().is_some_and(|q| norm(q) == want)))
    })
}

#[tauri::command(async)]
pub fn pilot_attachment_media(state: State<'_, PilotState>, id: String, path: String) -> Result<Media, String> {
    if !thread_names(&state, &id, &path) {
        return Err("That file is not an attachment of this thread.".into());
    }
    let p = Path::new(&path);
    let meta = std::fs::metadata(p).map_err(|_| format!("The image is no longer at {path}."))?;
    if meta.len() > MEDIA_MAX {
        return Err(format!("The image is {} MB — open it in an app instead.", meta.len() / 1024 / 1024));
    }
    let bytes = std::fs::read(p).map_err(|e| format!("The image could not be read ({e})."))?;
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
    let mime = match (ext.as_str(), bytes.get(..4)) {
        (_, Some([0x89, b'P', b'N', b'G'])) => "image/png",
        (_, Some([0xFF, 0xD8, 0xFF, _])) => "image/jpeg",
        (_, Some([b'G', b'I', b'F', b'8'])) => "image/gif",
        (_, Some([b'R', b'I', b'F', b'F'])) => "image/webp",
        ("svg", _) => "image/svg+xml",
        ("bmp", _) => "image/bmp",
        _ => return Err("This file is not an image the viewer shows; open it in an app.".into()),
    };
    let (width, height) = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.into_dimensions().ok())
        .map(|(w, h)| (Some(w), Some(h)))
        .unwrap_or((None, None));
    Ok(Media { mime: mime.into(), data: context::b64(&bytes), size: meta.len(), width, height })
}

/// Which of these paths still exist (attachments that moved show as unavailable).
#[tauri::command(async)]
pub fn pilot_paths_exist(paths: Vec<String>) -> Vec<bool> {
    paths.iter().take(200).map(|p| Path::new(p).exists()).collect()
}

fn attachment_dir(state: &PilotState, id: &str) -> Result<PathBuf, String> {
    let dir = state.data_dir.join("attachments").join(id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("attachments folder: {e}"))?;
    Ok(dir)
}

fn safe_name(name: &str) -> String {
    let safe: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' })
        .collect::<String>()
        .trim_matches(['-', '.'])
        .chars()
        .take(60)
        .collect();
    if safe.is_empty() { "file".into() } else { safe }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedAttachment {
    kind: String,
    name: String,
    pub(crate) path: String,
    pub(crate) size: u64,
    pub(crate) width: Option<u32>,
    pub(crate) height: Option<u32>,
    /// A PNG data URL for the shelf.
    thumb: Option<String>,
}

/// An image pasted, dropped or picked: normalized to a PNG (longest side
/// 2048 px) next to the thread, never inside the project.
#[tauri::command(async)]
pub fn pilot_attachment_save_image(state: State<'_, PilotState>, id: String, name: String, data: String) -> Result<SavedAttachment, String> {
    let bytes = context::unb64(&data)?;
    save_image(&state, &id, &name, &bytes)
}

pub(crate) fn save_image(state: &PilotState, id: &str, name: &str, bytes: &[u8]) -> Result<SavedAttachment, String> {
    let img = context::normalize_image(bytes)?;
    let stem = safe_name(Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("image"));
    let file = attachment_dir(state, id)?.join(format!("{stem}-{}.png", &uuid::Uuid::new_v4().to_string()[..8]));
    std::fs::write(&file, &img.png).map_err(|e| format!("could not save the image: {e}"))?;
    Ok(SavedAttachment {
        kind: "image".into(),
        name: format!("{stem}.png"),
        path: file.to_string_lossy().into_owned(),
        size: img.png.len() as u64,
        width: Some(img.width),
        height: Some(img.height),
        thumb: Some(format!("data:image/png;base64,{}", context::b64(&img.thumb))),
    })
}

/// Reads a saved document attachment's text (parity 16) — in the
/// background while it sits in the composer; the send uses the cached result.
#[tauri::command(async)]
pub fn pilot_document_extract(state: State<'_, PilotState>, path: String, name: String) -> Result<documents::DocInfo, String> {
    let root = std::fs::canonicalize(state.data_dir.join("attachments")).map_err(|e| e.to_string())?;
    let file = std::fs::canonicalize(&path).map_err(|e| format!("{name} is unavailable: {e}"))?;
    if !file.starts_with(&root) {
        return Err("Only saved attachments are read.".into());
    }
    Ok(documents::extract(Path::new(&path), &name))
}

/// Stops reading a document that left the composer.
#[tauri::command(async)]
pub fn pilot_document_cancel(path: String) -> bool {
    documents::cancel(&path)
}

/// A file dropped or picked: copied next to the thread, so the message
/// keeps what was attached even when the original changes.
#[tauri::command(async)]
pub fn pilot_attachment_save_file(state: State<'_, PilotState>, id: String, name: String, data: Option<String>, path: Option<String>) -> Result<SavedAttachment, String> {
    let bytes = match (data, path.as_deref()) {
        (Some(d), _) => context::unb64(&d)?,
        (None, Some(p)) => {
            let meta = std::fs::metadata(p).map_err(|e| format!("{name} could not be read: {e}"))?;
            if meta.is_dir() {
                // Folders stay where they are: the message carries their tree.
                return Ok(SavedAttachment { kind: "folder".into(), name, path: p.to_string(), size: 0, width: None, height: None, thumb: None });
            }
            if meta.len() > 50 * 1024 * 1024 {
                return Err(format!("{name} is larger than 50 MiB"));
            }
            std::fs::read(p).map_err(|e| format!("{name} could not be read: {e}"))?
        }
        (None, None) => return Err("nothing to attach".into()),
    };
    if image::guess_format(&bytes).is_ok_and(|f| matches!(f, image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP)) {
        return pilot_attachment_save_image(state, id, name, context::b64(&bytes));
    }
    let file = attachment_dir(&state, &id)?.join(format!("{}-{}", &uuid::Uuid::new_v4().to_string()[..8], safe_name(&name)));
    std::fs::write(&file, &bytes).map_err(|e| format!("could not save {name}: {e}"))?;
    Ok(SavedAttachment { kind: "file".into(), name, path: file.to_string_lossy().into_owned(), size: bytes.len() as u64, width: None, height: None, thumb: None })
}

/// `$` in the composer: the provider's skills — Codex's from its
/// catalog, Claude Code's from the user's, the project's and the plugins' folders.
#[tauri::command(async)]
pub fn pilot_skills(app: AppHandle, state: State<'_, PilotState>, id: String) -> Result<Vec<SkillInfo>, String> {
    let meta = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    if meta.provider == "codex" {
        let catalog = match state.runtime.cached_catalog("codex") {
            Some(c) => c,
            None => pilot_provider_catalog(app, state.clone(), "codex".into(), None)?,
        };
        return Ok(catalog.skills);
    }
    let home = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).or_else(|| dirs::home_dir().map(|h| h.join(".claude"))).ok_or("no home folder")?;
    Ok(context::claude_skills(&home, Path::new(&meta.cwd)))
}

/// A large paste becomes a file the agent reads on demand (T3 Code: 32 KiB
/// and up), stored with the thread, never inside the project.
#[tauri::command(async)]
pub fn pilot_attachment_save_text(state: State<'_, PilotState>, id: String, name: String, text: String) -> Result<String, String> {
    let safe: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' })
        .collect::<String>()
        .trim_matches(['-', '.'])
        .chars()
        .take(60)
        .collect();
    let dir = state.data_dir.join("attachments").join(&id);
    std::fs::create_dir_all(&dir).map_err(|e| format!("attachments folder: {e}"))?;
    let file = dir.join(format!("{}-{}.txt", if safe.is_empty() { "pasted" } else { &safe }, &uuid::Uuid::new_v4().to_string()[..8]));
    std::fs::write(&file, text).map_err(|e| format!("could not save the pasted text: {e}"))?;
    Ok(file.to_string_lossy().into_owned())
}

#[tauri::command(async)]
pub fn pilot_thread_answer(app: AppHandle, state: State<'_, PilotState>, id: String, request_id: String, answer: Answer) -> Result<(), String> {
    let item = state.db.request_item(&id, &request_id).map_err(|e| e.to_string())?;
    // Files in answers (parity 17): checked, then folded into the answer text.
    let answer = match answer {
        Answer::Answers { answers, files } if !files.is_empty() => {
            let questions = item.as_ref().map(|i| i.data["questions"].clone()).unwrap_or(Value::Null);
            let root = state.data_dir.join("attachments").join(&id);
            let answers = fold_answer_files(&questions, answers, &files, &root)?;
            Answer::Answers { answers, files }
        }
        other => other,
    };
    // A question the agent asked for later (Codex async questions) is
    // answered by the next user message, not by a protocol reply.
    if let Some(item) = item {
        if item.data["byMessage"].as_bool().unwrap_or(false) {
            return answer_by_message(&app, &state, &id, item, &answer);
        }
    }
    state.runtime.answer(&id, &request_id, &answer)
}

/// At most this many files go with one question's answer, and with one request.
const ANSWER_FILES: usize = 10;
const REQUEST_FILES: usize = 20;

/// The answers with each question's files as references the agent can open
/// (images with its file or image tool, documents also as extracted text).
/// Only saved attachments of this thread, never with a secret question.
pub fn fold_answer_files(questions: &Value, mut answers: serde_json::Map<String, Value>, files: &serde_json::Map<String, Value>, root: &Path) -> Result<serde_json::Map<String, Value>, String> {
    let root = std::fs::canonicalize(root).map_err(|_| "This thread has no saved attachments; attach the files again.".to_string())?;
    let total: usize = files.values().filter_map(Value::as_array).map(Vec::len).sum();
    if total > REQUEST_FILES {
        return Err(format!("At most {REQUEST_FILES} files can go with one set of answers."));
    }
    for (question, list) in files {
        let q = questions.as_array().and_then(|qs| qs.iter().find(|q| q["question"] == question.as_str()));
        let Some(q) = q else { return Err(format!("\"{question}\" is not a question of this request.")) };
        if q["isSecret"] == true {
            return Err("A secret answer cannot carry files.".into());
        }
        if q["isOther"] == false && q["options"].as_array().is_some_and(|o| !o.is_empty()) {
            return Err(format!("\"{question}\" takes only its options, no files."));
        }
        let list = list.as_array().cloned().unwrap_or_default();
        if list.len() > ANSWER_FILES {
            return Err(format!("At most {ANSWER_FILES} files can go with one answer."));
        }
        let mut lines = Vec::new();
        for f in &list {
            let (kind, name, path) = (f["kind"].as_str().unwrap_or_default(), f["name"].as_str().unwrap_or_default(), f["path"].as_str().unwrap_or_default());
            if !matches!(kind, "image" | "file") {
                return Err(format!("{name}: only images and files can be attached."));
            }
            let saved = std::fs::canonicalize(path).map_err(|_| format!("{name} is no longer available — remove it and attach it again."))?;
            if !saved.starts_with(&root) || !saved.is_file() {
                return Err(format!("{name} is not a saved attachment of this thread."));
            }
            let line = if kind == "image" {
                format!("- {name} (image): {path}")
            } else if documents::kind_of(name).is_some() {
                let info = documents::extract(&saved, name);
                match (info.status.as_str(), &info.text_path) {
                    ("ok" | "truncated", Some(text)) => format!("- {name} ({}): {path} — its extracted text: {text}", info.format),
                    _ => format!("- {name} ({}, {}): {path}", info.format, info.detail.as_deref().unwrap_or("text not extracted").trim_end_matches('.')),
                }
            } else {
                format!("- {name} (file): {path}")
            };
            lines.push(line);
        }
        if lines.is_empty() {
            continue;
        }
        let text = answers.get(question).and_then(Value::as_str).unwrap_or_default().trim_end().to_string();
        let refs = format!("Files the user attached to this answer (saved copies; open them from these paths):\n{}", lines.join("\n"));
        let folded = if text.is_empty() { refs } else { format!("{text}\n\n{refs}") };
        answers.insert(question.clone(), Value::String(folded));
    }
    Ok(answers)
}

/// The answers as a message — one `question → answer` line each.
pub fn answers_text(questions: &Value, answers: &serde_json::Map<String, Value>) -> String {
    questions
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|q| {
            let question = q["question"].as_str()?;
            let answer = answers.get(question).and_then(Value::as_str).filter(|a| !a.trim().is_empty())?;
            Some(format!("{question} → {answer}"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn answer_by_message(app: &AppHandle, state: &PilotState, id: &str, mut item: Item, answer: &Answer) -> Result<(), String> {
    if item.data["status"] != "pending" {
        return Err("this question was already answered".into());
    }
    let text = match answer {
        Answer::Answers { answers, files } => {
            item.data["reply"] = Value::Object(crate::runtime::redact_secrets(&item.data["questions"], answers));
            if !files.is_empty() {
                item.data["replyFiles"] = Value::Object(files.clone());
            }
            answers_text(&item.data["questions"], answers)
        }
        _ => String::new(),
    };
    item.data["status"] = if text.is_empty() { "dismissed" } else { "answered" }.into();
    item.updated_at = now();
    state.db.upsert_item(&item).map_err(|e| e.to_string())?;
    state.runtime.emit(id, ThreadEvent::Item { item });
    if text.is_empty() {
        // Dismissed: nothing goes to the agent.
        return Ok(());
    }
    start_input(app, state, id, TurnInput { text, keep_model: true, ..Default::default() }, json!([])).map(|_| ())
}

#[tauri::command(async)]
pub fn pilot_thread_interrupt(state: State<'_, PilotState>, id: String) -> Result<(), String> {
    // Hold before requesting interruption: a racing completion must not start
    // the next queued message after the user pressed Stop.
    state.db.set_queue_held(&id, true).map_err(|e| e.to_string())?;
    emit_queue(&state, &id);
    state.runtime.interrupt(&id)
}

/// A rename always wins over automatic titles. A new mode or model goes
/// straight into the thread's live process when its CLI can switch (Claude
/// Code and Codex can); otherwise — and for effort — it applies from the
/// next turn, which then starts a fresh process. Another agent can take a
/// thread only before its first message: carrying a conversation over is
/// card 15's handoff.
#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
pub fn pilot_thread_update(
    state: State<'_, PilotState>,
    id: String,
    title: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    fast: Option<bool>,
    tags: Option<Vec<String>>,
    instance: Option<String>,
    auto: Option<bool>,
) -> Result<ThreadMeta, String> {
    if let Some(m) = mode.as_deref() {
        if !settings::valid_mode(m) {
            return Err(format!("unknown permission mode '{m}'"));
        }
    }
    let mut before = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    if let Some(p) = provider.as_deref().map(str::trim).filter(|p| !p.is_empty() && *p != before.provider) {
        if !lock(&state.settings).is_chat_provider(p) {
            return Err(format!("'{p}' cannot run a chat thread yet"));
        }
        if state.runtime.active_turn(&id).is_some() {
            return Err("wait for the agent to finish (or stop it) before switching agents".into());
        }
        if lock(&state.tui).contains_key(&id) {
            return Err("close the terminal session first".into());
        }
        // An idle conversation moves to the other agent: it starts fresh and
        // gets the history with the next message (card 15).
        let started = before.provider_session_id.as_deref().is_some_and(|s| !s.trim().is_empty());
        let has_history = state.db.user_messages(&id).unwrap_or(0) > 0;
        state.runtime.stop(&id);
        state.db.set_provider(&id, p).map_err(|e| e.to_string())?;
        if started || has_history {
            let (from, to) = (label_of(&state, &before.provider), label_of(&state, p));
            let _ = state.db.clear_provider_session(&id);
            let _ = state.db.set_rewind(&id, None);
            state.db.set_handoff(&id, Some(&json!({ "from": from, "reason": "switch" }).to_string())).map_err(|e| e.to_string())?;
            state.runtime.append_item(
                &id,
                &last_turn(&state, &id),
                ItemKind::Notice,
                json!({ "text": format!("Conversation carried forward from {from} — the next message brings it to {to}.") }),
            );
        }
        before.provider = p.to_string();
        // The old account belongs to the old agent.
        if !before.instance.is_empty() {
            state.db.set_instance(&id, "").map_err(|e| e.to_string())?;
            before.instance = String::new();
        }
    }
    // Round 3, card 02: another account of the same agent. Sessions never
    // cross accounts, so it starts fresh and gets the history with the next
    // message — like an agent switch.
    if let Some(want) = instance.as_deref().map(str::trim) {
        let want = if lock(&state.settings).instance(&before.provider, want).is_some() { want } else { "" };
        if want != before.instance {
            if state.runtime.active_turn(&id).is_some() {
                return Err("wait for the agent to finish (or stop it) before switching accounts".into());
            }
            if lock(&state.tui).contains_key(&id) {
                return Err("close the terminal session first".into());
            }
            let started = before.provider_session_id.as_deref().is_some_and(|s| !s.trim().is_empty());
            let has_history = state.db.user_messages(&id).unwrap_or(0) > 0;
            state.runtime.stop(&id);
            state.db.set_instance(&id, want).map_err(|e| e.to_string())?;
            if started || has_history {
                let (from, to) = (account_label(&state, &before.provider, &before.instance), account_label(&state, &before.provider, want));
                let _ = state.db.clear_provider_session(&id);
                let _ = state.db.set_rewind(&id, None);
                state.db.set_handoff(&id, Some(&json!({ "from": from, "reason": "account" }).to_string())).map_err(|e| e.to_string())?;
                state.runtime.append_item(
                    &id,
                    &last_turn(&state, &id),
                    ItemKind::Notice,
                    json!({ "text": format!("Conversation carried forward from {from} — the next message brings it to {to}.") }),
                );
            }
            before.instance = want.to_string();
        }
    }
    if let Some(t) = title.as_deref().map(str::trim) {
        if !t.is_empty() {
            state.db.set_title_from(&id, t, "user").map_err(|e| e.to_string())?;
            state.runtime.emit(&id, ThreadEvent::Title { title: t.to_string() });
        }
    }
    if let Some(m) = model.as_deref() {
        state.db.set_model(&id, m.trim()).map_err(|e| e.to_string())?;
    }
    if let Some(e) = effort.as_deref() {
        state.db.set_effort(&id, e.trim()).map_err(|e| e.to_string())?;
    }
    if let Some(f) = fast {
        state.db.set_fast(&id, f).map_err(|e| e.to_string())?;
    }
    // Round 4, card 5: choosing a model by hand turns Auto off. Auto chooses
    // for each message, so what a model's effort or fast mode was goes with it.
    match auto.or(model.as_ref().map(|_| false)) {
        Some(true) => {
            let tiers = auto_model::tiers_for(&before.provider, lock(&state.settings).providers.get(&before.provider).map(|p| &p.auto_tiers));
            if tiers.is_none() {
                return Err(format!("{} has no Auto yet: set its models under Settings → Providers", label_of(&state, &before.provider)));
            }
            state.db.set_auto_model(&id, true).map_err(|e| e.to_string())?;
            state.db.set_effort(&id, "").map_err(|e| e.to_string())?;
            state.db.set_fast(&id, false).map_err(|e| e.to_string())?;
        }
        Some(false) => state.db.set_auto_model(&id, false).map_err(|e| e.to_string())?,
        None => {}
    }
    if let Some(t) = tags.as_deref() {
        state.db.set_tags(&id, t).map_err(|e| e.to_string())?;
    }
    if let Some(m) = mode.as_deref() {
        state.db.set_mode(&id, m).map_err(|e| e.to_string())?;
    }
    let after = state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or("unknown thread")?;
    // A change in the middle of a conversation is marked where it happened (round 2, card 12).
    if after.provider == before.provider && state.db.user_messages(&id).unwrap_or(0) > 0 {
        if let Some(text) = setup_change(&before, &after) {
            state.runtime.append_item(&id, &last_turn(&state, &id), ItemKind::Notice, json!({ "text": text, "marker": "setup" }));
        }
    }
    // What the user picks here is what the next new thread starts with (round 2, card 03).
    if provider.is_some() || model.is_some() || effort.is_some() || mode.is_some() {
        remember(&state, |st| {
            if provider.is_some() {
                st.provider = after.provider.clone();
            }
            if let Some(m) = model.as_deref().filter(|_| !after.auto_model) {
                st.model.insert(after.provider.clone(), m.trim().to_string());
            }
            if let Some(e) = effort.as_deref() {
                st.effort.insert(after.provider.clone(), e.trim().to_string());
            }
            if let Some(m) = mode.as_deref() {
                st.mode = m.to_string();
            }
        });
    }
    let new_mode = mode.as_deref().filter(|m| *m != before.mode);
    let new_model = model.as_deref().map(str::trim).filter(|m| *m != before.model.trim());
    // Effort cannot switch live: a process started with the old one must not
    // count as started with the new key.
    let effort_changed = effort.as_deref().map(str::trim).is_some_and(|e| e != before.effort.trim()) || fast.is_some_and(|f| f != before.fast);
    if (new_mode.is_some() || new_model.is_some()) && !effort_changed {
        let settings = lock(&state.settings).clone();
        let model_value = new_model.map(|_| effective_model(&after, &settings));
        state.runtime.reconfigure(&id, &plan_key(&after, &settings), new_mode, model_value.as_deref());
    }
    Ok(after)
}

// ── The sidebar (card 7) ──

/// Pin, reorder, settle, un-settle, snooze or wake a thread.
#[tauri::command(async)]
pub fn pilot_thread_arrange(app: AppHandle, state: State<'_, PilotState>, id: String, arrangement: Arrangement) -> Result<ThreadMeta, String> {
    let was = state.db.get_session(&id).map_err(|e| e.to_string())?.and_then(|m| m.settled_at);
    state.db.arrange(&id, &arrangement).map_err(|e| e.to_string())?;
    if arrangement.settled == Some(true) && was.is_none() {
        on_settled(&app, &state, &id);
    }
    state.db.get_session(&id).map_err(|e| e.to_string())?.ok_or_else(|| "unknown thread".into())
}

/// A thread settled: its project's "run on settle" actions run in its checkout.
pub fn on_settled(app: &AppHandle, state: &PilotState, id: &str) {
    let Ok(Some(meta)) = state.db.get_session(id) else {
        return;
    };
    if !Path::new(&meta.cwd).is_dir() {
        return;
    }
    let settings = lock(&state.settings).clone();
    let shell = shell::resolve(&settings.shell);
    state.drawer.run_hook(app, &settings, &shell, &meta, Hook::Settle);
}

/// A clean title from the model's answer: one line, no quotes or closing
/// period, cut at a word near [`TITLE_MAX`].
pub fn clean_title(raw: &str) -> String {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let line = line.trim_start_matches("Title:").trim().trim_matches(['"', '\'', '`', '*']).trim_end_matches('.').trim();
    title_from_prompt(line)
}

/// A fresh title from the conversation, written by a short, separate Claude
/// Code run (haiku, no session, no hooks, no MCP) — T3 Code's Regenerate
/// title. It replaces any earlier title.
#[tauri::command(async)]
pub fn pilot_thread_regenerate_title(state: State<'_, PilotState>, id: String) -> Result<String, String> {
    let (first, last) = state.db.title_material(&id).map_err(|e| e.to_string())?;
    if first.trim().is_empty() {
        return Err("nothing to name yet — send a message first".into());
    }
    let clip = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    let prompt = format!(
        "Write a short title, at most six words, for this conversation. No quotes, no closing period.\n\n\
         The user asked:\n{}\n\nThe latest answer:\n{}\n\nReply with the title only.",
        clip(&first, 2000),
        clip(&last, 1500)
    );
    let settings = lock(&state.settings).clone();
    let adapter = adapters::find(&settings, "claude").ok_or("Claude Code is not a known adapter")?;
    let exe = providers::resolve(&adapter, &settings).ok_or("Claude Code was not found")?;
    let mut cmd = providers::base_cmd(Path::new(&exe.program));
    // The conversation goes in on stdin, never on the command line (a shim's line passes through cmd.exe).
    cmd.args(&exe.prefix).args([
        "-p",
        "--model",
        "haiku",
        "--output-format",
        "text",
        "--no-session-persistence",
        "--strict-mcp-config",
        "--settings",
        r#"{"disableAllHooks":true}"#,
    ]);
    cmd.current_dir(std::env::temp_dir());
    let (ok, out, err) = providers::run_with_input(cmd, Some(prompt), std::time::Duration::from_secs(60))?;
    let title = clean_title(&out);
    if !ok || title.is_empty() {
        let why = err.lines().chain(out.lines()).map(str::trim).rfind(|l| !l.is_empty()).unwrap_or_default();
        return Err(format!("no title came back{}", if why.is_empty() { String::new() } else { format!(": {why}") }));
    }
    state.db.set_title_regenerated(&id, &title).map_err(|e| e.to_string())?;
    state.runtime.emit(&id, ThreadEvent::Title { title: title.clone() });
    Ok(title)
}

/// Models, efforts and commands the installed CLI reports — from a live
/// thread's handshake or a short discovery run, cached for five minutes.
#[tauri::command(async)]
pub fn pilot_provider_catalog(app: AppHandle, state: State<'_, PilotState>, provider: String, refresh: Option<bool>) -> Result<Catalog, String> {
    let settings = lock(&state.settings).clone();
    if !refresh.unwrap_or(false) {
        if let Some(c) = state.runtime.cached_catalog(&provider) {
            return Ok(with_custom_models(c, &settings));
        }
    }
    let cwd = contexts::general_vault(&app);
    let _ = std::fs::create_dir_all(&cwd);
    let env = agent_env(&settings, &provider, "", vec![("PATH".to_string(), qs_core::system_path::current().to_string_lossy().into_owned())]);
    if provider == "codex" {
        let adapter = adapters::find(&settings, "codex").ok_or("Codex is not a known adapter")?;
        let exe = providers::resolve(&adapter, &settings).ok_or("Codex was not found")?;
        let mut args = exe.prefix.clone();
        args.extend(settings.extra_args("codex"));
        args.extend(codex::launch_args());
        let driver = Box::new(CodexDriver::discovery(&cwd.to_string_lossy()));
        let catalog = runtime::discover(&exe.program, &args, &cwd.to_string_lossy(), &env, driver)?;
        state.runtime.store_catalog(catalog.clone());
        return Ok(with_custom_models(catalog, &settings));
    }
    let adapter = adapters::find(&settings, &provider).ok_or_else(|| format!("unknown agent '{provider}'"))?;
    match adapter.protocol() {
        Some(adapters::Protocol::PiRpc) => {
            let exe = providers::resolve(&adapter, &settings).ok_or_else(|| format!("{} was not found", adapter.label))?;
            let mut args = exe.prefix.clone();
            args.extend(["--mode".to_string(), "rpc".to_string(), "--no-session".to_string()]);
            let driver = Box::new(PiDriver::new(PiOptions { provider: static_id(&provider), label: adapter.label.clone(), ..Default::default() }));
            let catalog = runtime::discover(&exe.program, &args, &cwd.to_string_lossy(), &env, driver)?;
            state.runtime.store_catalog(catalog.clone());
            return Ok(with_custom_models(catalog, &settings));
        }
        // An ACP agent names its models when a session opens: until a thread
        // has run, the picker offers its default and the user's own ids.
        Some(adapters::Protocol::Acp) => {
            return Ok(with_custom_models(Catalog { provider: provider.clone(), ..Default::default() }, &settings));
        }
        Some(adapters::Protocol::Claude) => {}
        _ => return Err(format!("{} runs in a terminal only", adapter.label)),
    }
    let adapter = adapters::find(&settings, "claude").ok_or("Claude Code is not a known adapter")?;
    let exe = providers::resolve(&adapter, &settings).ok_or("Claude Code was not found")?;
    let mut args = exe.prefix.clone();
    args.extend(claude::discovery_args());
    let catalog = runtime::discover(&exe.program, &args, &cwd.to_string_lossy(), &env, Box::new(ClaudeDriver::new()))?;
    state.runtime.store_catalog(catalog.clone());
    Ok(with_custom_models(catalog, &settings))
}

/// Codex's subscription windows without a turn (card 18): a discovery run
/// answers `account/rateLimits/read` — for the default account or another
/// one (round 3, card 02).
pub fn codex_limits(app: &AppHandle, state: &PilotState, instance: &str) -> Result<Vec<crate::events::RateWindow>, String> {
    let settings = lock(&state.settings).clone();
    let adapter = adapters::find(&settings, "codex").ok_or("Codex is not a known adapter")?;
    let exe = providers::resolve(&adapter, &settings).ok_or("Codex is not installed")?;
    let cwd = contexts::general_vault(app);
    let _ = std::fs::create_dir_all(&cwd);
    let env = agent_env(&settings, "codex", instance, vec![("PATH".to_string(), qs_core::system_path::current().to_string_lossy().into_owned())]);
    let mut args = exe.prefix.clone();
    args.extend(settings.extra_args("codex"));
    args.extend(codex::launch_args());
    let driver = Box::new(CodexDriver::discovery(&cwd.to_string_lossy()));
    runtime::probe_limits(&exe.program, &args, &cwd.to_string_lossy(), &env, driver)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_names_a_session_folder_after_the_path() {
        assert_eq!(claude_project_dir("C:\\Projects\\QuantSuite"), "C--Projects-QuantSuite");
        assert_eq!(claude_project_dir("C:/Users/root/.quantsuite/hello world qa"), "C--Users-root--quantsuite-hello-world-qa");
        assert_eq!(claude_project_dir("/home/u/my.app"), "-home-u-my-app");
    }

    #[test]
    fn only_a_quiet_general_thread_moves_into_a_project() {
        let general = test_meta();
        assert_eq!(move_refusal(&general, false, false), None);
        assert!(move_refusal(&general, true, false).is_some_and(|w| w.contains("finish")));
        assert!(move_refusal(&general, false, true).is_some_and(|w| w.contains("terminal")));
        let project = crate::db::ThreadMeta { context_id: "core:workspace:abc".into(), ..test_meta() };
        assert!(move_refusal(&project, false, false).is_some_and(|w| w.contains("General")));
        let side = crate::db::ThreadMeta { parent_id: Some("main".into()), ..test_meta() };
        assert!(move_refusal(&side, false, false).is_some_and(|w| w.contains("main thread")));
        let wt = crate::db::ThreadMeta { worktree_path: Some("C:/wt".into()), ..test_meta() };
        assert!(move_refusal(&wt, false, false).is_some_and(|w| w.contains("worktree")));
    }

    #[test]
    fn titles_come_from_the_first_meaningful_line() {
        assert_eq!(title_from_prompt("\n# Fix the login bug\nmore"), "Fix the login bug");
        let long = "Please refactor the whole settings module so that every section loads lazily and keeps its state";
        let t = title_from_prompt(long);
        assert!(t.ends_with('…'));
        assert!(t.chars().count() <= TITLE_MAX + 1);
        assert!(!t.contains("  "));
        assert_eq!(title_from_prompt("   "), "");
        assert_eq!(title_from_prompt("hey, can you fix the login bug?"), "Fix the login bug?");
        assert_eq!(title_from_prompt("Bitte kannst du die Tabelle sortieren"), "Die Tabelle sortieren");
        assert_eq!(title_from_prompt("please"), "Please", "a lone filler word stays");
        assert_eq!(title_from_prompt("solve x"), "Solve x", "only whole filler words go");
    }

    #[test]
    fn turn_labels_read_as_number_and_prompt() {
        assert_eq!(turn_label(3, "Make it\n  friendlier"), "Turn 3 · Make it friendlier");
        assert_eq!(turn_label(1, "Use \u{2068}README.md\u{2069} here"), "Turn 1 · Use README.md here");
        assert_eq!(turn_label(2, "  "), "Turn 2");
        let long = turn_label(4, &"word ".repeat(30));
        assert!(long.ends_with('…') && long.chars().count() == "Turn 4 · ".chars().count() + 49);
    }

    #[test]
    fn async_answers_become_one_message() {
        let questions = json!([{ "question": "Keep the old API?" }, { "question": "Which name?" }, { "question": "Skipped?" }]);
        let mut answers = serde_json::Map::new();
        answers.insert("Keep the old API?".into(), json!("No"));
        answers.insert("Which name?".into(), json!("fetch_all"));
        assert_eq!(answers_text(&questions, &answers), "Keep the old API? → No\nWhich name? → fetch_all");
    }

    #[test]
    fn regenerated_titles_are_cleaned() {
        assert_eq!(clean_title("\"Lazy settings sections.\"\n"), "Lazy settings sections");
        assert_eq!(clean_title("Title: Fix the login bug"), "Fix the login bug");
        assert_eq!(clean_title("\n\n**Provider page plan**"), "Provider page plan");
    }

    #[test]
    fn answer_files_become_references_only_for_saved_non_secret_answers() {
        let dir = std::env::temp_dir().join(format!("qp-answer-files-{}", uuid::Uuid::new_v4()));
        let root = dir.join("attachments").join("th");
        std::fs::create_dir_all(&root).unwrap();
        let shot = root.join("a1-shot.png");
        let notes = root.join("b2-notes.txt");
        std::fs::write(&shot, b"png").unwrap();
        std::fs::write(&notes, b"hello").unwrap();
        let outside = dir.join("elsewhere.txt");
        std::fs::write(&outside, b"x").unwrap();
        let questions = json!([
            { "question": "Which screen?", "options": [{ "label": "Login" }] },
            { "question": "Anything else?" },
            { "question": "Token?", "isSecret": true },
            { "question": "Pick one", "options": [{ "label": "A" }], "isOther": false }
        ]);
        let file = |kind: &str, name: &str, path: &Path| json!({ "kind": kind, "name": name, "path": path.to_string_lossy() });
        let mut answers = serde_json::Map::new();
        answers.insert("Which screen?".into(), json!("Login"));
        answers.insert("Anything else?".into(), json!(""));
        let mut files = serde_json::Map::new();
        files.insert("Which screen?".into(), json!([file("image", "shot.png", &shot)]));
        files.insert("Anything else?".into(), json!([file("file", "notes.txt", &notes)]));
        let out = fold_answer_files(&questions, answers.clone(), &files, &root).unwrap();
        let a = out["Which screen?"].as_str().unwrap();
        assert!(a.starts_with("Login\n\nFiles the user attached to this answer"), "{a}");
        assert!(a.contains(&format!("- shot.png (image): {}", shot.to_string_lossy())), "{a}");
        let b = out["Anything else?"].as_str().unwrap();
        assert!(b.starts_with("Files the user attached") && b.contains("- notes.txt (file): "), "an answer of only a file: {b}");

        let refuse = |q: &str, f: Value| {
            let mut files = serde_json::Map::new();
            files.insert(q.into(), f);
            fold_answer_files(&questions, answers.clone(), &files, &root).unwrap_err()
        };
        assert_eq!(refuse("Token?", json!([file("image", "shot.png", &shot)])), "A secret answer cannot carry files.");
        assert!(refuse("Pick one", json!([file("image", "shot.png", &shot)])).contains("takes only its options"));
        assert!(refuse("Elsewhere?", json!([])).contains("is not a question of this request"));
        assert!(refuse("Anything else?", json!([file("file", "elsewhere.txt", &outside)])).contains("not a saved attachment of this thread"));
        assert!(refuse("Anything else?", json!([file("file", "gone.txt", &root.join("gone.txt"))])).contains("no longer available"));
        assert!(refuse("Anything else?", json!([file("folder", "src", &root)])).contains("only images and files"));
        let many: Vec<Value> = (0..11).map(|_| file("image", "shot.png", &shot)).collect();
        assert!(refuse("Anything else?", json!(many)).contains("At most 10 files"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round 2, card 12: a mid-thread change is named in the timeline.
    #[test]
    fn a_setup_change_reads_as_a_marker() {
        let base = crate::db::ThreadMeta { model: "sonnet".into(), effort: "high".into(), ..test_meta() };
        let after = crate::db::ThreadMeta { model: "opus".into(), effort: String::new(), fast: true, ..base.clone() };
        assert_eq!(setup_change(&base, &after).as_deref(), Some("Model: sonnet → opus · Effort: high → default · Fast mode on"));
        assert_eq!(setup_change(&base, &base), None);
        // Round 4, card 5: Auto on and off are marked; Auto's own picks are not setup changes.
        let on = crate::db::ThreadMeta { auto_model: true, ..base.clone() };
        assert_eq!(setup_change(&base, &on).as_deref(), Some("Auto on"));
        let by_hand = crate::db::ThreadMeta { model: "opus".into(), auto_model: false, ..on.clone() };
        assert_eq!(setup_change(&on, &by_hand).as_deref(), Some("Model: sonnet → opus · Auto off"));
    }

    /// Round 2, card 12: one repair per failure, never a second in a row.
    #[test]
    fn a_failed_check_queues_one_repair() {
        let failed = vec![("Tests".to_string(), "npm test".to_string(), (1..=100).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n"))];
        let (text, repair) = check_outcome(&failed, false);
        assert_eq!(text, "Project check \"Tests\" failed — one repair is queued.");
        let repair = repair.unwrap();
        assert!(repair.contains("`npm test`") && repair.contains("line 100") && !repair.contains("line 40\n"), "the last 60 lines");
        let (text, repair) = check_outcome(&failed, true);
        assert!(text.contains("still fails") && repair.is_none());
        assert_eq!(check_outcome(&[], true), ("Project checks passed.".to_string(), None));
    }

    fn test_meta() -> crate::db::ThreadMeta {
        crate::db::ThreadMeta {
            id: "t".into(), provider: "claude".into(), provider_session_id: None, title: String::new(), context_id: "general".into(),
            context_name: "General".into(), cwd: ".".into(), model: String::new(), mode: "full".into(), created_at: 0, updated_at: 0,
            cost_usd: 0.0, input_tokens: 0, output_tokens: 0, last_error: None, kind: "chat".into(), effort: String::new(),
            title_source: "auto".into(), fast: false, auto_model: false, notice: None, tags: Vec::new(), instance: String::new(), parent_id: None, state: "idle".into(), context_tokens: None,
            context_window: None, last_activity_at: 0, pinned: false, sort_key: 0.0, settled_at: None, snoozed_until: None,
            auto_settle: true, workspace_mode: "local".into(), base_branch: String::new(), branch: String::new(), worktree_path: None,
        }
    }
}
