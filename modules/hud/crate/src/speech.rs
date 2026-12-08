//! QuantVoice — dictation for QuantHUD (docs/PLAN-QUANTVOICE.md).
//!
//! Whisper runs in a Python sidecar (`sidecars/python/quantvoice`, driven
//! over JSON-RPC on its stdio like the other engines) inside a venv the
//! module creates on first use. This file is the Rust half: the child, the
//! wire, the one-time setup, the global push-to-talk hotkey, and putting
//! the words where the cursor is.
//!
//! Two ways in, one result. The Transcript module's button records into
//! the HUD's own list (the HUD has focus then, so there is nowhere else to
//! put the words); the hotkey records from anywhere and pastes the result
//! into whatever app is in front, because the HUD never took focus. Held,
//! the hotkey is push-to-talk; tapped, it toggles. The installed app owns
//! the hotkey: development builds leave it alone, and a hotkey another
//! program holds is retried until it is free ([`HOTKEY_RETRY`]).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

/// The process register entry (ARCHITECTURE.md §6).
pub const PROCESS_ID: &str = "hud.voice";
pub const DEFAULT_HOTKEY: &str = "Ctrl+Shift+Space";
/// A press shorter than this is a tap (toggle); longer, push-to-talk.
const HOLD: Duration = Duration::from_millis(600);
const LOG_CAP: usize = 400;
const SETUP_LINES_CAP: usize = 200;
const READY_TIMEOUT: Duration = Duration::from_secs(90);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const SIDECAR_MARKER: &str = "quantvoice";

// ── Configuration (the HUD's config.json, the `speech*` keys of useConfig) ──

fn d_language() -> String {
    "auto".into()
}
fn d_model() -> String {
    "small".into()
}
fn d_device() -> String {
    "auto".into()
}
fn d_insert() -> String {
    "paste".into()
}
fn d_hotkey() -> String {
    DEFAULT_HOTKEY.into()
}
fn d_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechConfig {
    /// `auto` or an ISO 639-1 code (`de`, `en`, …).
    #[serde(default = "d_language")]
    pub speech_language: String,
    /// `tiny` | `base` | `small` | `medium` | `large-v3` | `large-v3-turbo` | a local directory.
    #[serde(default = "d_model")]
    pub speech_model: String,
    /// `auto` (CUDA when it works, else CPU) | `cpu` | `cuda`.
    #[serde(default = "d_device")]
    pub speech_device: String,
    /// What happens to hotkey results: `paste` (clipboard + Ctrl+V into the
    /// front app) | `type` (typed as keystrokes) | `clipboard` (copy only).
    #[serde(default = "d_insert")]
    pub speech_insert: String,
    #[serde(default = "d_hotkey")]
    pub speech_hotkey: String,
    /// Preview words while still recording.
    #[serde(default = "d_true")]
    pub speech_live_preview: bool,
    /// Input device by name; empty = the system default.
    #[serde(default)]
    pub speech_input_device: String,
}

impl Default for SpeechConfig {
    fn default() -> Self {
        Self {
            speech_language: d_language(),
            speech_model: d_model(),
            speech_device: d_device(),
            speech_insert: d_insert(),
            speech_hotkey: d_hotkey(),
            speech_live_preview: true,
            speech_input_device: String::new(),
        }
    }
}

/// `auto`, or the bare ISO 639-1 code the settings page writes (`de`, `en`).
///
/// The standalone app stored BCP-47 tags (`en-US`, `de-DE`) or `system` for
/// the Windows dictation engine. Those were a choice for that engine, not for
/// Whisper — `en-US` was its default and, mapped to `en`, pinned Whisper to
/// English for every take — so every legacy tag means `auto`: Whisper detects
/// the language per take. Only a bare code stays fixed.
fn normalize_language(value: &str) -> String {
    let lang = value.trim().to_lowercase();
    if lang.is_empty() || lang == "system" || lang == "auto" || lang.contains(['-', '_']) {
        "auto".into()
    } else {
        lang
    }
}

impl SpeechConfig {
    fn normalized(mut self) -> Self {
        self.speech_language = normalize_language(&self.speech_language);
        if !matches!(self.speech_device.as_str(), "auto" | "cpu" | "cuda") {
            self.speech_device = "auto".into();
        }
        if !matches!(self.speech_insert.as_str(), "paste" | "type" | "clipboard") {
            self.speech_insert = "paste".into();
        }
        if self.speech_hotkey.trim().is_empty() {
            self.speech_hotkey = DEFAULT_HOTKEY.into();
        }
        self.speech_model = self.speech_model.trim().to_string();
        if self.speech_model.is_empty() {
            self.speech_model = d_model();
        }
        self
    }
}

pub fn read_config() -> SpeechConfig {
    crate::config::load_config()
        .ok()
        .and_then(|s| serde_json::from_str::<SpeechConfig>(&s).ok())
        .unwrap_or_default()
        .normalized()
}

// ── Paths ──

struct Paths {
    sidecar: PathBuf,
    venv: PathBuf,
    python: PathBuf,
    models: PathBuf,
    marker: PathBuf,
}

fn venv_python(venv: &Path) -> PathBuf {
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

fn paths(app: &AppHandle) -> Result<Paths, String> {
    let sidecar = qs_core::paths::python_sidecar_dir(app, SIDECAR_MARKER).ok_or_else(|| {
        "the quantvoice sidecar was not found — sidecars/python/quantvoice is missing from the checkout or the installed bundle".to_string()
    })?;
    let module = qs_core::paths::module_dir("hud");
    let venv = module.join("pyenv");
    Ok(Paths { python: venv_python(&venv), models: module.join("models"), marker: venv.join(".quantvoice-installed"), sidecar, venv })
}

/// FNV-1a over the requirement files: the marker stores it, so a changed
/// requirements.txt triggers a reinstall.
fn requirements_hash(p: &Paths, cuda: bool) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    feed(&std::fs::read(p.sidecar.join(SIDECAR_MARKER).join("requirements.txt")).unwrap_or_default());
    if cuda {
        feed(b"+cuda");
        feed(&std::fs::read(p.sidecar.join(SIDECAR_MARKER).join("requirements-cuda.txt")).unwrap_or_default());
    }
    format!("{h:016x}")
}

