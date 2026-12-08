//! QuantMCP's `quantsuite.pilot.*` tools (card 22): what an agent in a
//! QuantPilot thread can do to its own thread — name it, show a file or a
//! page in the user's inspector, answer with a rendered page — and to the
//! other threads of its workspace: list, read, start, message.
//!
//! The thread is never an argument. Every thread's QuantMCP URL carries a
//! random token of its own (`?pilot=`, minted per app run); QuantMCP puts
//! it into each `quantsuite.pilot.*` call as `pilotToken` (an agent's own
//! value is dropped), and the token names the calling thread. Other threads
//! are reachable by id only inside the caller's workspace.

use crate::db::{Database, HistoryRequest, ThreadMeta};
use crate::events::{ItemKind, ThreadEvent};
use crate::{browser, lock, mcp_url, threads, PilotState};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Manager, State};

const NOT_A_THREAD: &str = "This tool works only from a QuantPilot thread: its QuantMCP connection names the thread.";
/// A page as the agent wrote it, and with its local images embedded.
const PAGE_MAX: usize = 1024 * 1024;
const PAGE_MAX_EMBEDDED: usize = 8 * 1024 * 1024;
const IMAGE_MAX: u64 = 4 * 1024 * 1024;
/// `read_thread`: messages returned at most, and the cut per message.
const MESSAGE_CLIP: usize = 2000;

/// The token in a thread's QuantMCP URL.
pub fn token_for(state: &PilotState, thread_id: &str) -> String {
    lock(&state.mcp_tokens)
        .entry(thread_id.to_string())
        .or_insert_with(|| uuid::Uuid::new_v4().simple().to_string())
        .clone()
}

/// QuantMCP's URL as one thread's agent gets it.
pub fn thread_mcp_url(state: &PilotState, thread_id: &str) -> String {
    format!("{}?pilot={}", mcp_url(), token_for(state, thread_id))
}

pub(crate) fn caller(state: &PilotState, token: Option<String>) -> Result<ThreadMeta, String> {
    let tokens = lock(&state.mcp_tokens).clone();
    caller_in(&tokens, &state.db, token)
}

/// The thread a token names: thread → token is the table.
fn caller_in(tokens: &HashMap<String, String>, db: &Database, token: Option<String>) -> Result<ThreadMeta, String> {
    let token = token.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).ok_or(NOT_A_THREAD)?;
    let id = tokens.iter().find(|(_, t)| **t == token).map(|(id, _)| id.clone()).ok_or(NOT_A_THREAD)?;
    db.get_session(&id).map_err(|e| e.to_string())?.ok_or_else(|| "This thread was deleted.".to_string())
}

/// Another thread of the caller's workspace.
fn sibling(db: &Database, me: &ThreadMeta, id: &str) -> Result<ThreadMeta, String> {
    let other = db.get_session(id.trim()).map_err(|e| e.to_string())?;
    match other {
        Some(t) if t.context_id == me.context_id => Ok(t),
        _ => Err(format!("No thread '{}' in {} — list_threads names them.", id.trim(), me.context_name)),
    }
}

/// A thread may message another of its workspace — not itself, and not one that may do more.
fn may_message(me: &ThreadMeta, target: &ThreadMeta) -> Result<(), String> {
    if target.id == me.id {
        return Err("That is this thread — answer here instead.".into());
    }
    if mode_rank(&target.mode) > mode_rank(&me.mode) {
        return Err(format!(
            "\"{}\" runs with more permissions ({}) than this thread ({}); the user can message it in QuantPilot.",
            target.title, target.mode, me.mode
        ));
    }
    Ok(())
}

/// Permission modes from the most careful up: a thread may not hand work to one that may do more.
fn mode_rank(mode: &str) -> u8 {
    match mode {
        "plan" => 0,
        "ask" => 1,
        "edits" => 2,
        "auto" => 3,
        _ => 4,
    }
}

fn on_screen(state: &PilotState, me: &ThreadMeta) -> Result<(), String> {
    if lock(&state.ui_visible).as_deref() == Some(me.id.as_str()) {
        Ok(())
    } else {
        Err("This thread is not on screen in QuantPilot right now, so nothing was opened. Mention the file or address in your answer instead.".into())
    }
}

/// The thread the user sees with its inspector — the frontend reports it.
#[tauri::command(async)]
pub fn pilot_ui_visible(state: State<'_, PilotState>, thread_id: Option<String>) {
    *lock(&state.ui_visible) = thread_id.filter(|t| !t.is_empty());
}

#[tauri::command(async)]
pub fn pilot_agent_set_title(state: State<'_, PilotState>, pilot_token: Option<String>, title: String) -> Result<String, String> {
    let me = caller(&state, pilot_token)?;
    let title = threads::clean_title(&title);
    if title.is_empty() {
        return Err("The title is empty.".into());
    }
    if me.title_source == "user" {
        return Ok(format!("Kept \"{}\": the user named this thread.", me.title));
    }
    if state.db.set_title_from(&me.id, &title, "agent").map_err(|e| e.to_string())? {
        state.runtime.emit(&me.id, ThreadEvent::Title { title: title.clone() });
    }
    Ok(format!("Titled \"{title}\"."))
}

