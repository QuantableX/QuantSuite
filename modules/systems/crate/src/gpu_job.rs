//! GPU work runs in short-lived engine processes (card b8f9cadd).
//!
//! CUDA memory belongs to the process that created the context. PyTorch has no
//! way to destroy that context, and `empty_cache` returns only the allocator's
//! free blocks: the long-lived engine kept about 285 MiB of VRAM, plus up to
//! 256 MiB of cached blocks (`smithery.batch.GPU_CACHE_KEEP_BYTES`), after
//! every backtest until its five-minute idle watchdog stopped it. With a local
//! LLM filling the card, that was enough to slow the LLM a hundredfold.
//!
//! So every engine method that may compute indicators on the GPU runs in a
//! `python -m rotation_lab` process of its own. Rust writes the one request
//! and closes stdin, so the engine's loop ends after answering, forwards the
//! progress notifications, and waits for the process to exit before the caller
//! gets the answer. Jobs run one at a time, as they queued in the single engine,
//! so there is never more than one GPU owner. The shared engine keeps the
//! methods that never touch the GPU (pair markets, universe, cache, ranking
//! archive).

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// Engine methods that may run indicators on the GPU (`smithery.batch`): a
/// backtest, a live evaluation (its snapshot plus the tracking backtest) and a
/// fund (its members' backtests).
const GPU_METHODS: [&str; 3] = ["backtest", "live", "fund"];

pub(crate) fn is_gpu_method(method: &str) -> bool {
    GPU_METHODS.contains(&method)
}

/// What a caller hears when Stop engine ended or pre-empted its job: the same
/// words a stopped shared engine gives its pending requests.
pub(crate) const STOPPED: &str = "Engine stopped before the evaluation completed.";

/// How long a job process may take to exit after answering (interpreter
/// teardown, the pair pool's shutdown, the CUDA context's release) before it
/// is killed.
const EXIT_GRACE: Duration = Duration::from_secs(30);

const EXIT_POLL: Duration = Duration::from_millis(25);

/// The one request a job process gets. Fresh process, fresh id space.
const REQUEST_ID: u64 = 1;

pub(crate) struct GpuJobs {
    /// Held for a whole job, spawn to reap: the next job's process starts only
    /// after the previous one has exited.
    turn: Mutex<()>,
    /// The running job's process, so `stop()` can kill it.
    running: Mutex<Option<Child>>,
    /// Bumped by `stop()`. A job that was queued before a stop fails instead
    /// of starting, as the shared engine's pending requests do.
    stops: AtomicU64,
    exit_grace: Duration,
}

impl GpuJobs {
    pub(crate) fn new() -> Self {
        Self::with_exit_grace(EXIT_GRACE)
    }

    fn with_exit_grace(exit_grace: Duration) -> Self {
        Self {
            turn: Mutex::new(()),
            running: Mutex::new(None),
            stops: AtomicU64::new(0),
            exit_grace,
        }
    }

    /// Kill the running job. Jobs queued behind it fail instead of starting.
    pub(crate) fn stop(&self) {
        let mut running = lock(&self.running);
        self.stops.fetch_add(1, Ordering::SeqCst);
        if let Some(child) = running.as_mut() {
            let _ = child.kill();
        }
    }