fn no_window(_cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        _cmd.creation_flags(0x0800_0000);
    }
}

/// Through the current PATH (`qs_core::system_path`): `uv` or a driver
/// installed after the suite started counts too.
fn which(name: &str) -> Option<PathBuf> {
    let path = qs_core::system_path::current();
    let names: Vec<String> = if cfg!(windows) { vec![format!("{name}.exe"), name.to_string()] } else { vec![name.to_string()] };
    for dir in std::env::split_paths(&path) {
        for n in &names {
            let c = dir.join(n);
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}

// ── State ──

struct Proc {
    child: Child,
    stdin: ChildStdin,
}

#[derive(Default)]
struct Inner {
    proc: Option<Proc>,
    next_id: u64,
    pending: HashMap<u64, mpsc::Sender<Value>>,
    logs: VecDeque<String>,
    ready: bool,
    configured: bool,
    phase: String,
    detail: Option<String>,
    model: Option<String>,
    device: Option<String>,
    compute: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SetupState {
    pub busy: bool,
    /// `venv` | `install` | `cuda` | `done` | `error` | empty
    pub phase: String,
    pub error: Option<String>,
    pub lines: Vec<String>,
}

pub struct Speech {
    inner: Mutex<Inner>,
    setup: Mutex<SetupState>,
    recording: AtomicBool,
    via_hotkey: AtomicBool,
    /// The next result is pasted where the cursor is.
    paste_next: AtomicBool,
    pressed_at: Mutex<Option<Instant>>,
    hotkey: Mutex<Option<String>>,
    hotkey_error: Mutex<Option<String>>,
}

impl Default for Speech {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner { phase: "offline".into(), ..Default::default() }),
            setup: Mutex::new(SetupState::default()),
            recording: AtomicBool::new(false),
            via_hotkey: AtomicBool::new(false),
            paste_next: AtomicBool::new(false),
            pressed_at: Mutex::new(None),
            hotkey: Mutex::new(None),
            hotkey_error: Mutex::new(None),
        }
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn push_log(inner: &mut Inner, line: String) {
    if inner.logs.len() >= LOG_CAP {
        inner.logs.pop_front();
    }
    inner.logs.push_back(line);
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechStatus {
    pub sidecar_dir: Option<String>,
    pub python: Option<String>,
    pub installed: bool,
    /// The pip CUDA runtime (cuBLAS, cuDNN 9) is in the venv — what makes
    /// the GPU path work; a cuDNN of the wrong major on the system PATH
    /// hangs the first pass instead.
    pub cuda_extras: bool,
    /// `nvidia-smi` is on PATH: the setup card ticks the CUDA box then.
    pub nvidia: bool,
    pub uv: bool,
    pub running: bool,
    pub ready: bool,
    /// The engine's phase: `offline` | `starting` | `unloaded` | `loading` | `downloading` | `ready` | `recording` | `transcribing` | `error`
    pub phase: String,
    pub detail: Option<String>,
    pub model: Option<String>,
    pub device: Option<String>,
    pub compute: Option<String>,
    pub recording: bool,
    pub hotkey: String,
    pub hotkey_error: Option<String>,
    pub setup: SetupState,
    pub model_dir: String,
    pub config: SpeechConfig,
}

fn proc_alive(inner: &mut Inner) -> bool {
    match inner.proc.as_mut() {
        Some(p) => matches!(p.child.try_wait(), Ok(None)),
        None => false,
    }
}

pub fn status(app: &AppHandle, speech: &Speech) -> SpeechStatus {
    let config = read_config();
    let p = paths(app).ok();
    let marker = p.as_ref().and_then(|p| std::fs::read_to_string(&p.marker).ok()).unwrap_or_default();
    let installed = p
        .as_ref()
        .map(|p| p.python.is_file() && (marker.trim() == requirements_hash(p, false) || marker.trim() == requirements_hash(p, true)))
        .unwrap_or(false);
    let cuda_extras = p.as_ref().map(|p| marker.trim() == requirements_hash(p, true)).unwrap_or(false);
    let mut inner = lock(&speech.inner);
    let running = proc_alive(&mut inner);
    SpeechStatus {
        sidecar_dir: p.as_ref().map(|p| p.sidecar.to_string_lossy().into_owned()),
        python: p.as_ref().filter(|p| p.python.is_file()).map(|p| p.python.to_string_lossy().into_owned()),
        installed,
        cuda_extras,
        nvidia: which("nvidia-smi").is_some(),
        uv: which("uv").is_some(),
        running,
        ready: running && inner.ready,
        phase: if running { inner.phase.clone() } else { "offline".into() },
        detail: inner.detail.clone(),
        model: inner.model.clone(),
        device: inner.device.clone(),
        compute: inner.compute.clone(),
        recording: speech.recording.load(Ordering::SeqCst),
        hotkey: config.speech_hotkey.clone(),
        hotkey_error: lock(&speech.hotkey_error).clone(),
        setup: lock(&speech.setup).clone(),
        model_dir: p.as_ref().map(|p| p.models.to_string_lossy().into_owned()).unwrap_or_default(),
        config,
    }
}

// ── The child and the wire ──

/// Start the sidecar unless it runs, and wait for its `ready`.
fn ensure_running(app: &AppHandle, speech: &Speech) -> Result<(), String> {
    let p = paths(app)?;
    let (rx_ready, pid) = {
        let mut inner = lock(&speech.inner);
        if proc_alive(&mut inner) {
            return Ok(());
        }
        if !p.python.is_file() {
            return Err("QuantVoice is not set up yet — run the setup in the Transcript module".into());
        }
        let _ = std::fs::create_dir_all(&p.models);
        let mut cmd = Command::new(&p.python);
        cmd.args(["-u", "-m", SIDECAR_MARKER])
            .current_dir(&p.sidecar)
            .env("QUANTVOICE_MODEL_DIR", &p.models)
            .env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONUNBUFFERED", "1")
            .env("HF_HUB_DISABLE_TELEMETRY", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        no_window(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("could not start the QuantVoice engine ({}): {e}", p.python.display()))?;
        let stdin = child.stdin.take().ok_or("no stdin on the engine")?;
        let stdout = child.stdout.take().ok_or("no stdout on the engine")?;
        let stderr = child.stderr.take().ok_or("no stderr on the engine")?;
        let pid = child.id();
        inner.proc = Some(Proc { child, stdin });
        inner.ready = false;
        inner.configured = false;
        inner.phase = "starting".into();
        inner.detail = None;
        inner.pending.clear();
        push_log(&mut inner, format!("[quantvoice] started pid {pid}"));

        let (tx_ready, rx_ready) = mpsc::channel::<()>();
        let app_out = app.clone();
        std::thread::Builder::new()
            .name("quantvoice-stdout".into())
            .spawn(move || read_stdout(app_out, stdout, tx_ready, pid))
            .map_err(|e| e.to_string())?;
        let app_err = app.clone();
        std::thread::Builder::new()
            .name("quantvoice-stderr".into())
            .spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if let Some(s) = app_err.try_state::<Speech>() {
                        push_log(&mut lock(&s.inner), line);
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        (rx_ready, pid)
    };
    let _ = app.emit("speech-state", json!({ "phase": "starting" }));
    qs_core::processes::mark_running(app, PROCESS_ID, Some(pid));
    match rx_ready.recv_timeout(READY_TIMEOUT) {
        Ok(()) => Ok(()),
        Err(_) => {
            let tail: Vec<String> = lock(&speech.inner).logs.iter().rev().take(6).cloned().collect();
            kill(app, speech);
            Err(format!("the QuantVoice engine did not report ready: {}", tail.join(" | ")))
        }
    }
}

fn kill(app: &AppHandle, speech: &Speech) {
    let mut inner = lock(&speech.inner);
    if let Some(mut p) = inner.proc.take() {
        let _ = p.child.kill();
        let _ = p.child.wait();
    }
    inner.ready = false;
    inner.configured = false;
    inner.phase = "offline".into();
    inner.pending.clear();
    speech.recording.store(false, Ordering::SeqCst);
    drop(inner);
    qs_core::processes::mark_stopped(app, PROCESS_ID);
    let _ = app.emit("speech-state", json!({ "phase": "offline" }));
}

/// Whether a take is in flight according to a `state` notification. The
/// engine's own `recording`/`transcribing` flags count first — a model that
/// finished loading mid-take used to announce `ready`, this side dropped the
/// take, and the stop failed with "not recording" — the phase is the
/// fallback. `transcribing` keeps the flag up until the result arrives: a
/// new take must not clear the pending paste.
fn take_in_flight(params: &Value) -> bool {
    let flag = |key: &str| params.get(key).and_then(Value::as_bool).unwrap_or(false);
    let phase = params.get("phase").and_then(Value::as_str).unwrap_or("");
    flag("recording") || flag("transcribing") || phase == "recording" || phase == "transcribing"
}

/// The engine entry, if it is still the process `pid`.
fn take_proc(inner: &mut Inner, pid: u32) -> Option<Proc> {
    if inner.proc.as_ref().is_some_and(|p| p.child.id() == pid) {
        inner.proc.take()
    } else {
        None
    }
}

/// Every line the engine prints: responses go to their waiters,
/// notifications become `speech-*` events (and the state the status
/// command reports). `pid` is the engine this reader belongs to.
fn read_stdout(app: AppHandle, stdout: std::process::ChildStdout, tx_ready: mpsc::Sender<()>, pid: u32) {
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            if let Some(s) = app.try_state::<Speech>() {
                push_log(&mut lock(&s.inner), line);
            }
            continue;
        };
        let Some(speech) = app.try_state::<Speech>() else { break };
        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
            let waiter = lock(&speech.inner).pending.remove(&id);
            if let Some(tx) = waiter {
                let _ = tx.send(msg);
            }
            continue;
        }
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        match method.as_str() {
            "ready" => {
                let mut inner = lock(&speech.inner);
                inner.ready = true;
                inner.phase = "unloaded".into();
                if let Some(info) = params.get("info") {
                    inner.model = info.get("model").and_then(Value::as_str).map(str::to_string);
                }
                drop(inner);
                let _ = tx_ready.send(());
                let _ = app.emit("speech-state", json!({ "phase": "unloaded", "engine": params }));
            }
            "state" => {
                let mut inner = lock(&speech.inner);
                inner.phase = params.get("phase").and_then(Value::as_str).unwrap_or("ready").to_string();
                inner.detail = params.get("detail").and_then(Value::as_str).map(str::to_string);
                inner.model = params.get("model").and_then(Value::as_str).map(str::to_string);
                inner.device = params.get("device").and_then(Value::as_str).map(str::to_string);
                inner.compute = params.get("compute").and_then(Value::as_str).map(str::to_string);
                speech.recording.store(take_in_flight(&params), Ordering::SeqCst);
                drop(inner);
                // The engine ended the take at its length limit: its words go
                // where a stop would have put them.
                if params.get("ended").and_then(Value::as_str) == Some("limit") {
                    speech.paste_next.store(speech.via_hotkey.load(Ordering::SeqCst), Ordering::SeqCst);
                }
                let _ = app.emit("speech-state", params);
            }
            "level" => {
                let _ = app.emit("speech-level", params);
            }
            "interim" => {
                let _ = app.emit("speech-interim", params);
            }
            "download" => {
                let _ = app.emit("speech-download", params);
            }
            "result" => {
                speech.recording.store(false, Ordering::SeqCst);
                let text = params.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
                let via_hotkey = speech.via_hotkey.swap(false, Ordering::SeqCst);
                let paste = speech.paste_next.swap(false, Ordering::SeqCst) && !text.is_empty();
                let config = read_config();
                let inserted = paste && config.speech_insert != "clipboard";
                if paste {
                    let app2 = app.clone();
                    let mode = config.speech_insert.clone();
                    let text2 = text.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = insert_text(&app2, &text2, &mode) {
                            let _ = app2.emit("speech-error", json!({ "message": format!("could not insert the text: {e}") }));
                        }
                    });
                }
                let mut payload = params.clone();
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("text".into(), Value::String(text));
                    obj.insert("inserted".into(), Value::Bool(inserted));
                    obj.insert("viaHotkey".into(), Value::Bool(via_hotkey));
                    obj.insert("insertMode".into(), Value::String(config.speech_insert));
                }
                let _ = app.emit("speech-result", payload);
            }
            "error" => {
                speech.recording.store(false, Ordering::SeqCst);
                speech.paste_next.store(false, Ordering::SeqCst);
                let _ = app.emit("speech-error", params);
            }
            other => {
                push_log(&mut lock(&speech.inner), format!("[quantvoice] {other}: {params}"));
            }
        }
    }
    // EOF: this reader's engine is gone. A restart may already have put a new
    // engine in `inner.proc` (or `kill` took this one and reset the state):
    // only an entry with this reader's pid is cleared, and its wait happens
    // after the lock is released — waiting on a live engine under the lock
    // hung every status, start and kill.
    if let Some(speech) = app.try_state::<Speech>() {
        let mut inner = lock(&speech.inner);
        let Some(mut ours) = take_proc(&mut inner, pid) else { return };
        inner.ready = false;
        inner.configured = false;
        inner.phase = "offline".into();
        inner.pending.clear();
        push_log(&mut inner, "[quantvoice] exited".into());
        drop(inner);
        speech.recording.store(false, Ordering::SeqCst);
        let _ = ours.child.wait();
    }
    qs_core::processes::mark_stopped(&app, PROCESS_ID);
    let _ = app.emit("speech-state", json!({ "phase": "offline" }));
}