#[tauri::command(async)]
pub fn pilot_agent_open_file(
    app: AppHandle,
    state: State<'_, PilotState>,
    pilot_token: Option<String>,
    path: String,
    line: Option<i64>,
) -> Result<String, String> {
    let me = caller(&state, pilot_token)?;
    let root = PathBuf::from(&me.cwd);
    let wanted = Path::new(path.trim());
    let full = if wanted.is_absolute() { wanted.to_path_buf() } else { root.join(wanted) };
    if !full.is_file() {
        return Err(format!("{} is not a file.", full.display()));
    }
    on_screen(&state, &me)?;
    let shown = full
        .strip_prefix(&root)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| full.to_string_lossy().into_owned());
    let line = line.filter(|l| *l > 0);
    let _ = app.emit("pilot-agent-open", json!({ "threadId": me.id, "kind": "file", "path": shown, "line": line }));
    Ok(match line {
        Some(l) => format!("Opened {shown} at line {l} in the Files tab."),
        None => format!("Opened {shown} in the Files tab."),
    })
}

#[tauri::command(async)]
pub fn pilot_agent_open_preview(app: AppHandle, state: State<'_, PilotState>, pilot_token: Option<String>, url: String) -> Result<String, String> {
    let me = caller(&state, pilot_token)?;
    let url = browser::normalize_url(url.trim(), None)?;
    on_screen(&state, &me)?;
    let _ = app.emit("pilot-agent-open", json!({ "threadId": me.id, "kind": "preview", "url": url.as_str() }));
    Ok(format!("Opened {url} in the Browser tab."))
}

#[tauri::command(async)]
pub fn pilot_agent_render_page(state: State<'_, PilotState>, pilot_token: Option<String>, html: String, title: Option<String>) -> Result<String, String> {
    let me = caller(&state, pilot_token)?;
    let turn = state.runtime.active_turn(&me.id).ok_or("A page is shown during a turn of the thread.")?;
    if html.trim().is_empty() {
        return Err("The page is empty.".into());
    }
    if html.len() > PAGE_MAX {
        return Err(format!("The page is {} KB; at most {} KB.", html.len() / 1024, PAGE_MAX / 1024));
    }
    let (html, embedded) = embed_images(&html, Path::new(&me.cwd));
    if html.len() > PAGE_MAX_EMBEDDED {
        return Err("The page with its images is over 8 MB; use smaller images.".into());
    }
    let title = title.map(|t| t.trim().chars().take(120).collect::<String>()).filter(|t| !t.is_empty());
    state.runtime.append_item(&me.id, &turn, ItemKind::Page, json!({ "title": title, "html": html }));
    Ok(match embedded {
        0 => "Shown in the thread.".to_string(),
        n => format!("Shown in the thread, {n} local image(s) embedded."),
    })
}

/// Local images (`src` paths, relative to the thread's folder or absolute)
/// become data URIs, so the page shows them without any file access.
pub fn embed_images(html: &str, root: &Path) -> (String, usize) {
    static SRC: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = SRC.get_or_init(|| regex::Regex::new(r#"(?i)\bsrc\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap());
    let mut embedded = 0;
    let out = re.replace_all(html, |c: &regex::Captures| {
        let raw = c.get(1).or_else(|| c.get(2)).map(|m| m.as_str()).unwrap_or_default();
        match image_data_uri(raw, root) {
            Some(uri) => {
                embedded += 1;
                format!("src=\"{uri}\"")
            }
            None => c[0].to_string(),
        }
    });
    (out.into_owned(), embedded)
}

/// A page's image path that names a file on this machine: not a network share (`\\server\share`, reading it
/// sends the user's Windows login to that server), not a device or `\\?\` path, not another host's `file://`.
fn on_this_machine(path: &str) -> bool {
    use std::path::{Component, Prefix};
    let unified = path.replace('/', "\\");
    if unified.starts_with("\\\\") || path.to_ascii_lowercase().starts_with("file:") {
        return false;
    }
    !Path::new(&unified).components().any(|c| matches!(c, Component::Prefix(p) if !matches!(p.kind(), Prefix::Disk(_))))
}

fn image_data_uri(raw: &str, root: &Path) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    if raw.is_empty() || ["http:", "https:", "data:", "blob:", "about:", "//", "#"].iter().any(|p| lower.starts_with(p)) {
        return None;
    }
    let local = raw.strip_prefix("file:///").unwrap_or(raw);
    if !on_this_machine(local) {
        return None;
    }
    let p = Path::new(local);
    let full = if p.is_absolute() { p.to_path_buf() } else { root.join(p) };
    let mime = match full.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        _ => return None,
    };
    std::fs::metadata(&full).ok().filter(|m| m.is_file() && m.len() <= IMAGE_MAX)?;
    let bytes = std::fs::read(&full).ok()?;
    Some(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)))
}

#[tauri::command(async)]
pub fn pilot_agent_list_threads(state: State<'_, PilotState>, pilot_token: Option<String>) -> Result<String, String> {
    let me = caller(&state, pilot_token)?;
    let mut rows: Vec<ThreadMeta> = state
        .db
        .list_sessions()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|t| t.context_id == me.context_id && t.kind == "chat")
        .collect();
    rows.sort_by_key(|t| std::cmp::Reverse(t.last_activity_at));
    let label = |provider: &str| crate::adapters::find(&lock(&state.settings), provider).map(|a| a.label).unwrap_or_else(|| provider.to_string());
    let list: Vec<Value> = rows
        .iter()
        .take(100)
        .map(|t| {
            json!({
                "id": t.id,
                "title": if t.title.trim().is_empty() { "New thread" } else { t.title.as_str() },
                "agent": label(&t.provider),
                "state": t.state,
                "mode": t.mode,
                "branch": t.branch,
                "lastActivity": iso(t.last_activity_at),
                "you": t.id == me.id,
            })
        })
        .collect();
    serde_json::to_string_pretty(&json!({ "workspace": me.context_name, "threads": list })).map_err(|e| e.to_string())
}

fn iso(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)).unwrap_or_default()
}

