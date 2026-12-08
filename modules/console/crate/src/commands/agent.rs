//! The agent-callable one-shot (docs/PLAN-CONSOLE.md §7, phase P8).
//!
//! This is the sharpest edge in the module: arbitrary shell execution, offered to
//! the agent layer as an MCP tool. It therefore has **two locks**, and both have
//! to be open (§11 decision 4):
//!
//!   1. the setting `console / agent.exec.enabled`, which ships **off**;
//!   2. QuantMCP's approval mode, which gates the call itself — this command is
//!      deliberately outside the plugin's default permission set, so it is
//!      granted where it is needed rather than handed to every webview.
//!
//! Three decisions about *how* it runs, each one a refusal to be convenient:
//!
//!   - **No PTY, and stdin is closed.** An interactive session would let a command
//!     that asks a question hang forever with nobody to answer it; a closed stdin
//!     makes it fail fast instead. An agent cannot type.
//!   - **A timeout, always.** Without one, `npm install` on a bad network holds a
//!     tool call open until the agent gives up, and the child keeps running.
//!   - **A one-shot shell, not the session's.** Running inside a live session
//!     would interleave an agent's output with the user's blocks and could inherit
//!     half-finished state (a `cd`, an activated venv). This gets its own process
//!     in an explicit directory.

use crate::settings;
use serde::Serialize;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::AppHandle;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Output kept per call. Beyond this the tail is dropped and `truncated` says so —
/// an agent that asked for a build log does not need ten megabytes of it, and the
/// MCP transport would carry every byte.
const MAX_OUTPUT: usize = 256 * 1024;

/// Default and ceiling for the timeout. The ceiling is the point: a caller
/// passing `timeout_ms: 3_600_000` would reinvent the hang this guards against.
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 300_000;

/// How long the pipes may stay open after the shell is gone. They normally end
/// with it; a process the command left running in the background (`start /b`,
/// a daemon) can hold them, and must not hold the tool call open with them.
const PIPE_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandResult {
    /// stdout and stderr, in the order the process wrote them to each pipe.
    pub text: String,
    /// `None` when the process was killed by a signal or the platform reported
    /// no code — never silently 0, which an agent would read as success.
    pub exit_code: Option<i32>,
    pub truncated: bool,
    pub cwd: String,
    pub command: String,
}

/// How to hand one command line to a shell, per platform.
fn shell_invocation(command: &str) -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        // `-NoProfile` because a profile is the user's interactive setup and can
        // print banners, prompt, or take seconds; `-NonInteractive` so a
        // confirmation prompt errors instead of waiting.
        let shell = if std::path::Path::new(
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
        )
        .exists()
        {
            "powershell.exe".to_string()
        } else {
            "cmd.exe".to_string()
        };
        if shell.starts_with("powershell") {
            return (
                shell,
                vec![
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-Command".into(),
                    command.to_string(),
                ],
            );
        }
        (shell, vec!["/C".into(), command.to_string()])
    }
    #[cfg(not(windows))]
    {
        let shell = qs_pty::default_shell().to_string();
        (shell, vec!["-c".into(), command.to_string()])
    }
}

fn clamp(text: Vec<u8>) -> (String, bool) {
    let truncated = text.len() > MAX_OUTPUT;
    let slice = if truncated { &text[..MAX_OUTPUT] } else { &text[..] };
    (String::from_utf8_lossy(slice).into_owned(), truncated)
}

/// What one pipe delivered: at most `MAX_OUTPUT` bytes, and whether more came.
#[derive(Default)]
struct Captured {
    bytes: Vec<u8>,
    dropped: bool,
}

type Shared = Arc<Mutex<Captured>>;

/// Read one pipe to its end in the background. Only the first `MAX_OUTPUT` bytes
/// are kept; the rest is still read and dropped, because a pipe nobody drains
/// fills up and stalls the command. The buffer is shared so a timeout can hand
/// back what arrived so far.
fn drain<R>(pipe: Option<R>, into: Shared) -> tokio::task::JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let Some(mut pipe) = pipe else { return };
        let mut chunk = [0u8; 8192];
        while let Ok(n) = pipe.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            let mut captured = into.lock().unwrap_or_else(|e| e.into_inner());
            let room = MAX_OUTPUT.saturating_sub(captured.bytes.len());
            captured.bytes.extend_from_slice(&chunk[..n.min(room)]);
            captured.dropped |= n > room;
        }
    })
}