fn request(speech: &Speech, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
    let rx = {
        let mut inner = lock(&speech.inner);
        if !proc_alive(&mut inner) {
            return Err("the QuantVoice engine is not running".into());
        }
        inner.next_id += 1;
        let id = inner.next_id;
        let (tx, rx) = mpsc::channel();
        inner.pending.insert(id, tx);
        let line = json!({ "id": id, "method": method, "params": params }).to_string();
        let proc = inner.proc.as_mut().ok_or("no engine")?;
        proc.stdin
            .write_all(format!("{line}\n").as_bytes())
            .and_then(|()| proc.stdin.flush())
            .map_err(|e| format!("could not talk to the QuantVoice engine: {e}"))?;
        rx
    };
    let reply = rx.recv_timeout(timeout).map_err(|_| format!("the QuantVoice engine did not answer `{method}` in time"))?;
    if let Some(err) = reply.get("error").and_then(Value::as_str) {
        return Err(err.to_string());
    }
    Ok(reply.get("result").cloned().unwrap_or(Value::Null))
}

/// Hand the engine the current settings; it loads the model in the background.
fn configure(speech: &Speech) -> Result<Value, String> {
    let c = read_config();
    let params = json!({
        "model": c.speech_model,
        "device": c.speech_device,
        "language": c.speech_language,
        "live": c.speech_live_preview,
        "inputDevice": c.speech_input_device,
    });
    let r = request(speech, "configure", params, REQUEST_TIMEOUT)?;
    lock(&speech.inner).configured = true;
    Ok(r)
}