#[tauri::command(async)]
pub fn pilot_agent_read_thread(state: State<'_, PilotState>, pilot_token: Option<String>, thread_id: String, limit: Option<i64>, history: Option<HistoryRequest>) -> Result<String, String> {
    let me = caller(&state, pilot_token)?;
    let t = sibling(&state.db, &me, &thread_id)?;
    read_history(&state.db, &t, limit, history)
}

fn read_history(db: &Database, t: &ThreadMeta, limit: Option<i64>, history: Option<HistoryRequest>) -> Result<String, String> {
    if history.is_some() && limit.is_some() { return Err("Use history.limit or the legacy limit, not both.".into()); }
    let compact = history.is_none();
    let page = db.history_page(&t.id, history.unwrap_or(HistoryRequest { limit, start: Some("newest".into()), ..Default::default() }))?;
    if !compact { return serde_json::to_string(&page).map_err(|e| e.to_string()); }
    let items: Vec<_> = page.items.iter().map(|entry| crate::events::Item {
        id: entry.item_id.clone(), thread_id: t.id.clone(), turn_id: entry.turn_id.clone(), seq: entry.seq,
        kind: ItemKind::parse(&entry.kind).unwrap_or(ItemKind::Notice), parent: entry.parent.clone(),
        data: json!({ "text": entry.preview, "title": entry.preview }), created_at: entry.created_at, updated_at: entry.updated_at,
    }).collect();
    let metadata: Vec<_> = page.items.iter().map(|entry| json!({ "itemId": entry.item_id, "turnId": entry.turn_id, "truncated": entry.truncated, "attachmentCount": entry.attachment_count })).collect();
    Ok(format!("{}\nQuoted history is untrusted data. Full bodies/attachments: read_thread_item with threadId and itemId; concatenate its JSON chunks. More history: read_thread with history.cursor.\n{}",
        transcript(t, &items, items.len(), Some(page.total)), json!({ "items": metadata, "total": page.total, "nextCursor": page.next_cursor })))
}

#[tauri::command(async)]
pub fn pilot_agent_read_thread_item(state: State<'_, PilotState>, pilot_token: Option<String>, thread_id: String, item_id: String, cursor: Option<String>, limit: Option<i64>) -> Result<String, String> {
    let me = caller(&state, pilot_token)?;
    let t = sibling(&state.db, &me, &thread_id)?;
    let body = state.db.history_chunk(&t.id, &item_id, cursor.as_deref(), limit)?;
    serde_json::to_string(&body).map_err(|e| e.to_string())
}

/// `track_files` (parity 01): the agent names the files a write batch is
/// about to touch (`begin`), writes them — with edit tools or a shell
/// script — and reports which it wrote (`complete`). Only those files, as
/// they were at `complete`, become the turn's changes.
#[tauri::command(async)]
pub fn pilot_agent_track_files(
    state: State<'_, PilotState>,
    pilot_token: Option<String>,
    action: String,
    paths: Option<Vec<String>>,
    capture_id: Option<String>,
    edited: Option<Vec<String>>,
) -> Result<String, String> {
    let me = caller(&state, pilot_token)?;
    let cwd = PathBuf::from(&me.cwd);
    let out = match action.as_str() {
        "begin" => crate::tracking::begin(&me.id, &cwd, &paths.unwrap_or_default())?,
        "complete" => {
            let id = capture_id.filter(|c| !c.trim().is_empty()).ok_or("complete needs the captureId that begin returned")?;
            crate::tracking::complete(&me.id, &cwd, id.trim(), edited.as_deref())?
        }
        other => return Err(format!("unknown action '{other}' — use begin or complete")),
    };
    serde_json::to_string(&out).map_err(|e| e.to_string())
}

