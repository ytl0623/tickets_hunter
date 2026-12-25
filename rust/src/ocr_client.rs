//! Persistent ddddocr worker client for automatic CAPTCHA recognition.
//!
//! The worker script (`ocr_worker.py`) is embedded into the binary and launched
//! with the Python interpreter that has `ddddocr` installed (prefers the repo
//! `.venv`, then `python3` / `python`, or `TICKETS_HUNTER_PYTHON`). The model is
//! loaded once at startup (prewarmed in the background) so each CAPTCHA costs
//! only one JSON line round-trip plus a few milliseconds of ONNX inference.
//!
//! If no usable Python/ddddocr is available, calls return an error and the
//! caller falls back to manual CAPTCHA entry; nothing blocks the main loop.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::util;

const WORKER_SCRIPT: &str = include_str!("../ocr_worker.py");
const CONST_PYTHON_ENV: &str = "TICKETS_HUNTER_PYTHON";
const CONST_INIT_TIMEOUT: Duration = Duration::from_secs(20);
const CONST_CLASSIFY_TIMEOUT: Duration = Duration::from_secs(5);
const CONST_RETRY_BACKOFF: Duration = Duration::from_secs(3);

struct WorkerProc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for WorkerProc {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

struct WorkerState {
    proc: Option<WorkerProc>,
    ready: bool,
    fingerprint: String,
    profile: String,
    next_id: u64,
    last_error: Option<String>,
    last_error_logged: String,
    retry_after: Option<Instant>,
}

impl Default for WorkerState {
    fn default() -> Self {
        Self {
            proc: None,
            ready: false,
            fingerprint: String::new(),
            profile: "ibon".to_string(),
            next_id: 1,
            last_error: None,
            last_error_logged: String::new(),
            retry_after: None,
        }
    }
}

/// Cloneable handle to a lazily started, persistent OCR worker process.
#[derive(Clone, Default)]
pub struct OcrWorker {
    inner: Arc<Mutex<WorkerState>>,
    prewarm_started: Arc<AtomicBool>,
}

fn ocr_config_fingerprint(config: &Value) -> String {
    let cfg = config.get("ocr_captcha").cloned().unwrap_or(Value::Null);
    let use_universal = cfg
        .get("use_universal")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let path = cfg.get("path").and_then(Value::as_str).unwrap_or("");
    let beta = cfg.get("beta").and_then(Value::as_bool).unwrap_or(true);
    let homepage = config.get("homepage").and_then(Value::as_str).unwrap_or("");
    format!(
        "{}|{}|{}|{}|{}",
        use_universal,
        path,
        beta,
        homepage,
        util::get_app_root().display()
    )
}

fn python_candidates() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(env_py) = std::env::var(CONST_PYTHON_ENV) {
        let trimmed = env_py.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }

    let app_root = util::get_app_root();
    let mut roots: Vec<PathBuf> = vec![app_root.clone()];
    if let Some(parent) = app_root.parent() {
        roots.push(parent.to_path_buf());
    }
    for root in roots {
        #[cfg(windows)]
        {
            candidates.push(root.join(".venv").join("Scripts").join("python.exe"));
            candidates.push(root.join("venv").join("Scripts").join("python.exe"));
        }
        #[cfg(not(windows))]
        {
            candidates.push(root.join(".venv").join("bin").join("python"));
            candidates.push(root.join("venv").join("bin").join("python"));
        }
    }

    candidates.push(PathBuf::from("python3"));
    candidates.push(PathBuf::from("python"));
    candidates
}