fn ensure_configured(app: &AppHandle, speech: &Speech) -> Result<(), String> {
    ensure_running(app, speech)?;
    if !lock(&speech.inner).configured {
        configure(speech)?;
    }
    Ok(())
}

pub fn start_recording(app: &AppHandle, speech: &Speech, via_hotkey: bool) -> Result<(), String> {
    ensure_configured(app, speech)?;
    if speech.recording.swap(true, Ordering::SeqCst) {
        return Err("already recording".into());
    }
    speech.via_hotkey.store(via_hotkey, Ordering::SeqCst);
    speech.paste_next.store(false, Ordering::SeqCst);
    if let Err(e) = request(speech, "start", json!({}), REQUEST_TIMEOUT) {
        speech.recording.store(false, Ordering::SeqCst);
        return Err(e);
    }
    Ok(())
}

/// Stop and transcribe; the words arrive as a `speech-result` event. A
/// hotkey take is pasted where the cursor is.
pub fn stop_recording(speech: &Speech) -> Result<(), String> {
    if !speech.recording.load(Ordering::SeqCst) {
        return Err("not recording".into());
    }
    let via_hotkey = speech.via_hotkey.load(Ordering::SeqCst);
    speech.paste_next.store(via_hotkey, Ordering::SeqCst);
    request(speech, "stop", json!({}), REQUEST_TIMEOUT)?;
    Ok(())
}

pub fn cancel_recording(speech: &Speech) -> Result<(), String> {
    speech.paste_next.store(false, Ordering::SeqCst);
    speech.recording.store(false, Ordering::SeqCst);
    request(speech, "cancel", json!({}), REQUEST_TIMEOUT)?;
    Ok(())
}

// ── Setup: the venv and its packages ──

fn setup_line(app: &AppHandle, speech: &Speech, phase: &str, line: impl Into<String>) {
    let line = line.into();
    {
        let mut s = lock(&speech.setup);
        s.phase = phase.into();
        if s.lines.len() >= SETUP_LINES_CAP {
            s.lines.remove(0);
        }
        s.lines.push(line.clone());
    }
    let _ = app.emit("speech-setup", json!({ "phase": phase, "line": line }));
}

/// Run a command, streaming its output lines into the setup log.
fn run_streaming(app: &AppHandle, speech: &Speech, phase: &str, mut cmd: Command) -> Result<(), String> {
    no_window(&mut cmd);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("{e}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel::<String>();
    let mut readers = Vec::new();
    for stream in [stdout.map(|s| Box::new(s) as Box<dyn std::io::Read + Send>), stderr.map(|s| Box::new(s) as Box<dyn std::io::Read + Send>)].into_iter().flatten() {
        let tx = tx.clone();
        readers.push(std::thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        }));
    }
    drop(tx);
    for line in rx {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            setup_line(app, speech, phase, trimmed.to_string());
        }
    }
    for r in readers {
        let _ = r.join();
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("exited with {status}"))
    }
}

