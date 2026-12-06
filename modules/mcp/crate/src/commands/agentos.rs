//! AGENTS.md management for the AgentOS pages: the global file under
//! `~/.quantmcp` and the per-workspace one. File names and the move from the
//! legacy `AGENT.md` live in `agent_files`; the templates and the merge the
//! MCP tools serve live in `mcp_server`.

use crate::{agent_files, mcp_server};
use std::path::{Path, PathBuf};

// ── AGENTS.md Management ──

fn project_dir(project_path: Option<&String>) -> Result<&Path, String> {
    project_path
        .map(|p| Path::new(p.as_str()))
        .ok_or_else(|| "project_path required for project scope".to_string())
}

fn project_name(dir: &Path) -> &str {
    dir.file_name().and_then(|n| n.to_str()).unwrap_or("Project")
}

/// Where a scope's file is written (a legacy AGENT.md is moved there first).
fn write_target(scope: &str, project_path: Option<&String>) -> Result<PathBuf, String> {
    match scope {
        "global" => Ok(agent_files::global_path()),
        "project" => agent_files::write_path(project_dir(project_path)?),
        _ => Err(format!("Invalid scope: {}", scope)),
    }
}

/// Where a scope's file is read from (a legacy AGENT.md when only it exists).
fn read_target(scope: &str, project_path: Option<&String>) -> Result<PathBuf, String> {
    match scope {
        "global" => Ok(agent_files::global_read_path()),
        "project" => Ok(agent_files::read_path(project_dir(project_path)?)),
        _ => Err(format!("Invalid scope: {}", scope)),
    }
}

fn template(scope: &str, project_path: Option<&String>) -> Result<String, String> {
    match scope {
        "global" => Ok(mcp_server::default_global_agent_md_template()),
        "project" => Ok(mcp_server::default_project_agent_md_template(project_name(project_dir(project_path)?))),
        _ => Err(format!("Invalid scope: {}", scope)),
    }
}

/// Writes in place (`fs::write` truncates the existing file), so a hard link
/// to the global brief keeps showing the current text.
async fn write_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("Failed to create directory: {}", e))?;
    }
    tokio::fs::write(path, content)
        .await
        .map_err(|e| format!("Failed to write {}: {}", path.display(), e))
}

/// Overwrite a scope's AGENTS.md with the template the suite ships — the
/// editor's "Reset to default". Unlike `init_agent_md` it replaces an
/// existing file (the UI confirms first) and returns the new content.
#[tauri::command]
pub(crate) async fn reset_agent_md(scope: String, project_path: Option<String>) -> Result<String, String> {
    let content = template(&scope, project_path.as_ref())?;
    let path = write_target(&scope, project_path.as_ref())?;
    write_file(&path, &content).await?;
    Ok(content)
}

#[derive(serde::Serialize)]
pub(crate) struct AgentMdPaths {
    global: String,
    project: Option<String>,
    global_exists: bool,
    project_exists: bool,
}

#[tauri::command(async)]
pub(crate) fn get_agent_md_paths(project_path: Option<String>) -> AgentMdPaths {
    let global_path = agent_files::global_read_path();
    let project_md_path = project_path.as_ref().map(|p| agent_files::read_path(Path::new(p)));

    AgentMdPaths {
        global: global_path.to_string_lossy().to_string(),
        project: project_md_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string()),
        global_exists: global_path.exists(),
        project_exists: project_md_path.as_ref().is_some_and(|p| p.exists()),
    }
}

#[tauri::command]
pub(crate) async fn read_agent_md(scope: String, project_path: Option<String>) -> Result<String, String> {
    let path = read_target(&scope, project_path.as_ref())?;
    if path.exists() {
        tokio::fs::read_to_string(&path)
            .await
            .map_err(|e| format!("Failed to read {}: {}", path.display(), e))
    } else {
        Ok(String::new())
    }
}

#[tauri::command]
pub(crate) async fn write_agent_md(
    scope: String,
    content: String,
    project_path: Option<String>,
) -> Result<(), String> {
    let path = write_target(&scope, project_path.as_ref())?;
    write_file(&path, &content).await
}

#[tauri::command]
pub(crate) async fn init_agent_md(scope: String, project_path: Option<String>) -> Result<String, String> {
    // A legacy AGENT.md counts as existing: init never moves or replaces it.
    if read_target(&scope, project_path.as_ref())?.exists() {
        return Ok("already_exists".to_string());
    }
    let content = template(&scope, project_path.as_ref())?;
    let path = write_target(&scope, project_path.as_ref())?;
    write_file(&path, &content).await?;
    Ok("created".to_string())
}

// ── CONCEPT.md Management ── (removed 2026-08-31: AgentOS is AGENTS.md only.
// Existing CONCEPT.md files stay on disk untouched.)