async fn spawn_worker(config: &Value, profile: &str) -> Result<WorkerProc> {
    let app_root = util::get_app_root();
    let homepage = config.get("homepage").and_then(Value::as_str).unwrap_or("");
    let ocr_cfg = config.get("ocr_captcha").cloned().unwrap_or(Value::Null);
    let init_line = json!({
        "cmd": "init",
        "profile": profile,
        "homepage": homepage,
        "app_root": app_root.to_string_lossy(),
        "config_key": ocr_config_fingerprint(config),
        "ocr_captcha": ocr_cfg,
    })
    .to_string()
        + "\n";

    let mut last_spawn_error = String::new();
    for candidate in python_candidates() {
        let mut cmd = Command::new(&candidate);
        cmd.arg("-X")
            .arg("utf8")
            .arg("-u")
            .arg("-c")
            .arg(WORKER_SCRIPT)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            // Avoid flashing a console window when launched from a GUI parent.
            cmd.creation_flags(0x0800_0000);
        }

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(exc) => {
                last_spawn_error = format!("{}: {}", candidate.display(), exc);
                continue;
            }
        };
        let Some(stdin) = child.stdin.take() else {
            last_spawn_error = "worker stdin unavailable".to_string();
            let _ = child.start_kill();
            continue;
        };
        let Some(stdout) = child.stdout.take() else {
            last_spawn_error = "worker stdout unavailable".to_string();
            let _ = child.start_kill();
            continue;
        };
        let mut proc = WorkerProc {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        };

        if let Err(exc) = proc.stdin.write_all(init_line.as_bytes()).await {
            last_spawn_error = format!("init write failed: {}", exc);
            continue;
        }
        if let Err(exc) = proc.stdin.flush().await {
            last_spawn_error = format!("init flush failed: {}", exc);
            continue;
        }

        let resp = match tokio::time::timeout(CONST_INIT_TIMEOUT, read_json_line(&mut proc.stdout))
            .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(exc)) => {
                last_spawn_error = format!("init read failed: {}", exc);
                continue;
            }
            Err(_) => {
                last_spawn_error = "init timed out".to_string();
                continue;
            }
        };

        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            let model = resp
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let load_ms = resp.get("loadMs").and_then(Value::as_f64).unwrap_or(0.0);
            let debug = util::create_debug_logger(Some(config));
            debug.log(&format!(
                "[OCR] Worker ready: model={} (load {:.1} ms)",
                model, load_ms
            ));
            return Ok(proc);
        }
        let err = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("worker init failed")
            .to_string();
        last_spawn_error = err;
        // Try the next interpreter only if spawning ddddocr itself failed;
        // other init errors will fail the same way everywhere, but retrying is cheap.
    }

    Err(anyhow!(
        "no usable Python/ddddocr worker ({})",
        if last_spawn_error.is_empty() {
            "no interpreter found"
        } else {
            last_spawn_error.as_str()
        }
    ))
}

async fn read_json_line(stdout: &mut BufReader<ChildStdout>) -> Result<Value> {
    let mut line = String::new();
    let read = stdout.read_line(&mut line).await?;
    if read == 0 {
        return Err(anyhow!("OCR worker exited"));
    }
    serde_json::from_str(line.trim()).context("invalid JSON from OCR worker")
}

fn mark_failed(state: &mut WorkerState, err: String) {
    state.proc = None;
    state.ready = false;
    state.last_error = Some(err);
    state.retry_after = Some(Instant::now() + CONST_RETRY_BACKOFF);
}

async fn ensure_ready_locked(
    state: &mut WorkerState,
    config: &Value,
    profile: &str,
) -> Result<()> {
    let fingerprint = ocr_config_fingerprint(config);
    if !profile.is_empty() {
        state.profile = profile.to_string();
    }
    if state.ready && state.proc.is_some() && state.fingerprint == fingerprint {
        return Ok(());
    }

    if state.fingerprint != fingerprint {
        // Settings changed (model toggle/path/beta): restart with the new model.
        state.proc = None;
        state.ready = false;
        state.fingerprint = fingerprint.clone();
        state.retry_after = None;
        state.last_error_logged.clear();
    }

    if let Some(retry_at) = state.retry_after {
        if Instant::now() < retry_at {
            return Err(anyhow!(
                "{}",
                state
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "OCR worker unavailable".to_string())
            ));
        }
    }

    let startup = tokio::time::timeout(
        CONST_INIT_TIMEOUT,
        spawn_worker(config, &state.profile),
    )
        .await
        .unwrap_or_else(|_| Err(anyhow!("OCR startup timed out")));
    match startup {
        Ok(proc) => {
            state.proc = Some(proc);
            state.ready = true;
            state.fingerprint = fingerprint;
            state.last_error = None;
            state.last_error_logged.clear();
            state.retry_after = None;
            let debug = util::create_debug_logger(Some(config));
            debug.log("[OCR] Auto CAPTCHA recognition enabled");
            Ok(())
        }
        Err(exc) => {
            let err_text = format!("{:#}", exc);
            let first_time = state.last_error_logged != err_text;
            if first_time {
                util::log_line(&format!(
                    "[OCR] {}; 辨識服務尚未就緒，請手動輸入驗證碼。",
                    err_text
                ));
                state.last_error_logged = err_text.clone();
            }
            state.last_error = Some(err_text);
            state.retry_after = Some(Instant::now() + CONST_RETRY_BACKOFF);
            Err(exc)
        }
    }
}