/// A CPython 3.9–3.13 to build the venv from, when `uv` is not around.
fn base_python() -> Option<Vec<String>> {
    let mut candidates: Vec<Vec<String>> = Vec::new();
    if let Ok(p) = std::env::var("QUANTSUITE_PYTHON") {
        if !p.trim().is_empty() {
            candidates.push(vec![p]);
        }
    }
    if cfg!(windows) {
        for v in ["-3.12", "-3.11", "-3.13", "-3.10"] {
            candidates.push(vec!["py".into(), v.into()]);
        }
    }
    candidates.push(vec!["python3".into()]);
    candidates.push(vec!["python".into()]);
    for c in candidates {
        let mut cmd = Command::new(&c[0]);
        cmd.args(&c[1..]).args(["-c", "import sys; print(sys.version_info[0], sys.version_info[1])"]);
        no_window(&mut cmd);
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout);
                let mut it = s.split_whitespace();
                let major: u32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                let minor: u32 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                if major == 3 && (9..=13).contains(&minor) {
                    return Some(c);
                }
            }
        }
    }
    None
}

fn run_setup(app: &AppHandle, speech: &Speech, cuda: bool) -> Result<(), String> {
    let p = paths(app)?;
    let req = p.sidecar.join(SIDECAR_MARKER).join("requirements.txt");
    let req_cuda = p.sidecar.join(SIDECAR_MARKER).join("requirements-cuda.txt");
    if !req.is_file() {
        return Err(format!("{} is missing", req.display()));
    }
    let uv = which("uv");
    if !p.python.is_file() {
        let _ = std::fs::create_dir_all(p.venv.parent().unwrap_or(&p.venv));
        setup_line(app, speech, "venv", format!("creating the Python environment at {}", p.venv.display()));
        let mut done = false;
        if let Some(uv) = &uv {
            let mut cmd = Command::new(uv);
            cmd.args(["venv", "--python", "3.12", "--seed"]).arg(&p.venv);
            match run_streaming(app, speech, "venv", cmd) {
                Ok(()) => done = true,
                Err(e) => setup_line(app, speech, "venv", format!("uv could not create the venv ({e}); trying python -m venv")),
            }
        }
        if !done {
            let base = base_python().ok_or("no Python 3.9–3.13 found (install Python 3.12 or uv, or set QUANTSUITE_PYTHON)")?;
            setup_line(app, speech, "venv", format!("using {}", base.join(" ")));
            let mut cmd = Command::new(&base[0]);
            cmd.args(&base[1..]).args(["-m", "venv"]).arg(&p.venv);
            run_streaming(app, speech, "venv", cmd).map_err(|e| format!("python -m venv failed: {e}"))?;
        }
        if !p.python.is_file() {
            return Err(format!("the venv was created but {} is missing", p.python.display()));
        }
    }
    setup_line(app, speech, "install", "installing faster-whisper, sounddevice, numpy (this downloads a few hundred MB once)");
    let install = |phase: &str, file: &Path| -> Result<(), String> {
        let mut cmd = if let Some(uv) = &uv {
            let mut c = Command::new(uv);
            c.args(["pip", "install", "--python"]).arg(&p.python).arg("-r").arg(file);
            c
        } else {
            let mut c = Command::new(&p.python);
            c.args(["-m", "pip", "install", "--progress-bar", "off", "-r"]).arg(file);
            c
        };
        cmd.env("PYTHONIOENCODING", "utf-8");
        run_streaming(app, speech, phase, cmd).map_err(|e| format!("installing {} failed: {e}", file.display()))
    };
    install("install", &req)?;
    if cuda {
        if req_cuda.is_file() {
            setup_line(app, speech, "cuda", "installing the CUDA runtime wheels (cuBLAS, cuDNN — about 700 MB)");
            install("cuda", &req_cuda)?;
        } else {
            setup_line(app, speech, "cuda", "requirements-cuda.txt is missing; skipping the CUDA wheels");
        }
    }
    std::fs::write(&p.marker, requirements_hash(&p, cuda)).map_err(|e| format!("marker: {e}"))?;
    setup_line(app, speech, "done", "QuantVoice is installed");
    Ok(())
}