    /// Run `method` in a fresh engine process built by `cmd` and return its
    /// answer, once that process has exited. `notify` gets the engine's
    /// notifications (progress) on a reader thread, except `ready`.
    pub(crate) fn run(
        &self,
        mut cmd: Command,
        method: &str,
        params: Value,
        timeout: Duration,
        notify: impl Fn(&str, Value) + Send + 'static,
    ) -> Result<Value, String> {
        let queued_under = self.stops.load(Ordering::SeqCst);
        let _turn = lock(&self.turn);
        if self.stops.load(Ordering::SeqCst) != queued_under {
            return Err(STOPPED.into());
        }

        let started = Instant::now();
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "Failed to spawn engine ({}): {e}",
                cmd.get_program().to_string_lossy()
            )
        })?;
        let pid = child.id();
        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        {
            // Registered under the lock `stop()` takes: a stop either sees this
            // process and kills it, or happened first and is seen here.
            let mut running = lock(&self.running);
            let stopped = self.stops.load(Ordering::SeqCst) != queued_under;
            if stopped || stdin.is_none() || stdout.is_none() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(if stopped {
                    STOPPED.into()
                } else {
                    "No engine stdin/stdout".into()
                });
            }
            *running = Some(child);
        }

        if let Some(stderr) = stderr {
            thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if !line.trim().is_empty() {
                        log::warn!(target: "systems::engine", "[gpu job {pid}] {line}");
                    }
                }
            });
        }

        // Reader: the answer goes to this thread, notifications to `notify`.
        // When the process exits, stdout closes and `tx` drops.
        let (tx, rx) = mpsc::channel::<Value>();
        let ready_ms = Arc::new(AtomicU64::new(0));
        let ready_at = ready_ms.clone();
        let stdout = stdout.expect("checked above");
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                if value.get("id").and_then(Value::as_u64) == Some(REQUEST_ID) {
                    let _ = tx.send(value);
                    continue;
                }
                match value.get("method").and_then(Value::as_str) {
                    Some("ready") => {
                        let ms = started.elapsed().as_millis().max(1);
                        ready_at.store(u64::try_from(ms).unwrap_or(u64::MAX), Ordering::SeqCst);
                    }
                    Some(name) => notify(name, value.get("params").cloned().unwrap_or(Value::Null)),
                    None => {}
                }
            }
        });

        // The one request, then EOF: the engine answers it and its loop ends.
        let line =
            json!({ "id": REQUEST_ID, "method": method, "params": params }).to_string() + "\n";
        let mut stdin = stdin.expect("checked above");
        let written = stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush());
        drop(stdin);
        if let Err(e) = written {
            self.kill_running();
            self.reap(method, pid);
            return Err(format!("Write to engine: {e}"));
        }

        let answer = rx.recv_timeout(timeout);
        let answered = started.elapsed();
        if matches!(answer, Err(mpsc::RecvTimeoutError::Timeout)) {
            self.kill_running();
        }
        let status = self.reap(method, pid);
        let ready = ready_ms.load(Ordering::SeqCst);
        log::info!(
            target: "systems::engine",
            "gpu job {method} (pid {pid}): ready after {}, answered after {:.1} s, exited after {:.1} s ({})",
            if ready == 0 { "-".to_string() } else { format!("{:.1} s", ready as f64 / 1000.0) },
            answered.as_secs_f64(),
            started.elapsed().as_secs_f64(),
            status.map_or("killed".to_string(), |s| s.to_string()),
        );

        let resp = match answer {
            Ok(resp) => resp,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(format!(
                    "Engine {method} request timed out after {} seconds; the engine was stopped. Retry the evaluation.",
                    timeout.as_secs()
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if self.stops.load(Ordering::SeqCst) != queued_under {
                    return Err(STOPPED.into());
                }
                let code = status.map_or("killed".to_string(), |s| s.to_string());
                return Err(format!(
                    "The engine exited before the evaluation completed ({code}). The suite log has its output."
                ));
            }
        };
        if let Some(err) = resp.get("error").and_then(Value::as_str) {
            return Err(err.to_string());
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    fn kill_running(&self) {
        if let Some(child) = lock(&self.running).as_mut() {
            let _ = child.kill();
        }
    }

    /// Wait for the job's process to exit, killing it after the grace period,
    /// and forget it. Returns its exit status when one could be read.
    fn reap(&self, method: &str, pid: u32) -> Option<ExitStatus> {
        let deadline = Instant::now() + self.exit_grace;
        loop {
            {
                let mut running = lock(&self.running);
                let child = running.as_mut()?;
                match child.try_wait() {
                    Ok(Some(status)) => {
                        running.take();
                        return Some(status);
                    }
                    Ok(None) if Instant::now() < deadline => {}
                    _ => {
                        log::warn!(
                            target: "systems::engine",
                            "gpu job {method} (pid {pid}) did not exit {} s after answering; killed",
                            self.exit_grace.as_secs()
                        );
                        let _ = child.kill();
                        let status = child.wait().ok();
                        running.take();
                        return status;
                    }
                }
            }
            thread::sleep(EXIT_POLL);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for `python -m rotation_lab`: the same wire, one request,
    /// then whatever `mode` says. Every mode reports its pid in a progress
    /// notification before it diverges.
    const FAKE_ENGINE: &str = r#"
import json, os, sys, time
mode = sys.argv[1]
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()
send({"method": "ready", "params": {}})
req = json.loads(sys.stdin.readline())
t0 = time.time()
send({"method": "progress", "params": {"pid": os.getpid(), "value": 0.5}})
if mode == "crash": os._exit(3)
if mode == "hang": time.sleep(600)
if mode == "slow": time.sleep(0.4)
if mode == "error":
    send({"id": req["id"], "error": "boom"})
else:
    send({"id": req["id"], "result": {"pid": os.getpid(), "method": req["method"],
                                      "params": req["params"], "start": t0, "end": time.time()}})
if mode == "linger": time.sleep(600)
sys.stdin.read()
"#;

    fn fake(mode: &str) -> Command {
        // Resolved once: the probe spawns Python, which would otherwise delay
        // every job by the time a test may rely on (a queued job, say).
        static PYTHON: std::sync::OnceLock<crate::PythonCommand> = std::sync::OnceLock::new();
        let mut cmd = PYTHON.get_or_init(crate::resolve_python).command();
        cmd.args(["-c", FAKE_ENGINE, mode]);
        cmd
    }

    /// Runs `mode` and returns the outcome plus the pid from the first progress.
    fn run(jobs: &GpuJobs, mode: &str, timeout: Duration) -> (Result<Value, String>, Option<u32>) {
        let (tx, rx) = mpsc::channel();
        let outcome = jobs.run(
            fake(mode),
            "backtest",
            json!({ "x": 1 }),
            timeout,
            move |name, params| {
                if name == "progress" {
                    let _ = tx.send(params["pid"].as_u64().map(|p| p as u32));
                }
            },
        );
        (outcome, rx.try_recv().ok().flatten())
    }

    fn alive(pid: u32) -> bool {
        #[cfg(windows)]
        {
            let out = Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
                .output()
                .expect("tasklist");
            String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
        }
        #[cfg(not(windows))]
        {
            Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        }
    }

    #[test]
    fn gpu_methods_are_the_indicator_ones() {
        for method in ["backtest", "live", "fund"] {
            assert!(is_gpu_method(method), "{method}");
        }
        for method in [
            "universe",
            "pair_markets",
            "cache_stats",
            "clear_cache",
            "ranking_archive_build",
            "ping",
        ] {
            assert!(!is_gpu_method(method), "{method}");
        }
    }

    #[test]
    fn answer_comes_back_after_the_process_exited() {
        let jobs = GpuJobs::new();
        let (outcome, progress_pid) = run(&jobs, "ok", Duration::from_secs(30));
        let result = outcome.expect("answer");
        let pid = result["pid"].as_u64().expect("pid") as u32;
        assert_eq!(progress_pid, Some(pid), "progress reaches notify");
        assert_eq!(result["method"], "backtest");
        assert_eq!(result["params"], json!({ "x": 1 }));
        assert!(
            !alive(pid),
            "job process {pid} still running after the answer"
        );
        assert!(lock(&jobs.running).is_none());
    }

    #[test]
    fn engine_error_is_returned_and_the_process_is_gone() {
        let jobs = GpuJobs::new();
        let (outcome, pid) = run(&jobs, "error", Duration::from_secs(30));
        assert_eq!(outcome.unwrap_err(), "boom");
        let pid = pid.expect("pid");
        assert!(!alive(pid));
    }

    #[test]
    fn timeout_kills_the_job() {
        let jobs = GpuJobs::new();
        let started = Instant::now();
        let (outcome, pid) = run(&jobs, "hang", Duration::from_secs(2));
        let err = outcome.unwrap_err();
        assert!(err.contains("timed out after 2 seconds"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(!alive(pid.expect("pid")));
    }

    #[test]
    fn crash_is_reported_with_its_exit() {
        let jobs = GpuJobs::new();
        let (outcome, pid) = run(&jobs, "crash", Duration::from_secs(30));
        let err = outcome.unwrap_err();
        assert!(
            err.starts_with("The engine exited before the evaluation completed"),
            "{err}"
        );
        assert!(!alive(pid.expect("pid")));
    }

    #[test]
    fn a_process_that_lingers_after_answering_is_killed() {
        let jobs = GpuJobs::with_exit_grace(Duration::from_millis(500));
        let started = Instant::now();
        let (outcome, _) = run(&jobs, "linger", Duration::from_secs(30));
        let pid = outcome.expect("answer")["pid"].as_u64().expect("pid") as u32;
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(!alive(pid));
    }

    #[test]
    fn jobs_run_one_at_a_time() {
        let jobs = Arc::new(GpuJobs::new());
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let jobs = jobs.clone();
                thread::spawn(move || {
                    run(&jobs, "slow", Duration::from_secs(30))
                        .0
                        .expect("answer")
                })
            })
            .collect();
        let mut spans: Vec<(f64, f64)> = handles
            .into_iter()
            .map(|h| {
                let r = h.join().unwrap();
                (r["start"].as_f64().unwrap(), r["end"].as_f64().unwrap())
            })
            .collect();
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert!(spans[1].0 >= spans[0].1, "jobs overlapped: {spans:?}");
    }

    /// Manual check against the real engine, not run by default (it uses the
    /// GPU and market data). `QS_GPU_JOB_REQUEST` names a JSON file
    /// `{"method": ..., "params": ...}`; the answer, or `{"error": ...}`, goes
    /// to `QS_GPU_JOB_OUT`. `QS_GPU_JOB_TIMEOUT_SECS` (default 1800) tests the
    /// kill path; `QS_GPU_JOB_COPIES=n` sends n requests at once to the same
    /// runner (answers in `<out>.1`, `<out>.2`, ...). `QUANTSUITE_HOME` picks
    /// the suite whose cache and indicator library the job reads, e.g.
    /// `cargo test -p tauri-plugin-systems --lib real_engine_job -- --ignored --nocapture`.
    #[test]
    #[ignore = "runs a real engine job on the GPU; see the doc comment"]
    fn real_engine_job() {
        let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
        let request: Value = serde_json::from_str(
            &std::fs::read_to_string(var("QS_GPU_JOB_REQUEST")).expect("request file"),
        )
        .expect("request JSON");
        let number = |name: &str, default: u64| {
            std::env::var(name)
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(default)
        };
        let (timeout, copies) = (
            number("QS_GPU_JOB_TIMEOUT_SECS", 1800),
            number("QS_GPU_JOB_COPIES", 1),
        );
        let out = var("QS_GPU_JOB_OUT");
        let engine_dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../sidecars/python");
        let cache = qs_core::paths::module_dir("systems")
            .join("cache")
            .join("rotation_lab.sqlite");
        let python = crate::resolve_python();
        let jobs = Arc::new(GpuJobs::new());
        let started = Instant::now();
        let handles: Vec<_> = (1..=copies)
            .map(|copy| {
                let (jobs, request) = (jobs.clone(), request.clone());
                let cmd = crate::engine_command(&python, &engine_dir, &cache);
                let path = if copies == 1 {
                    out.clone()
                } else {
                    format!("{out}.{copy}")
                };
                thread::spawn(move || {
                    let first = Arc::new(Mutex::new(None::<f64>));
                    let seen = first.clone();
                    let outcome = jobs.run(
                        cmd,
                        request["method"].as_str().expect("method"),
                        request["params"].clone(),
                        Duration::from_secs(timeout),
                        move |name, params| {
                            lock(&seen).get_or_insert(started.elapsed().as_secs_f64());
                            if name == "progress" {
                                eprintln!(
                                    "[{:6.1} s] #{copy} {}",
                                    started.elapsed().as_secs_f64(),
                                    params["label"]
                                );
                            }
                        },
                    );
                    let first_progress = *lock(&first);
                    eprintln!(
                        "#{copy}: first progress at {:.1} s, returned at {:.1} s",
                        first_progress.unwrap_or(f64::NAN),
                        started.elapsed().as_secs_f64()
                    );
                    let body = match outcome {
                        Ok(result) => result,
                        Err(error) => json!({ "error": error }),
                    };
                    std::fs::write(path, serde_json::to_vec(&body).unwrap()).expect("write answer");
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("job thread");
        }
    }

    #[test]
    fn stop_kills_the_running_job_and_fails_the_queued_one() {
        let jobs = Arc::new(GpuJobs::new());
        let (pid_tx, pid_rx) = mpsc::channel();
        let first = {
            let jobs = jobs.clone();
            thread::spawn(move || {
                jobs.run(
                    fake("hang"),
                    "backtest",
                    json!({}),
                    Duration::from_secs(120),
                    move |name, params| {
                        if name == "progress" {
                            let _ = pid_tx.send(params["pid"].as_u64().unwrap() as u32);
                        }
                    },
                )
            })
        };
        let pid = pid_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("first job started");
        let second = {
            let jobs = jobs.clone();
            let cmd = fake("ok");
            thread::spawn(move || {
                jobs.run(
                    cmd,
                    "backtest",
                    json!({}),
                    Duration::from_secs(30),
                    |_, _| {},
                )
            })
        };
        thread::sleep(Duration::from_millis(500)); // the second job is queued on `turn`
        jobs.stop();
        assert_eq!(first.join().unwrap().unwrap_err(), STOPPED);
        assert_eq!(second.join().unwrap().unwrap_err(), STOPPED);
        assert!(!alive(pid));
        assert!(lock(&jobs.running).is_none());
    }
}