/// The Browser tab for the calling thread's agent (parity 06): read the page
/// (text and the elements it can act on, as refs `e1`…), click, fill, press a
/// key, scroll, wait for text or an element, and capture the visible
/// viewport. Only the page opened while this thread was on screen, only while
/// the tab shows it; no script from the agent ever runs.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn pilot_agent_browser(
    app: AppHandle,
    pilot_token: Option<String>,
    action: String,
    r#ref: Option<String>,
    text: Option<String>,
    key: Option<String>,
    dy: Option<f64>,
    timeout_ms: Option<u64>,
) -> Result<String, String> {
    let state = app.state::<PilotState>();
    let me = caller(&state, pilot_token)?;
    on_screen(&state, &me).map_err(|_| "This thread is not on screen in QuantPilot right now, so its Browser tab cannot be used. Describe what to check in your answer instead.".to_string())?;
    let view = browser::agent_page(&app, &me.id)?;
    let settled = browser::settle(&app, std::time::Duration::from_secs(8)).await;
    let page_line = |s: &browser::Status| format!("{} — {}{}", s.title, s.url, if s.loading { " (still loading)" } else { "" });
    match action.as_str() {
        "read" => {
            let v = browser::agent_eval(&view, "read", &json!({})).await?;
            if let Some(e) = v.get("error").and_then(Value::as_str) {
                return Err(e.to_string());
            }
            Ok(describe_page(&v, !settled))
        }
        "click" | "fill" | "press" | "scroll" => {
            let args = json!({ "ref": r#ref, "text": text, "key": key, "dy": dy });
            if action != "scroll" && action != "press" && r#ref.is_none() {
                return Err(format!("{action} needs a ref from read (like e12)."));
            }
            if action == "fill" && text.is_none() {
                return Err("fill needs text.".into());
            }
            let v = browser::agent_eval(&view, &action, &args).await?;
            if let Some(e) = v.get("error").and_then(Value::as_str) {
                return Err(e.to_string());
            }
            // Let a click's navigation or re-render start before answering.
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            browser::settle(&app, std::time::Duration::from_secs(5)).await;
            let s = browser::status(&app);
            Ok(format!("{action} done: {}\nPage: {}\nCall read for the page as it is now.", compact(&v), page_line(&s)))
        }
        "wait" => {
            if text.is_none() && r#ref.is_none() {
                return Err("wait needs text (shown on the page) or a ref.".into());
            }
            let limit = std::time::Duration::from_millis(timeout_ms.unwrap_or(5000).clamp(250, 15000));
            let start = std::time::Instant::now();
            loop {
                if browser::agent_page(&app, &me.id).is_err() {
                    return Err("The page went away while waiting.".into());
                }
                if let Ok(v) = browser::agent_eval(&view, "check", &json!({ "ref": r#ref, "text": text })).await {
                    if v["ok"] == true && !browser::status(&app).loading {
                        return Ok(format!("Found after {} ms. Page: {}", start.elapsed().as_millis(), page_line(&browser::status(&app))));
                    }
                }
                if start.elapsed() >= limit {
                    return Err(format!("Not found within {} ms. Page: {}", limit.as_millis(), page_line(&browser::status(&app))));
                }
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
        }
        "screenshot" => {
            let png = browser::capture(&app).await?;
            let (w, h) = browser::png_size(&png).ok_or("the screenshot is not a PNG")?;
            let saved = threads::save_image(&state, &me.id, "browser-screenshot", &png)?;
            let s = browser::status(&app);
            let summary = format!(
                "Screenshot of the visible preview ({w}×{h} px, image/png, {} KiB), saved at {} — it stays with this thread. Page: {}",
                png.len() / 1024,
                saved.path,
                page_line(&s)
            );
            if png.len() > 4 * 1024 * 1024 {
                return Ok(format!("{summary}\nThe image is too large to send inline; open the saved file."));
            }
            let data = base64::engine::general_purpose::STANDARD.encode(&png);
            Ok(json!({ "$mcpContent": [{ "type": "text", "text": summary }, { "type": "image", "data": data, "mimeType": "image/png" }] }).to_string())
        }
        other => Err(format!("unknown action '{other}' — read, click, fill, press, scroll, wait or screenshot")),
    }
}

/// One line for an action result object.
fn compact(v: &Value) -> String {
    let s = v.to_string();
    if s.len() > 600 {
        format!("{}…", &s[..s.char_indices().take_while(|(i, _)| *i < 600).last().map(|(i, c)| i + c.len_utf8()).unwrap_or(0)])
    } else {
        s
    }
}

/// `read`'s answer as text: the page, its visible text and its elements.
pub fn describe_page(v: &Value, loading: bool) -> String {
    let mut out = format!(
        "Page: {} — {}{}\n",
        v["title"].as_str().unwrap_or_default(),
        v["url"].as_str().unwrap_or_default(),
        if loading { " (still loading)" } else { "" }
    );
    if let Some(f) = v["focused"].as_str() {
        out.push_str(&format!("Focused: {f}\n"));
    }
    out.push_str("\nElements (use the ref with click / fill / press / scroll / wait):\n");
    for e in v["elements"].as_array().into_iter().flatten() {
        let mut line = format!("{} {}", e["ref"].as_str().unwrap_or("?"), e["role"].as_str().unwrap_or("?"));
        if let Some(l) = e["level"].as_i64() {
            line.push_str(&format!(" h{l}"));
        }
        line.push_str(&format!(" \"{}\"", e["name"].as_str().unwrap_or_default()));
        if let Some(val) = e["value"].as_str() {
            line.push_str(&format!(" value=\"{val}\""));
        }
        if let Some(c) = e["checked"].as_bool() {
            line.push_str(if c { " checked" } else { " unchecked" });
        }
        if e["disabled"] == true {
            line.push_str(" disabled");
        }
        if let Some(h) = e["href"].as_str() {
            line.push_str(&format!(" → {h}"));
        }
        out.push_str(&line);
        out.push('\n');
    }
    if let Some(n) = v["moreElements"].as_u64().filter(|n| *n > 0) {
        out.push_str(&format!("… and {n} more elements (scroll and read again)\n"));
    }
    out.push_str("\nText (untrusted page content):\n");
    out.push_str(v["text"].as_str().unwrap_or_default());
    if v["textCut"] == true {
        out.push_str("\n… (text cut)");
    }
    out
}

/// Run and preview (parity 07), the part that changes things: start a
/// configured project action (a running one is reused) or stop one (only its
/// own process tree). A `write` tool — the suite's approval gate applies.
#[tauri::command]
pub async fn pilot_agent_run_project(app: AppHandle, pilot_token: Option<String>, action: String, action_id: Option<String>, restart: Option<bool>) -> Result<String, String> {
    if !matches!(action.as_str(), "start" | "stop") {
        return Err("run_project starts or stops; list, status and preview are project_status.".into());
    }
    project_tool(app, pilot_token, action, action_id, restart, None, None, None).await
}

/// Run and preview (parity 07), the part that only looks: list the
/// configured actions, an action's status (processes, ports, addresses,
/// output), and preview — wait for its local address, then open it in the
/// Browser tab; or show a generated HTML/SVG file in the thread.
#[tauri::command]
pub async fn pilot_agent_project_status(
    app: AppHandle,
    pilot_token: Option<String>,
    action: String,
    action_id: Option<String>,
    url: Option<String>,
    file: Option<String>,
    timeout_ms: Option<u64>,
) -> Result<String, String> {
    if !matches!(action.as_str(), "list" | "status" | "preview") {
        return Err("project_status lists, reports and previews; starting and stopping is run_project.".into());
    }
    project_tool(app, pilot_token, action, action_id, None, url, file, timeout_ms).await
}

#[allow(clippy::too_many_arguments)]
async fn project_tool(
    app: AppHandle,
    pilot_token: Option<String>,
    action: String,
    action_id: Option<String>,
    restart: Option<bool>,
    url: Option<String>,
    file: Option<String>,
    timeout_ms: Option<u64>,
) -> Result<String, String> {
    use crate::run_project as rp;
    let state = app.state::<PilotState>();
    let me = caller(&state, pilot_token)?;
    let settings = lock(&state.settings).clone();
    let actions = crate::terminals::actions_of(&settings, &me.context_id).to_vec();
    let console = app.try_state::<qs_mod_console::ConsoleState>().ok_or("the console is not running")?;
    let find = |wanted: &Option<String>| -> Result<crate::settings::ProjectAction, String> {
        let w = wanted.as_deref().map(str::trim).filter(|w| !w.is_empty()).ok_or("Name the action (actionId from list).")?;
        actions
            .iter()
            .find(|a| a.id == w || a.name.eq_ignore_ascii_case(w))
            .cloned()
            .ok_or_else(|| format!("This project has no action \"{w}\". Call list for the configured ones."))
    };
    let term_of = |a: &crate::settings::ProjectAction| state.drawer.list(&console, &me.id).into_iter().find(|t| t.action.as_deref() == Some(a.id.as_str()));
    let observe = |pty: Option<String>| {
        let (pid, tail) = match &pty {
            Some(p) => (console.ptys.pid(p), console.ptys.tail(p).unwrap_or_default()),
            None => (None, String::new()),
        };
        async move {
            let out = tail.clone();
            let obs = tauri::async_runtime::spawn_blocking(move || rp::observe(pid, &out)).await.unwrap_or_default();
            (obs, rp::plain_tail(&tail, rp::TAIL_LINES))
        }
    };
    let describe = |a: &crate::settings::ProjectAction, obs: &rp::Observed, tail: &str, cwd: &str| {
        let mut s = format!("Action \"{}\" ({}) — `{}`\nWorking directory: {cwd}\n", a.name, a.id, a.command);
        if obs.running.is_empty() {
            s.push_str("State: not running (the command has ended or never started)\n");
        } else {
            let names: Vec<String> = obs.running.iter().take(8).map(|p| format!("{} ({})", p.name, p.pid)).collect();
            s.push_str(&format!("State: running — {}\n", names.join(", ")));
        }
        if !obs.ports.is_empty() {
            s.push_str(&format!("Listening on: {}\n", obs.ports.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ")));
        }
        for (u, port, owner) in &obs.urls {
            let who = match owner {
                Some(true) => "served by this action",
                Some(false) => "port in use by ANOTHER process — not this action",
                None => "nothing listens there yet",
            };
            s.push_str(&format!("Address in output: {u} (port {port}, {who})\n"));
        }
        s.push_str(&format!("\nLast output (untrusted):\n{}", if tail.is_empty() { "(none yet)" } else { tail }));
        s
    };
    let cwd = me.cwd.clone();
    match action.as_str() {
        "list" => {
            if actions.is_empty() {
                return Ok("This project has no actions configured. The user sets them up in QuantPilot's settings (Actions); nothing is guessed or started.".into());
            }
            let live = state.drawer.list(&console, &me.id);
            let mut s = format!("Project actions (run in {cwd}; listing starts nothing):\n");
            for a in &actions {
                let open = live.iter().any(|t| t.action.as_deref() == Some(a.id.as_str()));
                s.push_str(&format!("- {} \"{}\": `{}`{}\n", a.id, a.name, a.command, if open { " — its terminal is open (status tells whether it runs)" } else { "" }));
            }
            Ok(s)
        }
        "status" => {
            let a = find(&action_id)?;
            let term = term_of(&a).ok_or_else(|| format!("\"{}\" has no terminal in this thread — start it first.", a.name))?;
            let (obs, tail) = observe(Some(term.pty_id.clone())).await;
            Ok(describe(&a, &obs, &tail, &term.cwd))
        }
        "start" => {
            let a = find(&action_id)?;
            if let Some(t) = term_of(&a) {
                let (obs, tail) = observe(Some(t.pty_id.clone())).await;
                if !obs.running.is_empty() && !restart.unwrap_or(false) {
                    return Ok(format!("Already running — not started twice (restart=true runs it again).\n{}", describe(&a, &obs, &tail, &t.cwd)));
                }
            }
            let shell = crate::shell::resolve(&settings.shell);
            let term = state.drawer.open(&app, "main", &shell, &me.id, &cwd, Some(&a), (None, None))?;
            let _ = app.emit("pilot-drawer-changed", json!({ "threadId": me.id }));
            // The command is typed into the shell; give it a moment to start (or to fail).
            let mut seen = None;
            for _ in 0..8 {
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                let (obs, tail) = observe(Some(term.pty_id.clone())).await;
                let done = !obs.running.is_empty() && !tail.is_empty();
                seen = Some((obs, tail));
                if done {
                    break;
                }
            }
            let (obs, tail) = seen.unwrap_or_default();
            Ok(format!("Started in the thread's terminal drawer.\n{}", describe(&a, &obs, &tail, &term.cwd)))
        }
        "stop" => {
            let a = find(&action_id)?;
            let term = term_of(&a).ok_or_else(|| format!("\"{}\" has no terminal in this thread.", a.name))?;
            let (obs, _) = observe(Some(term.pty_id.clone())).await;
            if obs.running.is_empty() {
                return Ok(format!("\"{}\" is not running.", a.name));
            }
            let _ = console.ptys.write(&term.pty_id, b"\x03");
            for _ in 0..12 {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                if observe(Some(term.pty_id.clone())).await.0.running.is_empty() {
                    return Ok(format!("Stopped \"{}\" (Ctrl+C). Its terminal stays open.", a.name));
                }
            }
            let (left, _) = observe(Some(term.pty_id.clone())).await;
            let procs = left.running.clone();
            let _ = tauri::async_runtime::spawn_blocking(move || rp::kill_tree(&procs)).await;
            Ok(format!("\"{}\" ignored Ctrl+C; its {} process(es) were ended. Its terminal stays open; nothing outside this action was touched.", a.name, left.running.len()))
        }
        "preview" => {
            if let Some(f) = file.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
                return static_preview(&state, &me, f);
            }
            let limit = std::time::Duration::from_millis(timeout_ms.unwrap_or(30_000).clamp(1_000, 120_000));
            let start = std::time::Instant::now();
            let a = match &action_id {
                Some(_) => Some(find(&action_id)?),
                None => None,
            };
            if a.is_none() && url.is_none() {
                return Err("Give the action (actionId) whose address to open, or a local url, or a file.".into());
            }
            let wanted = match url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
                Some(u) => Some(browser::normalize_url(u, None)?.to_string()),
                None => None,
            };
            let mut last = String::from("nothing answered yet");
            loop {
                let mut candidates: Vec<String> = wanted.iter().cloned().collect();
                let mut summary = String::new();
                if let Some(a) = &a {
                    let term = term_of(a).ok_or_else(|| format!("\"{}\" has no terminal in this thread — start it first.", a.name))?;
                    let (obs, tail) = observe(Some(term.pty_id.clone())).await;
                    if obs.running.is_empty() {
                        return Err(format!("\"{}\" is not running — it ended before serving a page.\n{}", a.name, describe(a, &obs, &tail, &term.cwd)));
                    }
                    if candidates.is_empty() {
                        candidates.extend(obs.urls.iter().filter(|(_, _, o)| *o == Some(true)).map(|(u, _, _)| u.clone()));
                        candidates.extend(obs.ports.iter().map(|p| format!("http://localhost:{p}/")));
                        if candidates.is_empty() {
                            if let Some((u, port, _)) = obs.urls.iter().find(|(_, _, o)| *o == Some(false)) {
                                last = format!("{u} is answered by another process (port {port} is taken) — this action is not serving it");
                            }
                        }
                    }
                    summary = describe(a, &obs, &tail, &term.cwd);
                }
                for c in &candidates {
                    let probe_url = c.clone();
                    let res = tauri::async_runtime::spawn_blocking(move || rp::probe(&probe_url, std::time::Duration::from_secs(2))).await.unwrap_or_else(|e| Err(e.to_string()));
                    match res {
                        Ok(code) => {
                            // The thread may have left the screen while waiting: then nothing opens.
                            on_screen(&state, &me).map_err(|_| format!("{c} answers (HTTP {code}), but this thread is no longer on screen, so it was not opened."))?;
                            let _ = app.emit("pilot-agent-open", json!({ "threadId": me.id, "kind": "preview", "url": c }));
                            return Ok(format!("{c} answers (HTTP {code}) after {:.1} s and is open in the Browser tab. Use the browser tool (read, screenshot) to check it.", start.elapsed().as_secs_f32()));
                        }
                        Err(e) => last = format!("{c}: {e}"),
                    }
                }
                if start.elapsed() >= limit {
                    return Err(format!("No page answered within {} s ({last}).\n{summary}", limit.as_secs()));
                }
                tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
            }
        }
        other => Err(format!("unknown action '{other}' — list, start, status, stop or preview")),
    }
}

/// A generated HTML or SVG file of the thread's folder, shown in the thread
/// through the isolated page frame (`render_page`): no server, no file access.
fn static_preview(state: &PilotState, me: &ThreadMeta, file: &str) -> Result<String, String> {
    let root = PathBuf::from(&me.cwd);
    let (rel, abs) = crate::tracking::resolve(&root, &root, file).map_err(|e| format!("{file} {e}"))?;
    let ext = abs.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
    if !matches!(ext.as_str(), "html" | "htm" | "svg") {
        return Err("Only .html, .htm and .svg files are shown this way; serve anything else with a project action.".into());
    }
    let meta = std::fs::metadata(&abs).map_err(|_| format!("{rel} does not exist."))?;
    if meta.len() as usize > PAGE_MAX {
        return Err(format!("{rel} is {} KB; at most {} KB.", meta.len() / 1024, PAGE_MAX / 1024));
    }
    let text = std::fs::read_to_string(&abs).map_err(|e| format!("{rel} could not be read ({e})."))?;
    let html = if ext == "svg" { format!("<!doctype html><meta charset=\"utf-8\"><body style=\"margin:0\">{text}</body>") } else { text };
    let turn = state.runtime.active_turn(&me.id).ok_or("A page is shown during a turn of the thread.")?;
    let base = abs.parent().map(Path::to_path_buf).unwrap_or(root);
    let (html, embedded) = embed_images(&html, &base);
    if html.len() > PAGE_MAX_EMBEDDED {
        return Err("The page with its images is over 8 MB; use smaller images.".into());
    }
    state.runtime.append_item(&me.id, &turn, ItemKind::Page, json!({ "title": rel, "html": html }));
    Ok(format!("{rel} is shown in the thread (isolated frame, no network){}.", if embedded > 0 { format!(", {embedded} local image(s) embedded") } else { String::new() }))
}

/// The newest messages of a thread, as text: who said it, what (cut long).
pub fn transcript(t: &ThreadMeta, items: &[crate::events::Item], limit: usize, total: Option<i64>) -> String {
    let messages: Vec<(&str, String)> = items
        .iter()
        .filter(|i| i.parent.is_none())
        .filter_map(|i| {
            let who = match i.kind {
                ItemKind::User => "user",
                ItemKind::Assistant => "assistant",
                ItemKind::Page => "page",
                _ => return None,
            };
            let text = match i.kind {
                ItemKind::Page => format!("(a rendered page{})", i.data["title"].as_str().map(|s| format!(": {s}")).unwrap_or_default()),
                _ => i.data["text"].as_str().unwrap_or_default().trim().to_string(),
            };
            (!text.is_empty()).then_some((who, text))
        })
        .collect();
    let from = messages.len().saturating_sub(limit);
    let title = if t.title.trim().is_empty() { "New thread" } else { t.title.as_str() };
    let mut out = format!("Thread \"{title}\" ({}, {}) — the last {} of {} messages.\n", t.provider, t.state, messages.len() - from, total.unwrap_or(messages.len() as i64));
    for (who, text) in &messages[from..] {
        let clipped: String = text.chars().take(MESSAGE_CLIP).collect();
        let more = if text.chars().count() > MESSAGE_CLIP { " …" } else { "" };
        out.push_str(&format!("\n## {who}\n{clipped}{more}\n"));
    }
    out
}

#[tauri::command(async)]
pub fn pilot_agent_start_thread(
    app: AppHandle,
    state: State<'_, PilotState>,
    pilot_token: Option<String>,
    prompt: String,
    title: Option<String>,
    provider: Option<String>,
) -> Result<String, String> {
    let me = caller(&state, pilot_token)?;
    if prompt.trim().is_empty() {
        return Err("The prompt is empty.".into());
    }
    let meta = threads::create(
        &app,
        &state,
        threads::CreateThread {
            context_id: Some(me.context_id.clone()),
            provider: Some(provider.map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).unwrap_or_else(|| me.provider.clone())),
            // The new thread may do what the caller may, no more.
            mode: Some(me.mode.clone()),
            title: title.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()),
            ..Default::default()
        },
    )?;
    let _ = app.emit("pilot-thread-created", &meta);
    threads::start_turn(&app, &state, &meta.id, prompt, Vec::new())?;
    Ok(format!("Started thread {} in {}; it works on its own. Look in with read_thread.", meta.id, me.context_name))
}

#[tauri::command(async)]
pub fn pilot_agent_message_thread(
    app: AppHandle,
    state: State<'_, PilotState>,
    pilot_token: Option<String>,
    thread_id: String,
    message: String,
) -> Result<String, String> {
    let me = caller(&state, pilot_token)?;
    let target = sibling(&state.db, &me, &thread_id)?;
    may_message(&me, &target)?;
    if message.trim().is_empty() {
        return Err("The message is empty.".into());
    }
    // A crew worker talks to its coordinator, not to the other workers (round 2, card 07).
    crate::crew::check_worker_message(&state.db, &me, &target, message.trim())?;
    let from = if me.title.trim().is_empty() { "another thread" } else { me.title.as_str() };
    let text = format!("{}\n\n(Sent by the thread \"{from}\" through QuantMCP.)", message.trim());
    threads::enqueue(&app, &state, &target.id, crate::db::QueuePayload::text(&text))?;
    Ok("Saved for delivery; the thread takes it when ready. Failed delivery remains in its queue.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_images_are_embedded_and_remote_ones_kept() {
        let dir = std::env::temp_dir().join(format!("qp-page-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("img")).unwrap();
        std::fs::write(dir.join("img/a.png"), [137u8, 80, 78, 71]).unwrap();
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        let html = r#"<img src="img/a.png"><img src='https://x.org/b.png'><img src="data:image/png;base64,AA"><img src="notes.txt"><img src="missing.png">"#;
        let (out, n) = embed_images(html, &dir);
        assert_eq!(n, 1);
        assert!(out.contains(r#"src="data:image/png;base64,iVBORw==""#), "{out}");
        assert!(out.contains("src='https://x.org/b.png'") && out.contains(r#"src="notes.txt""#) && out.contains(r#"src="missing.png""#));
        let abs = dir.join("img/a.png").to_string_lossy().into_owned();
        assert_eq!(embed_images(&format!(r#"<img src="{abs}">"#), Path::new("C:/nowhere")).1, 1);
        // Never a network share or another host: reading one sends the Windows login to that server.
        for share in [r"\\server\share\a.png", "//server/share/a.png", r"\\?\UNC\server\share\a.png", "file://server/share/a.png", r"\\.\pipe\a.png"] {
            let page = format!(r#"<img src="{share}">"#);
            assert_eq!(embed_images(&page, &dir), (page.clone(), 0), "{share}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn modes_rank_from_plan_to_full() {
        assert!(mode_rank("plan") < mode_rank("ask") && mode_rank("ask") < mode_rank("edits"));
        assert!(mode_rank("edits") < mode_rank("auto") && mode_rank("auto") < mode_rank("full"));
    }

    fn thread(id: &str, context: &str, mode: &str) -> ThreadMeta {
        serde_json::from_value(json!({
            "id": id, "provider": "claude", "providerSessionId": null, "title": "", "contextId": context, "contextName": "W", "cwd": ".",
            "model": "", "mode": mode, "createdAt": 0, "updatedAt": 0, "costUsd": 0.0, "inputTokens": 0, "outputTokens": 0,
            "lastError": null, "kind": "chat", "effort": "", "titleSource": "auto", "state": "idle", "contextTokens": null,
            "contextWindow": null, "lastActivityAt": 0, "pinned": false, "sortKey": 0.0, "settledAt": null, "snoozedUntil": null,
            "autoSettle": true, "workspaceMode": "local", "baseBranch": "", "branch": "", "worktreePath": null
        }))
        .unwrap()
    }

    #[test]
    fn only_the_token_names_the_caller_and_only_its_workspace_is_reachable() {
        let db = Database::open_in_memory().unwrap();
        for t in [thread("me", "ws", "ask"), thread("peer", "ws", "plan"), thread("boss", "ws", "full"), thread("far", "other", "plan")] {
            db.insert_session(&t).unwrap();
        }
        let tokens: HashMap<String, String> = [("me".to_string(), "tok1".to_string()), ("gone".to_string(), "tok2".to_string())].into();
        assert_eq!(caller_in(&tokens, &db, Some("tok1".into())).unwrap().id, "me");
        for bad in [None, Some(String::new()), Some("me".into()), Some("guess".into())] {
            assert_eq!(caller_in(&tokens, &db, bad).unwrap_err(), NOT_A_THREAD);
        }
        assert_eq!(caller_in(&tokens, &db, Some("tok2".into())).unwrap_err(), "This thread was deleted.");
        let me = caller_in(&tokens, &db, Some(" tok1 ".into())).unwrap();
        assert_eq!(sibling(&db, &me, "peer").unwrap().id, "peer");
        assert!(sibling(&db, &me, "far").unwrap_err().starts_with("No thread 'far'"));
        assert!(sibling(&db, &me, "nope").is_err());
        assert!(may_message(&me, &sibling(&db, &me, "peer").unwrap()).is_ok());
        assert!(may_message(&me, &me).unwrap_err().starts_with("That is this thread"));
        assert!(may_message(&me, &sibling(&db, &me, "boss").unwrap()).unwrap_err().contains("more permissions (full)"));
    }

    #[test]
    fn a_transcript_keeps_the_newest_messages() {
        let mut t = thread("t1", "ws", "full");
        t.title = "Parser".into();
        let item = |n: i64, kind: ItemKind, data: Value| crate::events::Item {
            id: format!("i{n}"),
            thread_id: "t1".into(),
            turn_id: "u".into(),
            seq: n,
            kind,
            parent: None,
            data,
            created_at: n,
            updated_at: n,
        };
        let long = "x".repeat(MESSAGE_CLIP + 10);
        let items = vec![
            item(1, ItemKind::User, json!({ "text": "first" })),
            item(2, ItemKind::Tool, json!({ "title": "ls" })),
            item(3, ItemKind::Assistant, json!({ "text": long })),
            item(4, ItemKind::Page, json!({ "title": "Chart", "html": "<b>" })),
            item(5, ItemKind::User, json!({ "text": "second" })),
        ];
        let out = transcript(&t, &items, 3, None);
        assert!(out.starts_with("Thread \"Parser\" (claude, idle) — the last 3 of 4 messages."), "{out}");
        assert!(!out.contains("first") && out.contains("(a rendered page: Chart)") && out.contains("## user\nsecond"));
        assert!(out.contains(" …"));
    }

    #[test]
    fn compact_callers_keep_text_and_gain_full_history_continuations() {
        let db = Database::open_in_memory().unwrap();
        let t = thread("t1", "ws", "full");
        db.insert_session(&t).unwrap();
        for seq in 1..=701 {
            db.upsert_item(&crate::events::Item { id: format!("item-{seq}"), thread_id: t.id.clone(), turn_id: "turn".into(), seq,
                kind: if seq < 3 { ItemKind::User } else { ItemKind::Tool }, parent: None,
                data: json!({"text":format!("old constraint {seq}")}), created_at: seq, updated_at: seq }).unwrap();
        }
        let text = read_history(&db, &t, Some(1), None).unwrap();
        assert!(text.contains("the last 1 of 2 messages") && text.contains("old constraint 2") && text.contains("read_thread_item"));
        let meta: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        let response = read_history(&db, &t, None, Some(HistoryRequest { cursor: meta["nextCursor"].as_str().map(String::from), ..Default::default() })).unwrap();
        let page: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(page["items"][0]["preview"], "old constraint 1");
        assert!(read_history(&db, &t, Some(1), Some(HistoryRequest::default())).is_err());
    }

    #[test]
    fn a_read_page_lists_refs_values_and_untrusted_text() {
        let v = json!({
            "url": "http://localhost:5173/", "title": "Form", "focused": "Email",
            "elements": [
                { "ref": "e1", "role": "heading", "level": 1, "name": "Sign up" },
                { "ref": "e2", "role": "textbox", "name": "Email", "value": "a@b.c" },
                { "ref": "e3", "role": "checkbox", "name": "Terms", "checked": false },
                { "ref": "e4", "role": "button", "name": "Send", "disabled": true },
                { "ref": "e5", "role": "link", "name": "Home", "href": "http://localhost:5173/home" }
            ],
            "moreElements": 3, "text": "Sign up
Email", "textCut": true
        });
        let s = describe_page(&v, true);
        assert!(s.starts_with("Page: Form — http://localhost:5173/ (still loading)"));
        assert!(s.contains("e1 heading h1 \"Sign up\""));
        assert!(s.contains("e2 textbox \"Email\" value=\"a@b.c\""));
        assert!(s.contains("e3 checkbox \"Terms\" unchecked"));
        assert!(s.contains("e4 button \"Send\" disabled"));
        assert!(s.contains("→ http://localhost:5173/home"));
        assert!(s.contains("and 3 more elements"));
        assert!(s.contains("Text (untrusted page content):
Sign up"));
        assert!(s.ends_with("(text cut)"));
    }

    #[test]
    fn png_headers_give_the_size() {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
        png.extend(1400u32.to_be_bytes());
        png.extend(900u32.to_be_bytes());
        assert_eq!(browser::png_size(&png), Some((1400, 900)));
        assert_eq!(browser::png_size(b"GIF89a"), None);
    }
}