/// The whole setup on a background thread; progress arrives as
/// `speech-setup` events, the outcome in the status. Starts the engine and
/// loads the model afterwards, so the first recording finds it warm.
pub fn setup_in_background(app: &AppHandle, cuda: bool) -> Result<(), String> {
    let speech = app.try_state::<Speech>().ok_or("speech state missing")?;
    {
        let mut s = lock(&speech.setup);
        if s.busy {
            return Err("setup is already running".into());
        }
        *s = SetupState { busy: true, phase: "venv".into(), error: None, lines: Vec::new() };
    }
    let app = app.clone();
    std::thread::Builder::new()
        .name("quantvoice-setup".into())
        .spawn(move || {
            let speech = app.state::<Speech>();
            let outcome = run_setup(&app, &speech, cuda);
            {
                let mut s = lock(&speech.setup);
                s.busy = false;
                match &outcome {
                    Ok(()) => s.phase = "done".into(),
                    Err(e) => {
                        s.phase = "error".into();
                        s.error = Some(e.clone());
                    }
                }
            }
            match outcome {
                Ok(()) => {
                    let _ = app.emit("speech-setup", json!({ "phase": "done", "line": "installed" }));
                    // A fresh venv, a fresh engine: whatever ran before is stale.
                    kill(&app, &speech);
                    if let Err(e) = ensure_configured(&app, &speech) {
                        let _ = app.emit("speech-error", json!({ "message": e }));
                    }
                }
                Err(e) => {
                    let _ = app.emit("speech-setup", json!({ "phase": "error", "line": e }));
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ── The hotkey ──

/// A Windows global hotkey belongs to ONE process, and the installed suite,
/// every dev build and every QA app default to the same one. So:
///
/// - a development build (debug) leaves it to the installed app, unless
///   `QUANTSUITE_DEV_HOTKEY=1` asks for it to test the hotkey there;
/// - a hotkey another program holds is retried every [`HOTKEY_RETRY`] and
///   taken the moment it is free — before, one failed attempt at startup
///   (the installed app restarting while a dev build ran) lost it for good,
///   which looked like the hotkey uninstalling itself.
pub const HOTKEY_RETRY: Duration = Duration::from_secs(10);

/// The variable that lets a development build take the global hotkey.
pub const DEV_HOTKEY_VAR: &str = "QUANTSUITE_DEV_HOTKEY";

/// Whether this build registers the global hotkey: always in release, in a
/// debug build only with `QUANTSUITE_DEV_HOTKEY=1`.
fn hotkey_enabled(debug_build: bool, dev_var: Option<&std::ffi::OsStr>) -> bool {
    !debug_build || dev_var.is_some_and(|v| v == "1")
}

/// Whether the watcher should try again: the configured hotkey is not held
/// by this process.
fn needs_registration(held: Option<&str>, error: Option<&str>, configured: &str) -> bool {
    error.is_some() || held != Some(configured.trim())
}

/// The reason in the status, for people: who has the key, what happens next.
fn hotkey_problem(hotkey: &str, error: &str) -> String {
    if error.to_lowercase().contains("already registered") {
        format!("{hotkey} is held by another program — QuantSuite takes it as soon as it is free (or pick another one in Settings)")
    } else {
        format!("{hotkey}: {error}")
    }
}

/// Register the configured hotkey, replacing the previous one; whether it is
/// held now. A hotkey another program owns shows up as `hotkeyError` in the
/// status, and the watcher started in [`init`] keeps trying.
pub fn register_hotkey(app: &AppHandle, speech: &Speech, hotkey: &str) -> bool {
    // The watcher and a settings change must not interleave the
    // unregister / register pair.
    static REGISTERING: Mutex<()> = Mutex::new(());
    let _serial = lock(&REGISTERING);
    let hotkey = hotkey.trim().to_string();
    let previous = lock(&speech.hotkey).take();
    if let Some(prev) = previous {
        let _ = app.global_shortcut().unregister(prev.as_str());
    }
    if !hotkey_enabled(cfg!(debug_assertions), std::env::var_os(DEV_HOTKEY_VAR).as_deref()) {
        *lock(&speech.hotkey_error) = Some(format!(
            "{hotkey} is off in development builds — the installed QuantSuite keeps it ({DEV_HOTKEY_VAR}=1 turns it on here)"
        ));
        return false;
    }
    let result = app.global_shortcut().on_shortcut(hotkey.as_str(), |app, _shortcut, event| {
        let app = app.clone();
        match event.state() {
            ShortcutState::Pressed => {
                std::thread::spawn(move || on_press(&app));
            }
            ShortcutState::Released => {
                std::thread::spawn(move || on_release(&app));
            }
        }
    });
    match result {
        Ok(()) => {
            let recovered = lock(&speech.hotkey_error).take().is_some();
            *lock(&speech.hotkey) = Some(hotkey.clone());
            if recovered {
                log::info!("quantvoice: hotkey {hotkey} registered");
                let _ = app.emit("speech-hotkey", json!({ "hotkey": hotkey, "error": null }));
            }
            true
        }
        Err(e) => {
            let problem = hotkey_problem(&hotkey, &e.to_string());
            let mut error = lock(&speech.hotkey_error);
            // Logged and announced once per new problem — the watcher retries
            // the same one every few seconds.
            if error.as_deref() != Some(problem.as_str()) {
                log::warn!("quantvoice: hotkey not registered: {problem}");
                let _ = app.emit("speech-hotkey", json!({ "hotkey": hotkey, "error": problem }));
            }
            *error = Some(problem);
            false
        }
    }
}

/// Keep the configured hotkey held: retry while another program has it.
fn watch_hotkey(app: AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(HOTKEY_RETRY);
        if !hotkey_enabled(cfg!(debug_assertions), std::env::var_os(DEV_HOTKEY_VAR).as_deref()) {
            continue;
        }
        let Some(speech) = app.try_state::<Speech>() else { continue };
        let config = read_config();
        let held = lock(&speech.hotkey).clone();
        let error = lock(&speech.hotkey_error).clone();
        if needs_registration(held.as_deref(), error.as_deref(), &config.speech_hotkey) {
            register_hotkey(&app, &speech, &config.speech_hotkey);
        }
    });
}

/// A press while a take runs ends it (the second press of a tapped take).
/// That press is used up: its release must not stop the take a second time —
/// the flag stays up while the take is transcribed, and the second stop
/// failed with "not recording" after every tapped take.
fn press_ends_take(speech: &Speech) -> bool {
    let mut pressed_at = lock(&speech.pressed_at);
    if speech.recording.load(Ordering::SeqCst) {
        *pressed_at = None;
        return true;
    }
    *pressed_at = Some(Instant::now());
    false
}

/// A release ends a hotkey take held for `HOLD` or longer (push-to-talk),
/// once. A tap keeps recording until the next press.
fn release_ends_take(speech: &Speech) -> bool {
    if !speech.recording.load(Ordering::SeqCst) || !speech.via_hotkey.load(Ordering::SeqCst) {
        return false;
    }
    let mut pressed_at = lock(&speech.pressed_at);
    match *pressed_at {
        Some(t) if t.elapsed() >= HOLD => {
            *pressed_at = None;
            true
        }
        _ => false,
    }
}

fn on_press(app: &AppHandle) {
    let Some(speech) = app.try_state::<Speech>() else { return };
    if press_ends_take(&speech) {
        if let Err(e) = stop_recording(&speech) {
            let _ = app.emit("speech-error", json!({ "message": e }));
        }
        return;
    }
    if let Err(e) = start_recording(app, &speech, true) {
        let _ = app.emit("speech-error", json!({ "message": e }));
    }
}

fn on_release(app: &AppHandle) {
    let Some(speech) = app.try_state::<Speech>() else { return };
    if release_ends_take(&speech) {
        if let Err(e) = stop_recording(&speech) {
            let _ = app.emit("speech-error", json!({ "message": e }));
        }
    }
}

// ── Putting the words at the cursor ──

/// `paste`: clipboard, then Ctrl+V into the front window. `type`: typed as
/// keystrokes (for the odd app where Ctrl+V is not paste). `clipboard`:
/// copy only. Modifier keys still held from the hotkey are waited out
/// first, so the paste is not a Ctrl+Shift+V.
pub fn insert_text(app: &AppHandle, text: &str, mode: &str) -> Result<(), String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    if mode != "type" {
        app.clipboard().write_text(text.to_string()).map_err(|e| e.to_string())?;
    }
    if mode == "clipboard" {
        return Ok(());
    }
    #[cfg(windows)]
    {
        wait_modifiers_released();
        std::thread::sleep(Duration::from_millis(40));
        if mode == "type" {
            type_unicode(text);
        } else {
            send_ctrl_v();
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = mode;
        Ok(())
    }
}

#[cfg(windows)]
fn wait_modifiers_released() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT};
    let deadline = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < deadline {
        let down = [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
            .iter()
            .any(|vk| unsafe { GetAsyncKeyState(i32::from(vk.0)) } as u16 & 0x8000 != 0);
        if !down {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
fn key(vk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY, up: bool) -> windows::Win32::UI::Input::KeyboardAndMouse::INPUT {
    use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP};
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, time: 0, dwExtraInfo: 0 },
        },
    }
}

#[cfg(windows)]
fn send_ctrl_v() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT, VK_CONTROL, VK_V};
    let inputs = [key(VK_CONTROL, false), key(VK_V, false), key(VK_V, true), key(VK_CONTROL, true)];
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

