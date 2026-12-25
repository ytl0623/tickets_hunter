//! Shared native Chrome DevTools Protocol (CDP) engine, DOM helpers,
//! pause/quit mechanism, browser lifecycle, and notification utilities
//! (ported from `src/nodriver_common.py`).
//!
//! Dependency boundary: only imports `util`, `settings`, `chrome_downloader`.
//! Does NOT implement CAPTCHA solving or anti-bot/Cloudflare bypassing.

use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use crate::chrome_downloader;
use crate::settings::{
    CONST_MAXBOT_INT28_FILE, CONST_MAXBOT_INT28_QUIT_FILE, CONST_MAXBOT_LAST_URL_FILE,
    CONST_MAXBOT_QUESTION_FILE,
};
use crate::util;

pub const CONST_NATIVE_INPUT_SETTER_JS: &str = r#"
        const setNativeInputValue = (input, value) => {
            const descriptor = Object.getOwnPropertyDescriptor(
                window.HTMLInputElement.prototype, 'value');
            if (descriptor && descriptor.set) {
                descriptor.set.call(input, value);
            } else {
                input.value = value;
            }
            input.dispatchEvent(new Event('input', { bubbles: true }));
            input.dispatchEvent(new Event('change', { bubbles: true }));
            return input.value === value;
        };
"#;

#[derive(Debug, Clone)]
pub struct CdpDialogEvent {
    pub message: String,
    pub dialog_type: String,
}

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
}

/// A live CDP session attached to a Chrome page target over WebSocket.
///
/// Timeouts drop only the caller's `oneshot::Receiver`; the background reader task
/// keeps running and safely discards late responses (eliminating zendriver's
/// `InvalidStateError` listener crash).
#[derive(Clone)]
pub struct CdpTab {
    next_id: Arc<AtomicU64>,
    tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
    cached_url: Arc<RwLock<String>>,
    target_id: Arc<RwLock<String>>,
    events_tx: broadcast::Sender<CdpEvent>,
    dialogs_tx: broadcast::Sender<CdpDialogEvent>,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

impl CdpTab {
    pub async fn connect(ws_url: &str, initial_target_id: String, initial_url: String) -> Result<Self> {
        let (ws_stream, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .with_context(|| format!("Failed to connect CDP WebSocket: {}", ws_url))?;
        let (mut write, mut read) = ws_stream.split();

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let cached_url = Arc::new(RwLock::new(initial_url));
        let target_id = Arc::new(RwLock::new(initial_target_id));
        let (events_tx, _) = broadcast::channel::<CdpEvent>(256);
        let (dialogs_tx, _) = broadcast::channel::<CdpDialogEvent>(64);
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Writer task
        let closed_w = closed.clone();
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if write.send(Message::Text(msg.into())).await.is_err() {
                    break;
                }
            }
            closed_w.store(true, Ordering::SeqCst);
        });

        // Reader task
        let pending_r = pending.clone();
        let cached_url_r = cached_url.clone();
        let events_tx_r = events_tx.clone();
        let dialogs_tx_r = dialogs_tx.clone();
        let closed_r = closed.clone();
        tokio::spawn(async move {
            while let Some(frame) = read.next().await {
                let Ok(msg) = frame else {
                    break;
                };
                let text = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                let Ok(val) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                if let Some(id) = val.get("id").and_then(Value::as_u64) {
                    let sender = pending_r.lock().ok().and_then(|mut map| map.remove(&id));
                    if let Some(tx_resp) = sender {
                        if let Some(err) = val.get("error") {
                            let msg = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("CDP error");
                            let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
                            let _ = tx_resp.send(Err(anyhow!("CDP error {}: {}", code, msg)));
                        } else {
                            let result = val.get("result").cloned().unwrap_or(Value::Null);
                            let _ = tx_resp.send(Ok(result));
                        }
                    }
                } else if let Some(method) = val.get("method").and_then(Value::as_str) {
                    let params = val.get("params").cloned().unwrap_or(Value::Null);
                    if method == "Page.frameNavigated" {
                        if let Some(frame_obj) = params.get("frame") {
                            if frame_obj.get("parentId").is_none() {
                                if let Some(u) = frame_obj.get("url").and_then(Value::as_str) {
                                    if let Ok(mut guard) = cached_url_r.write() {
                                        *guard = u.to_string();
                                    }
                                }
                            }
                        }
                    } else if method == "Page.navigatedWithinDocument" {
                        if let Some(u) = params.get("url").and_then(Value::as_str) {
                            if let Ok(mut guard) = cached_url_r.write() {
                                *guard = u.to_string();
                            }
                        }
                    } else if method == "Page.javascriptDialogOpening" {
                        let dialog_msg = params
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let dialog_type = params
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("alert")
                            .to_string();
                        let _ = dialogs_tx_r.send(CdpDialogEvent {
                            message: dialog_msg,
                            dialog_type,
                        });
                    }
                    let _ = events_tx_r.send(CdpEvent {
                        method: method.to_string(),
                        params,
                    });
                }
            }
            closed_r.store(true, Ordering::SeqCst);
            if let Ok(mut map) = pending_r.lock() {
                for (_, tx_resp) in map.drain() {
                    let _ = tx_resp.send(Err(anyhow!("CDP WebSocket closed")));
                }
            }
        });