/// stdout, then stderr, within the cap.
fn collect(stdout: &Shared, stderr: &Shared) -> (String, bool) {
    let mut bytes = Vec::new();
    let mut dropped = false;
    for pipe in [stdout, stderr] {
        let captured = pipe.lock().unwrap_or_else(|e| e.into_inner());
        bytes.extend_from_slice(&captured.bytes);
        dropped |= captured.dropped;
    }
    let (text, truncated) = clamp(bytes);
    (text, truncated || dropped)
}

/// Kill the shell AND everything it started. Killing only the shell leaves
/// `npm`'s node (or `cargo`'s rustc) running with nobody watching.
async fn kill_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        #[cfg(windows)]
        {
            let mut taskkill = tokio::process::Command::new("taskkill");
            taskkill
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .creation_flags(0x08000000)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = taskkill.status().await;
        }
        #[cfg(unix)]
        {
            // The shell leads its own process group (`process_group(0)` at spawn).
            let _ = tokio::process::Command::new("kill")
                .args(["-KILL", &format!("-{pid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }
    // The shell itself, should the tree kill have missed it.
    let _ = child.kill().await;
}

/// Run one command line in a one-shot shell, within `budget` milliseconds.
async fn execute(command: String, directory: String, budget: u64) -> Result<CommandResult, String> {
    let (shell, args) = shell_invocation(&command);

    let mut cmd = tokio::process::Command::new(&shell);
    // CREATE_NO_WINDOW — the release binary has no console; without the flag
    // every agent command flashes a console window in installed builds.
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .args(&args)
        .current_dir(&directory)
        // Closed, not inherited: a command that asks a question must fail rather
        // than wait for an answer that cannot come.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // A last resort should this future be dropped mid-run; the timeout below
        // kills the whole tree itself.
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("cannot run {shell}: {e}"))?;

    // Both pipes are read at the same time: reading one at a time deadlocks as
    // soon as the other pipe's buffer fills, and a `cargo build` fills stderr.
    let stdout = Shared::default();
    let stderr = Shared::default();
    let mut readers = [
        drain(child.stdout.take(), stdout.clone()),
        drain(child.stderr.take(), stderr.clone()),
    ];

    // The deadline is the shell's exit, not the pipes' end: a process the
    // command left running in the background may keep them open for good.
    let status = match tokio::time::timeout(Duration::from_millis(budget), child.wait()).await {
        Ok(status) => Some(status.map_err(|e| format!("{command} failed: {e}"))?),
        Err(_) => {
            kill_tree(&mut child).await;
            None
        }
    };
    let _ = tokio::time::timeout(PIPE_GRACE, async {
        for reader in &mut readers {
            let _ = reader.await;
        }
    })
    .await;
    for reader in &readers {
        reader.abort();
    }

    let (text, truncated) = collect(&stdout, &stderr);
    let Some(status) = status else {
        // Saying so beats an empty success; what it printed so far may say why.
        let cut = if truncated { " (truncated)" } else { "" };
        return Err(format!(
            "timed out after {budget} ms; the command and every process it started were \
             killed. Output so far{cut}:\n{text}"
        ));
    };

    Ok(CommandResult {
        text,
        exit_code: status.code(),
        truncated,
        cwd: directory,
        command,
    })
}

/// Run one command and return what it printed.
///
/// Refuses unless the setting is on; the refusal names the setting, because an
/// agent told only "denied" will retry forever.
#[tauri::command]
pub async fn run_command(
    app: AppHandle,
    command: String,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
) -> Result<CommandResult, String> {
    if command.trim().is_empty() {
        return Err("nothing to run".into());
    }
    if !settings::agent_exec_enabled(&app) {
        return Err(
            "console: agent execution is off. Turn on Settings → QuantConsole → Agent access \
             (console / agent.exec.enabled) to allow it."
                .into(),
        );
    }

    let directory = cwd.filter(|c| !c.trim().is_empty()).unwrap_or_else(|| {
        std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".into())
    });
    if !std::path::Path::new(&directory).is_dir() {
        return Err(format!("not a directory: {directory}"));
    }

    let budget = timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).min(MAX_TIMEOUT_MS);
    execute(command, directory, budget).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_over_the_cap_is_marked_not_silently_cut() {
        let (text, truncated) = clamp(vec![b'x'; MAX_OUTPUT + 10]);
        assert!(truncated);
        assert_eq!(text.len(), MAX_OUTPUT);

        let (text, truncated) = clamp(b"short".to_vec());
        assert!(!truncated);
        assert_eq!(text, "short");
    }

    /// The invocation must be non-interactive on every platform: an agent has no
    /// way to answer a prompt, so a shell that waits for one is a hung tool call.
    #[test]
    fn the_invocation_is_non_interactive() {
        let (shell, args) = shell_invocation("echo hi");
        assert!(!shell.is_empty());
        assert!(args.iter().any(|a| a == "echo hi"), "the command is passed as one argument");
        #[cfg(windows)]
        assert!(
            args.iter().any(|a| a == "-NonInteractive" || a == "/C"),
            "got {args:?}"
        );
        #[cfg(not(windows))]
        assert!(args.iter().any(|a| a == "-c"), "got {args:?}");
    }

    /// A caller asking for an hour gets the ceiling, not the hour: without it the
    /// timeout is advisory and the hang it guards against comes back.
    #[test]
    fn the_timeout_has_a_ceiling() {
        // The same expression the command runs, over the inputs that matter.
        let budget = |asked: Option<u64>| asked.unwrap_or(DEFAULT_TIMEOUT_MS).min(MAX_TIMEOUT_MS);
        assert_eq!(budget(Some(3_600_000)), MAX_TIMEOUT_MS, "an hour is clamped");
        assert_eq!(budget(None), DEFAULT_TIMEOUT_MS, "no answer means the default");
        assert_eq!(budget(Some(500)), 500, "a short deadline is honoured");
    }

    #[cfg(windows)]
    fn alive(pid: u32) -> bool {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .expect("tasklist runs");
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }

    fn here() -> String {
        std::env::temp_dir().to_string_lossy().into_owned()
    }

    /// A timeout kills what the shell started too, and hands back what it had
    /// printed. Killing only the shell left `npm`'s node running.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_timeout_kills_the_whole_tree() {
        let command = "$p = Start-Process -FilePath ping.exe -ArgumentList '-n','60','127.0.0.1' \
                       -PassThru -WindowStyle Hidden; Write-Output \"child=$($p.Id)\"; $p.WaitForExit()";
        let started = std::time::Instant::now();
        let err = execute(command.into(), here(), 4_000).await.expect_err("it times out");
        assert!(started.elapsed() < Duration::from_secs(20), "took {:?}", started.elapsed());
        assert!(err.contains("timed out after 4000 ms"), "{err}");
        let pid: u32 = err
            .split("child=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|pid| pid.parse().ok())
            .unwrap_or_else(|| panic!("the output so far is handed back: {err}"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while alive(pid) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!alive(pid), "ping.exe {pid} outlived the timeout");
    }

    /// A process left in the background with the pipes inherited does not hold the
    /// call open until the timeout once the shell itself has finished.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_background_process_does_not_hold_the_call() {
        let command = "cmd /c \"start /b ping -n 15 127.0.0.1 >nul\"; Write-Output done";
        let started = std::time::Instant::now();
        let result = execute(command.into(), here(), 12_000).await.expect("it finishes");
        assert!(started.elapsed() < Duration::from_secs(8), "took {:?}", started.elapsed());
        assert!(result.text.contains("done"), "{}", result.text);
        assert_eq!(result.exit_code, Some(0));
    }

    /// Output past the cap is read and dropped, and marked.
    #[tokio::test]
    async fn long_output_is_capped_and_marked() {
        #[cfg(windows)]
        let command = "[Console]::Out.Write('x' * 400000)";
        #[cfg(not(windows))]
        let command = "head -c 400000 /dev/zero | tr '\\0' x";
        let result = execute(command.into(), here(), 30_000).await.expect("it finishes");
        assert!(result.truncated);
        assert_eq!(result.text.len(), MAX_OUTPUT);
    }
}