#[cfg(windows)]
fn type_unicode(text: &str) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, VIRTUAL_KEY};
    let unit = |code: u16, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: code,
                dwFlags: if up { KEYEVENTF_UNICODE | KEYEVENTF_KEYUP } else { KEYEVENTF_UNICODE },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let mut batch: Vec<INPUT> = Vec::with_capacity(64);
    for code in text.encode_utf16() {
        batch.push(unit(code, false));
        batch.push(unit(code, true));
        if batch.len() >= 64 {
            unsafe {
                SendInput(&batch, std::mem::size_of::<INPUT>() as i32);
            }
            batch.clear();
            std::thread::sleep(Duration::from_millis(4));
        }
    }
    if !batch.is_empty() {
        unsafe {
            SendInput(&batch, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

// ── Plugin glue ──

/// Called from the plugin's setup: the state, the process-register entry,
/// the hotkey, and the shutdown hook that kills the engine.
pub fn init(app: &AppHandle) {
    app.manage(Speech::default());
    qs_core::processes::announce(
        app,
        qs_core::processes::ProcessInfo::new(PROCESS_ID, "hud", "QuantVoice — Whisper engine")
            .start_with("plugin:hud|speech_engine_start")
            .stop_with("plugin:hud|speech_engine_stop")
            .logs_with("plugin:hud|speech_engine_logs"),
    );
    let config = read_config();
    if let Some(speech) = app.try_state::<Speech>() {
        register_hotkey(app, &speech, &config.speech_hotkey);
    }
    watch_hotkey(app.clone());
    let handle = app.clone();
    qs_core::shutdown::on_shutdown(
        app,
        "hud:voice",
        Box::new(move || {
            if let Some(speech) = handle.try_state::<Speech>() {
                let mut inner = lock(&speech.inner);
                if let Some(mut p) = inner.proc.take() {
                    let _ = p.child.kill();
                }
            }
        }),
    );
}

// ── Commands ──

#[tauri::command(async)]
pub fn speech_status(app: AppHandle, state: tauri::State<'_, Speech>) -> SpeechStatus {
    status(&app, &state)
}

/// Create the venv, install the packages, start the engine, load the model.
/// Returns at once; progress comes as `speech-setup` events.
#[tauri::command(async)]
pub fn speech_setup(app: AppHandle, cuda: Option<bool>) -> Result<(), String> {
    setup_in_background(&app, cuda.unwrap_or(false))
}

#[tauri::command(async)]
pub fn speech_start(app: AppHandle, state: tauri::State<'_, Speech>) -> Result<(), String> {
    start_recording(&app, &state, false)
}

#[tauri::command(async)]
pub fn speech_stop(state: tauri::State<'_, Speech>) -> Result<(), String> {
    stop_recording(&state)
}

#[tauri::command(async)]
pub fn speech_cancel(state: tauri::State<'_, Speech>) -> Result<(), String> {
    cancel_recording(&state)
}

#[tauri::command(async)]
pub fn speech_devices(app: AppHandle, state: tauri::State<'_, Speech>) -> Result<Value, String> {
    ensure_running(&app, &state)?;
    request(&state, "devices", json!({}), REQUEST_TIMEOUT)
}

/// The settings changed: re-register the hotkey and hand the engine the
/// new model/device/language if it runs.
#[tauri::command(async)]
pub fn speech_apply_settings(app: AppHandle, state: tauri::State<'_, Speech>) -> Result<SpeechStatus, String> {
    let config = read_config();
    let held = lock(&state.hotkey).clone();
    let error = lock(&state.hotkey_error).clone();
    if needs_registration(held.as_deref(), error.as_deref(), &config.speech_hotkey) {
        register_hotkey(&app, &state, &config.speech_hotkey);
    }
    let running = proc_alive(&mut lock(&state.inner));
    if running {
        configure(&state)?;
    }
    Ok(status(&app, &state))
}

#[tauri::command(async)]
pub fn speech_engine_start(app: AppHandle, state: tauri::State<'_, Speech>) -> Result<(), String> {
    ensure_configured(&app, &state)
}

#[tauri::command(async)]
pub fn speech_engine_stop(app: AppHandle, state: tauri::State<'_, Speech>) -> Result<(), String> {
    kill(&app, &state);
    Ok(())
}

#[tauri::command(async)]
pub fn speech_engine_logs(state: tauri::State<'_, Speech>, limit: Option<usize>) -> Vec<String> {
    let inner = lock(&state.inner);
    let n = limit.unwrap_or(200).min(inner.logs.len());
    inner.logs.iter().skip(inner.logs.len() - n).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_normalizes_legacy_values() {
        // The Windows engine's `en-US` (its default) must not pin Whisper to English.
        let c: SpeechConfig = serde_json::from_str(r#"{ "speechLanguage": "en-US", "speechDevice": "gpu", "speechInsert": "" }"#).unwrap();
        let c = c.normalized();
        assert_eq!(c.speech_language, "auto");
        assert_eq!(c.speech_device, "auto");
        assert_eq!(c.speech_insert, "paste");
        assert_eq!(c.speech_hotkey, DEFAULT_HOTKEY);
        assert_eq!(c.speech_model, "small");
        let s: SpeechConfig = serde_json::from_str(r#"{ "speechLanguage": "system", "windowPosition": "left" }"#).unwrap();
        assert_eq!(s.normalized().speech_language, "auto");
        for (raw, want) in [("de-DE", "auto"), ("de_DE", "auto"), ("", "auto"), ("Auto", "auto"), ("DE", "de"), (" en ", "en")] {
            assert_eq!(normalize_language(raw), want, "{raw:?}");
        }
        let plain: SpeechConfig = serde_json::from_str("{}").unwrap();
        assert!(plain.normalized().speech_live_preview);
    }

    #[test]
    fn take_in_flight_follows_the_engine_flags_then_the_phase() {
        // The model finished loading while recording: the flag counts, whatever the phase says.
        assert!(take_in_flight(&json!({ "phase": "ready", "recording": true })));
        assert!(take_in_flight(&json!({ "phase": "error", "transcribing": true })));
        assert!(take_in_flight(&json!({ "phase": "recording" })));
        assert!(take_in_flight(&json!({ "phase": "transcribing", "recording": false })));
        assert!(!take_in_flight(&json!({ "phase": "ready", "recording": false, "transcribing": false })));
        assert!(!take_in_flight(&json!({ "phase": "loading" })));
    }

    #[test]
    fn requirements_hash_is_stable_and_distinguishes_cuda() {
        let dir = std::env::temp_dir().join(format!("qs-voice-hash-{}", std::process::id()));
        let pkg = dir.join(SIDECAR_MARKER);
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("requirements.txt"), "faster-whisper>=1.2\n").unwrap();
        std::fs::write(pkg.join("requirements-cuda.txt"), "nvidia-cudnn-cu12\n").unwrap();
        let p = Paths { sidecar: dir.clone(), venv: dir.join("v"), python: dir.join("v/p"), models: dir.join("m"), marker: dir.join("v/.m") };
        let a = requirements_hash(&p, false);
        let b = requirements_hash(&p, true);
        assert_eq!(a, requirements_hash(&p, false));
        assert_ne!(a, b);
        assert_eq!(a.len(), 16);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_release_builds_take_the_hotkey_unless_a_dev_build_asks() {
        use std::ffi::OsStr;
        assert!(hotkey_enabled(false, None), "the installed app always registers it");
        assert!(!hotkey_enabled(true, None), "a dev or QA build leaves it to the installed app");
        assert!(!hotkey_enabled(true, Some(OsStr::new("0"))));
        assert!(hotkey_enabled(true, Some(OsStr::new("1"))));
    }

    #[test]
    fn the_watcher_retries_until_the_configured_hotkey_is_held() {
        assert!(!needs_registration(Some("Ctrl+Shift+Space"), None, "Ctrl+Shift+Space"));
        assert!(!needs_registration(Some("Ctrl+Shift+Space"), None, " Ctrl+Shift+Space "), "the config is trimmed like the registration");
        // Lost at startup to another instance: nothing held, an error noted.
        assert!(needs_registration(None, Some("held by another program"), "Ctrl+Shift+Space"));
        // Changed in Settings.
        assert!(needs_registration(Some("Ctrl+Shift+Space"), None, "Alt+Space"));
        assert!(needs_registration(None, None, "Ctrl+Shift+Space"));
    }

    #[test]
    fn a_held_hotkey_reads_as_temporary() {
        let held = hotkey_problem("Ctrl+Shift+Space", "HotKey { mods: CONTROL | SHIFT, key: Space, id: 1 } already registered");
        assert!(held.starts_with("Ctrl+Shift+Space is held by another program"), "{held}");
        assert!(held.contains("as soon as it is free"));
        assert_eq!(hotkey_problem("Ctrl+Nope", "Couldn't recognize \"Nope\" as a valid key"), "Ctrl+Nope: Couldn't recognize \"Nope\" as a valid key");
    }

    fn hotkey_take(pressed: Duration) -> Speech {
        let speech = Speech::default();
        speech.recording.store(true, Ordering::SeqCst);
        speech.via_hotkey.store(true, Ordering::SeqCst);
        *lock(&speech.pressed_at) = Instant::now().checked_sub(pressed);
        speech
    }

    #[test]
    fn the_press_that_ends_a_tapped_take_does_not_stop_it_again_on_release() {
        // Tapped long ago, still recording: the second press stops it...
        let speech = hotkey_take(HOLD * 3);
        assert!(press_ends_take(&speech));
        // ...and its release, with the flag still up while the take is
        // transcribed, must not send a second stop.
        assert!(!release_ends_take(&speech));
    }

    #[test]
    fn a_held_take_stops_once_on_release_and_a_tap_keeps_recording() {
        let held = hotkey_take(HOLD * 2);
        assert!(release_ends_take(&held));
        assert!(!release_ends_take(&held), "one stop per press");

        let tapped = hotkey_take(Duration::ZERO);
        assert!(!release_ends_take(&tapped), "a tap keeps recording until the next press");

        let idle = Speech::default();
        assert!(!press_ends_take(&idle), "a press with no take starts one");
        assert!(lock(&idle.pressed_at).is_some());
    }

    #[test]
    fn an_old_reader_never_takes_a_newer_engine() {
        let mut cmd = if cfg!(windows) { Command::new("cmd") } else { Command::new("cat") };
        if cfg!(windows) {
            cmd.args(["/C", "more"]);
        }
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::null()).spawn().expect("a child to stand in for the engine");
        let stdin = child.stdin.take().expect("stdin");
        let pid = child.id();
        let mut inner = Inner { proc: Some(Proc { child, stdin }), ..Default::default() };

        assert!(take_proc(&mut inner, pid.wrapping_add(1)).is_none(), "another engine's reader leaves it alone");
        assert!(inner.proc.is_some());
        let mut ours = take_proc(&mut inner, pid).expect("its own reader takes it");
        assert!(inner.proc.is_none());
        drop(ours.stdin);
        let _ = ours.child.kill();
        let _ = ours.child.wait();
    }
}