        let tab = Self {
            next_id: Arc::new(AtomicU64::new(1)),
            tx,
            pending,
            cached_url,
            target_id,
            events_tx,
            dialogs_tx,
            closed,
        };

        // Enable Page events for cached URL updates and JS dialog notifications
        let _ = tab.send("Page.enable", json!({}), Duration::from_secs(3)).await;
        Ok(tab)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn cached_url(&self) -> String {
        self.cached_url
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn set_cached_url(&self, url: &str) {
        if let Ok(mut guard) = self.cached_url.write() {
            *guard = url.to_string();
        }
    }

    pub fn target_id(&self) -> String {
        self.target_id
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn subscribe_dialogs(&self) -> broadcast::Receiver<CdpDialogEvent> {
        self.dialogs_tx.subscribe()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events_tx.subscribe()
    }

    pub async fn send(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        if self.is_closed() {
            return Err(anyhow!("CDP connection is closed"));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| anyhow!("CDP pending map poisoned"))?;
            map.insert(id, resp_tx);
        }

        let payload = json!({
            "id": id,
            "method": method,
            "params": params
        })
        .to_string();

        if self.tx.send(payload).is_err() {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&id);
            }
            return Err(anyhow!("Failed to enqueue CDP message"));
        }

        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("CDP response channel dropped")),
            Err(_) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&id);
                }
                Err(anyhow!("CDP timeout on {}", method))
            }
        }
    }

    /// Evaluate a JS expression via `Runtime.evaluate` and return its JSON value.
    pub async fn evaluate(&self, expression: &str) -> Result<Value> {
        self.evaluate_with_timeout(expression, Duration::from_secs(3)).await
    }

    pub async fn evaluate_with_timeout(&self, expression: &str, timeout: Duration) -> Result<Value> {
        let res = self
            .send(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true
                }),
                timeout,
            )
            .await?;

        if let Some(exc) = res.get("exceptionDetails") {
            let text = exc
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("JS evaluation exception");
            return Err(anyhow!("Runtime.evaluate failed: {}", text));
        }
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// Trigger CDP `Page.navigate` immediately without blocking on idle events.
    pub async fn navigate(&self, target_url: &str) -> Result<()> {
        self.send(
            "Page.navigate",
            json!({ "url": target_url }),
            Duration::from_secs(5),
        )
        .await?;
        Ok(())
    }

    pub async fn reload(&self) -> Result<()> {
        self.send("Page.reload", json!({}), Duration::from_secs(5))
            .await?;
        Ok(())
    }

    pub async fn handle_javascript_dialog(&self, accept: bool) -> Result<()> {
        self.send(
            "Page.handleJavaScriptDialog",
            json!({ "accept": accept }),
            Duration::from_secs(2),
        )
        .await?;
        Ok(())
    }

    pub async fn set_blocked_urls(&self, urls: &[String]) -> Result<()> {
        self.send("Network.enable", json!({}), Duration::from_secs(3)).await?;
        self.send(
            "Network.setBlockedURLs",
            json!({ "urls": urls }),
            Duration::from_secs(3),
        )
        .await?;
        Ok(())
    }

    /// Native CDP DOM query (`DOM.getDocument` + `DOM.querySelector`).
    pub async fn query_selector(&self, selector: &str) -> Result<Option<i64>> {
        let doc = self
            .send(
                "DOM.getDocument",
                json!({ "depth": 1, "pierce": true }),
                Duration::from_secs(2),
            )
            .await?;
        let root_id = doc
            .get("root")
            .and_then(|r| r.get("nodeId"))
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow!("Missing root nodeId"))?;
        let q = self
            .send(
                "DOM.querySelector",
                json!({ "nodeId": root_id, "selector": selector }),
                Duration::from_secs(2),
            )
            .await?;
        let node_id = q.get("nodeId").and_then(Value::as_i64).unwrap_or(0);
        if node_id > 0 {
            Ok(Some(node_id))
        } else {
            Ok(None)
        }
    }

    /// Native CDP click using `DOM.getBoxModel` + `Input.dispatchMouseEvent`.
    pub async fn click_node(&self, node_id: i64) -> Result<()> {
        let model = self
            .send(
                "DOM.getBoxModel",
                json!({ "nodeId": node_id }),
                Duration::from_secs(2),
            )
            .await?;
        let content = model
            .get("model")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("Missing box model content"))?;
        if content.len() < 8 {
            return Err(anyhow!("Invalid box model quad"));
        }
        let x = (content[0].as_f64().unwrap_or(0.0) + content[4].as_f64().unwrap_or(0.0)) / 2.0;
        let y = (content[1].as_f64().unwrap_or(0.0) + content[5].as_f64().unwrap_or(0.0)) / 2.0;
        self.click_at(x, y).await
    }

    pub async fn click_at(&self, x: f64, y: f64) -> Result<()> {
        self.send(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1
            }),
            Duration::from_secs(2),
        )
        .await?;
        self.send(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1
            }),
            Duration::from_secs(2),
        )
        .await?;
        Ok(())
    }

    pub async fn resize_window(&self, width: u32, height: u32) -> Result<()> {
        let target_id = self.target_id();
        if target_id.is_empty() {
            return Ok(());
        }
        let win = self
            .send(
                "Browser.getWindowForTarget",
                json!({ "targetId": target_id }),
                Duration::from_secs(2),
            )
            .await?;
        if let Some(window_id) = win.get("windowId").and_then(Value::as_i64) {
            let _ = self
                .send(
                    "Browser.setWindowBounds",
                    json!({
                        "windowId": window_id,
                        "bounds": { "width": width, "height": height }
                    }),
                    Duration::from_secs(2),
                )
                .await;
        }
        Ok(())
    }
}