async fn classify_locked(
    state: &mut WorkerState,
    config: &Value,
    profile: &str,
    image_b64: &str,
    white_bg: bool,
) -> Result<String> {
    let Some(mut proc) = state.proc.take() else {
        return Err(anyhow!("OCR worker not started"));
    };
    let request_id = state.next_id;
    state.next_id = state.next_id.wrapping_add(1);
    let payload = json!({
        "id": request_id,
        "profile": profile,
        "image_b64": image_b64,
        "preprocess": if white_bg { "white_bg" } else { "" },
        "config_key": ocr_config_fingerprint(config),
    })
    .to_string()
        + "\n";

    if let Err(exc) = proc.stdin.write_all(payload.as_bytes()).await {
        drop(proc);
        mark_failed(state, format!("worker write failed: {}", exc));
        return Err(anyhow!("OCR worker write failed: {}", exc));
    }
    if let Err(exc) = proc.stdin.flush().await {
        drop(proc);
        mark_failed(state, format!("worker flush failed: {}", exc));
        return Err(anyhow!("OCR worker flush failed: {}", exc));
    }

    for _ in 0..4 {
        let resp =
            match tokio::time::timeout(CONST_CLASSIFY_TIMEOUT, read_json_line(&mut proc.stdout))
                .await
            {
                Ok(Ok(v)) => v,
                Ok(Err(exc)) => {
                    drop(proc);
                    mark_failed(state, format!("worker read failed: {}", exc));
                    return Err(anyhow!("OCR worker read failed: {}", exc));
                }
                Err(_) => {
                    drop(proc);
                    mark_failed(state, "worker classify timed out".to_string());
                    return Err(anyhow!("OCR worker timed out"));
                }
            };

        if resp.get("id").and_then(Value::as_u64) != Some(request_id) {
            continue;
        }
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            let text = resp
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            state.proc = Some(proc);
            return Ok(text);
        }
        let err = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("classification failed")
            .to_string();
        state.proc = Some(proc);
        return Err(anyhow!(err));
    }
    drop(proc);
    mark_failed(state, "worker response id mismatch".to_string());
    Err(anyhow!("OCR worker response id mismatch"))
}

impl OcrWorker {
    /// Start loading the OCR model in the background so the first CAPTCHA is fast.
    pub fn prewarm(&self, config: &Value, profile: &str) {
        if self.prewarm_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = self.inner.clone();
        let cfg = config.clone();
        let profile = profile.to_string();
        tokio::spawn(async move {
            let mut guard = inner.lock().await;
            let _ = ensure_ready_locked(&mut guard, &cfg, &profile).await;
        });
    }

    /// Pass the canvas PNG directly to Python without a base64 round trip.
    /// Returns the raw OCR text (may be empty/invalid for the caller's profile).
    pub async fn recognize(
        &self,
        config: &Value,
        profile: &str,
        image_b64: &str,
        white_bg: bool,
    ) -> Result<String> {
        let mut guard = self.inner.lock().await;
        ensure_ready_locked(&mut guard, config, profile).await?;
        match tokio::time::timeout(
            CONST_CLASSIFY_TIMEOUT,
            classify_locked(&mut guard, config, profile, image_b64, white_bg),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                mark_failed(&mut guard, "OCR worker timed out".into());
                Err(anyhow!("OCR worker timed out"))
            }
        }
    }
}