/// Manages the spawned Chrome process (or connection to an existing one) and its CDP port.
pub struct CdpBrowser {
    pub port: u16,
    pub main_tab: CdpTab,
    child: Option<Child>,
    _user_data_dir: Option<TempDir>,
}

impl CdpBrowser {
    pub async fn start(config: &Value, mcp_connect_port: Option<u16>) -> Result<Self> {
        if let Some(port) = mcp_connect_port {
            let (ws_url, target_id, url) = wait_for_page_target(port, None, Duration::from_secs(10)).await?;
            let main_tab = CdpTab::connect(&ws_url, target_id, url).await?;
            return Ok(Self {
                port,
                main_tab,
                child: None,
                _user_data_dir: None,
            });
        }

        let webdriver_dir = util::get_app_root().join(chrome_downloader::DEFAULT_CHROME_DIR);
        let chrome_path = chrome_downloader::ensure_chrome_available(&webdriver_dir, false).await?;

        let port = pick_free_port()?;
        let user_data_dir = TempDir::new().context("Failed to create Chrome user-data-dir")?;
        overwrite_chrome_prefs(user_data_dir.path())?;

        let headless = config
            .get("advanced")
            .and_then(|a| a.get("headless"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let proxy = config
            .get("advanced")
            .and_then(|a| a.get("proxy_server_port"))
            .and_then(Value::as_str)
            .unwrap_or("");

        let mut args = get_nodriver_browser_args();
        args.push(format!("--remote-debugging-port={}", port));
        args.push("--remote-debugging-address=127.0.0.1".to_string());
        args.push(format!("--user-data-dir={}", user_data_dir.path().display()));
        if headless {
            args.push("--headless=new".to_string());
        }
        if proxy.len() > 2 {
            args.push(format!("--proxy-server={}", proxy));
        }
        args.push("about:blank".to_string());

        let child = Command::new(&chrome_path)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Failed to spawn Chrome at {}", chrome_path.display()))?;

        let (ws_url, target_id, url) = wait_for_page_target(port, None, Duration::from_secs(15)).await?;
        let main_tab = CdpTab::connect(&ws_url, target_id, url).await?;

        Ok(Self {
            port,
            main_tab,
            child: Some(child),
            _user_data_dir: Some(user_data_dir),
        })
    }

    pub async fn page_by_id(&self, id: &str) -> Result<CdpTab> {
        if id == self.main_tab.target_id() && !self.main_tab.is_closed() {
            return Ok(self.main_tab.clone());
        }
        let (ws, target, url) = wait_for_page_target(self.port, Some(id), Duration::from_secs(2)).await?;
        CdpTab::connect(&ws, target, url).await
    }

    pub async fn stop(&mut self) {
        let _ = self
            .main_tab
            .send("Browser.close", json!({}), Duration::from_millis(500))
            .await;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for CdpBrowser {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn pick_free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

async fn wait_for_page_target(port: u16, wanted: Option<&str>, timeout: Duration) -> Result<(String, String, String)> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(500))
        .no_proxy()
        .build()?;
    let list_url = format!("http://127.0.0.1:{}/json/list", port);
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        if let Ok(resp) = client.get(&list_url).send().await {
            if let Ok(targets) = resp.json::<Vec<Value>>().await {
                for t in targets {
                    if wanted.is_some_and(|id| t["id"].as_str() != Some(id)) { continue; }
                    let is_page = t.get("type").and_then(Value::as_str) == Some("page");
                    if let (true, Some(ws)) = (
                        is_page,
                        t.get("webSocketDebuggerUrl").and_then(Value::as_str),
                    ) {
                        let id = t
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let url = t
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        return Ok((ws.to_string(), id, url));
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    Err(anyhow!(
        "Timed out waiting for Chrome CDP endpoint on port {}",
        port
    ))
}

pub fn get_nodriver_browser_args() -> Vec<String> {
    [
        "--disable-animations",
        "--disable-app-info-dialog-mac",
        "--disable-background-networking",
        "--disable-backgrounding-occluded-windows",
        "--disable-breakpad",
        "--disable-component-update",
        "--disable-default-apps",
        "--disable-dev-shm-usage",
        "--disable-device-discovery-notifications",
        "--disable-dinosaur-easter-egg",
        "--disable-domain-reliability",
        "--disable-features=IsolateOrigins,site-per-process,TranslateUI",
        "--disable-infobars",
        "--disable-logging",
        "--disable-login-animations",
        "--disable-login-screen-apps",
        "--disable-password-generation",
        "--disable-popup-blocking",
        "--disable-renderer-backgrounding",
        "--disable-session-crashed-bubble",
        "--disable-smooth-scrolling",
        "--disable-suggestions-ui",
        "--disable-sync",
        "--disable-translate",
        "--hide-crash-restore-bubble",
        "--homepage=about:blank",
        "--no-default-browser-check",
        "--no-first-run",
        "--no-pings",
        "--no-service-autorun",
        "--password-store=basic",
        "--lang=zh-TW",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

pub fn overwrite_chrome_prefs(user_data_dir: &Path) -> Result<()> {
    let default_dir = user_data_dir.join("Default");
    fs::create_dir_all(&default_dir)?;
    let prefs = json!({
        "credentials_enable_service": false,
        "ack_existing_ntp_extensions": false,
        "translate": { "enabled": false },
        "in_product_help": {
            "snoozed_feature": {
                "IPH_LiveCaption": {
                    "is_dismissed": true,
                    "last_dismissed_by": 4
                }
            }
        },
        "media_router": {
            "show_cast_sessions_started_by_other_devices": { "enabled": false }
        },
        "net": { "network_prediction_options": 3 },
        "privacy_guide": { "viewed": true },
        "privacy_sandbox": { "first_party_sets_enabled": false },
        "profile": {
            "default_content_setting_values": { "notifications": 2, "sound": 2 },
            "name": "Person 1",
            "password_manager_enabled": false
        },
        "safebrowsing": { "enabled": false, "enhanced": false },
        "sync": { "autofill_wallet_import_enabled_migrated": false }
    });
    fs::write(default_dir.join("Preferences"), serde_json::to_string(&prefs)?)?;

    let local_state = json!({
        "performance_tuning": { "high_efficiency_mode": { "state": 1 } },
        "browser": {
            "enabled_labs_experiments": [
                "history-journeys@4",
                "memory-saver-multi-state-mode@1",
                "modal-memory-saver@1",
                "read-anything@2"
            ]
        },
        "dns_over_https": { "mode": "off" }
    });
    fs::write(
        user_data_dir.join("Local State"),
        serde_json::to_string(&local_state)?,
    )?;
    Ok(())
}

// ===== Shared DOM, URL, Pause, and Notification Helpers =====

pub async fn nodriver_current_url(tab: &CdpTab) -> (String, bool) {
    if tab.is_closed() {
        return (String::new(), true);
    }
    match tab
        .evaluate_with_timeout("window.location.href", Duration::from_millis(500))
        .await
    {
        Ok(Value::String(u)) if !u.is_empty() => {
            tab.set_cached_url(&u);
            (u, false)
        }
        _ => (tab.cached_url(), tab.is_closed()),
    }
}

pub async fn nodriver_check_checkbox_enhanced(
    tab: &CdpTab,
    select_query: &str,
    config: Option<&Value>,
) -> bool {
    let debug = util::create_debug_logger(config);
    debug.log(&format!("Checking checkbox: {}", select_query));
    let selector_js = serde_json::to_string(select_query).unwrap_or_else(|_| "\"\"".to_string());
    let script = format!(
        r#"(() => {{
            const checkbox = document.querySelector({selector});
            if (!checkbox) return {{ ok: false, reason: 'not found' }};
            if (checkbox.checked) return {{ ok: true, reason: 'already checked' }};
            checkbox.click();
            if (checkbox.checked) return {{ ok: true, reason: 'click' }};
            checkbox.checked = true;
            checkbox.dispatchEvent(new Event('change', {{ bubbles: true }}));
            return {{
                ok: !!checkbox.checked,
                reason: checkbox.checked ? 'forced' : 'refused'
            }};
        }})()"#,
        selector = selector_js
    );

    match tab.evaluate(&script).await {
        Ok(res) => {
            let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let reason = res
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            debug.log(&format!("Checkbox result: {} ({})", ok, reason));
            ok
        }
        Err(e) => {
            debug.log(&format!("Checkbox error: {}", e));
            false
        }
    }
}

pub async fn nodriver_press_button(tab: &CdpTab, select_query: &str) -> bool {
    if let Ok(Some(node_id)) = tab.query_selector(select_query).await {
        if tab.click_node(node_id).await.is_ok() {
            return true;
        }
    }
    let selector_js = serde_json::to_string(select_query).unwrap_or_else(|_| "\"\"".to_string());
    let js = format!(
        r#"(() => {{
            const el = document.querySelector({selector});
            if (!el) return false;
            el.click();
            return true;
        }})()"#,
        selector = selector_js
    );
    tab.evaluate(&js)
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub async fn nodriver_wait_for_url_change(
    tab: &CdpTab,
    initial_url: &str,
    timeout: Duration,
    interval: Duration,
) -> (bool, String) {
    let deadline = Instant::now() + timeout;
    let mut last_url = initial_url.to_string();
    loop {
        if check_and_handle_pause() {
            return (false, last_url);
        }
        let cached = tab.cached_url();
        if !cached.is_empty() && cached != initial_url {
            return (true, cached);
        }
        if let Ok(Value::String(cur)) = tab
            .evaluate_with_timeout("window.location.href", Duration::from_millis(300))
            .await
        {
            if !cur.is_empty() {
                tab.set_cached_url(&cur);
                last_url = cur.clone();
                if cur != initial_url {
                    return (true, cur);
                }
            }
        }
        if Instant::now() >= deadline {
            return (false, last_url);
        }
        if asyncio_sleep_with_pause_check(interval).await {
            return (false, last_url);
        }
    }
}

pub fn check_and_handle_pause() -> bool {
    util::get_instance_state_path(CONST_MAXBOT_INT28_FILE).exists()
}

pub fn check_and_handle_quit() -> bool {
    util::get_instance_state_path(CONST_MAXBOT_INT28_QUIT_FILE).exists()
}

/// Pause-aware async sleep. Returns `true` if paused.
pub async fn asyncio_sleep_with_pause_check(duration: Duration) -> bool {
    if check_and_handle_pause() {
        return true;
    }
    tokio::time::sleep(duration).await;
    check_and_handle_pause()
}

pub fn write_question_to_file(question_text: &str) {
    let target = util::get_instance_state_path(CONST_MAXBOT_QUESTION_FILE);
    let _ = util::write_string_to_file(&target, question_text);
}

pub fn write_last_url_to_file(url: &str) {
    let target = util::get_instance_state_path(CONST_MAXBOT_LAST_URL_FILE);
    let _ = util::write_string_to_file(&target, url);
}

pub fn get_card_prefix(config: &Value, required_length: usize) -> String {
    let prefix = config
        .get("contact")
        .and_then(|c| c.get("credit_card_prefix"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if prefix.is_empty()
        || !prefix.is_ascii()
        || !prefix.bytes().all(|b| b.is_ascii_digit())
        || prefix.len() < required_length
    {
        return String::new();
    }
    if required_length == 0 {
        prefix.to_string()
    } else {
        prefix[..required_length].to_string()
    }
}

pub fn send_discord_notification(config: &Value, stage: &str, platform_name: &str) {
    let Some(adv) = config.get("advanced") else {
        return;
    };
    let webhook = adv
        .get("discord_webhook_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !webhook.is_empty() {
        let verbose = adv.get("verbose").and_then(Value::as_bool).unwrap_or(false);
        let custom = adv
            .get("discord_message")
            .and_then(Value::as_str)
            .unwrap_or("");
        util::send_discord_webhook_async(
            webhook.to_string(),
            stage.to_string(),
            platform_name.to_string(),
            verbose,
            custom.to_string(),
        );
    }
}

pub fn send_telegram_notification(config: &Value, stage: &str, platform_name: &str) {
    let Some(adv) = config.get("advanced") else {
        return;
    };
    let token = adv
        .get("telegram_bot_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let chat_id = adv
        .get("telegram_chat_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !token.is_empty() && !chat_id.is_empty() {
        let verbose = adv.get("verbose").and_then(Value::as_bool).unwrap_or(false);
        let custom = adv
            .get("telegram_message")
            .and_then(Value::as_str)
            .unwrap_or("");
        util::send_telegram_message_async(
            token.to_string(),
            chat_id.to_string(),
            stage.to_string(),
            platform_name.to_string(),
            verbose,
            custom.to_string(),
        );
    }
}

/// Read-only detection of a Cloudflare challenge page.
/// Does NOT attempt to click or bypass the challenge; alerts the user to handle it manually.
pub async fn detect_cloudflare_challenge(tab: &CdpTab) -> bool {
    let js = r#"(() => {
        const title = (document.title || '').toLowerCase();
        if (title.includes('just a moment') || title.includes('attention required')) return true;
        return !!(document.querySelector('#challenge-running') || document.querySelector('#challenge-stage'));
    })()"#;
    tab.evaluate_with_timeout(js, Duration::from_millis(500))
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub fn resolve_config_path(input_arg: Option<&str>) -> PathBuf {
    if let Some(p) = input_arg {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    util::get_app_root().join(crate::settings::CONST_MAXBOT_CONFIG_FILE)
}
