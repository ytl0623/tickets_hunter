//! Settings schema, config migration, instance control, and Axum web server
//! (ported from `src/settings.py`).
//!
//! Dependency boundary: only imports `crate::util`.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use axum::Router;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::sync::Notify;
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::ServeDir;
use url::Url;

use crate::util;

pub const CONST_APP_VERSION: &str = "TicketsHunter (2026.12.05-rust)";

pub const CONST_MAXBOT_ANSWER_ONLINE_FILE: &str = "MAXBOT_ONLINE_ANSWER.txt";
pub const CONST_MAXBOT_CONFIG_FILE: &str = "settings.json";
pub const CONST_MAXBOT_INT28_FILE: &str = "MAXBOT_INT28_IDLE.txt";
pub const CONST_MAXBOT_INT28_QUIT_FILE: &str = "MAXBOT_INT28_QUIT.txt";
pub const CONST_MAXBOT_LAST_URL_FILE: &str = "MAXBOT_LAST_URL.txt";
pub const CONST_MAXBOT_QUESTION_FILE: &str = "MAXBOT_QUESTION.txt";

pub const CONST_HEARTBEAT_FILE: &str = "heartbeat.txt";
pub const CONST_HEARTBEAT_ALIVE_SEC: u64 = 30;
pub const CONST_HEARTBEAT_BUSY_SEC: i64 = 30;

pub const CONST_SERVER_PORT: u16 = 16888;
pub const CONST_PROFILES_DIR: &str = "profiles";
pub const CONST_DEFAULT_PROFILE: &str = "default";

pub const CONST_EXCLUDE_DEFAULT: &str =
    "\"輪椅\",\"身障\",\"身心\",\"障礙\",\"愛心\",\"Restricted View\",\"燈柱遮蔽\",\"視線不完整\"";
pub const CONST_CAPTCHA_SOUND_FILENAME_DEFAULT: &str = "assets/sounds/ding-dong.wav";
pub const CONST_HOMEPAGE_DEFAULT: &str = "about:blank";
pub const CONST_OCR_CAPTCHA_IMAGE_SOURCE_CANVAS: &str = "canvas";
pub const CONST_WEBDRIVER_TYPE_NODRIVER: &str = "nodriver";

pub fn is_valid_profile_name(profile_name: &str) -> bool {
    util::is_valid_instance_id(profile_name)
}

pub fn get_profile_filepath(profile_name: &str) -> PathBuf {
    let app_root = util::get_app_root();
    if profile_name.is_empty() || profile_name == CONST_DEFAULT_PROFILE {
        app_root.join(CONST_MAXBOT_CONFIG_FILE)
    } else {
        app_root
            .join(CONST_PROFILES_DIR)
            .join(format!("{}.json", profile_name))
    }
}

pub fn get_instance_state_filepath(profile_name: &str, filename: &str) -> PathBuf {
    let app_root = util::get_app_root();
    if profile_name.is_empty() || profile_name == CONST_DEFAULT_PROFILE {
        app_root.join(filename)
    } else {
        app_root.join("instances").join(profile_name).join(filename)
    }
}

pub fn list_profile_names() -> Vec<String> {
    let profiles_dir = util::get_app_root().join(CONST_PROFILES_DIR);
    let mut names: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(&profiles_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    if is_valid_profile_name(stem) {
                        names.push(stem.to_string());
                    }
                }
            }
        }
    }
    names.sort();
    let mut out = vec![CONST_DEFAULT_PROFILE.to_string()];
    out.extend(names);
    out
}

pub fn list_instance_ids() -> Vec<String> {
    let mut ids = list_profile_names();
    let instances_dir = util::get_app_root().join("instances");
    if let Ok(entries) = fs::read_dir(&instances_dir) {
        let mut extra: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| !ids.contains(name))
            .collect();
        extra.sort();
        ids.extend(extra);
    }
    ids
}

fn is_state_directory(path: &std::path::Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else { return false };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return false; // Junction or another reparse point.
        }
    }
    meta.is_dir()
}

/// Remove known temporary files only. Never follow links or remove a saved profile.
pub fn cleanup_orphan_instance(id: &str) {
    if id == CONST_DEFAULT_PROFILE || !is_valid_profile_name(id)
        || !matches!(get_profile_filepath(id).try_exists(), Ok(false))
    {
        return;
    }
    let instances = util::get_app_root().join("instances");
    let dir = instances.join(id);
    if !is_state_directory(&instances) || !is_state_directory(&dir) {
        return;
    }
    let heartbeat = dir.join(CONST_HEARTBEAT_FILE);
    match fs::symlink_metadata(&heartbeat) {
        Ok(meta) => {
            let Ok(modified) = meta.modified() else { return };
            if !meta.is_file() || modified.elapsed().unwrap_or_default().as_secs() < CONST_HEARTBEAT_ALIVE_SEC {
                return;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return,
    }
    for filename in [
        CONST_HEARTBEAT_FILE, CONST_MAXBOT_LAST_URL_FILE, CONST_MAXBOT_INT28_FILE,
        CONST_MAXBOT_INT28_QUIT_FILE, CONST_MAXBOT_ANSWER_ONLINE_FILE, CONST_MAXBOT_QUESTION_FILE,
    ] {
        let _ = fs::remove_file(dir.join(filename));
    }
    let _ = fs::remove_dir(dir);
}

pub fn cleanup_offline_instances() {
    for id in list_instance_ids() {
        cleanup_orphan_instance(&id);
    }
}

pub fn get_default_config() -> Value {
    json!({
        "homepage": CONST_HOMEPAGE_DEFAULT,
        "browser": "chrome",
        "language": "English",
        "ticket_number": 2,
        "refresh_datetime": "",
        "ocr_captcha": {
            "enable": true,
            "beta": true,
            "force_submit": true,
            "image_source": CONST_OCR_CAPTCHA_IMAGE_SOURCE_CANVAS,
            "use_universal": true,
            "path": "assets/model/universal"
        },
        "webdriver_type": CONST_WEBDRIVER_TYPE_NODRIVER,
        "date_auto_select": {
            "enable": true,
            "date_keyword": "",
            "mode": util::CONST_RANDOM
        },
        "area_auto_select": {
            "enable": true,
            "mode": util::CONST_RANDOM,
            "area_keyword": ""
        },
        "keyword_exclude": CONST_EXCLUDE_DEFAULT,
        "kktix": {
            "auto_press_next_step_button": true,
            "auto_fill_ticket_number": true,
            "max_dwell_time": 90
        },
        "cityline": {},
        "tixcraft": {
            "pass_date_is_sold_out": true,
            "auto_reload_coming_soon_page": true,
            "allow_less_tickets": false
        },
        "contact": {
            "real_name": "",
            "phone": "",
            "credit_card_prefix": ""
        },
        "accounts": {
            "tixcraft_sid": "",
            "ibonqware": "",
            "funone_session_cookie": "",
            "fansigo_cookie": "",
            "cpbl_cookie": "",
            "fansigo_account": "",
            "fansigo_password": "",
            "facebook_account": "",
            "kktix_account": "",
            "fami_account": "",
            "cityline_account": "",
            "urbtix_account": "",
            "hkticketing_account": "",
            "kham_account": "",
            "ticket_account": "",
            "udn_account": "",
            "cpbl_account": "",
            "ticketplus_account": "",
            "facebook_password": "",
            "kktix_password": "",
            "fami_password": "",
            "urbtix_password": "",
            "cityline_password": "",
            "hkticketing_password": "",
            "kham_password": "",
            "ticket_password": "",
            "udn_password": "",
            "cpbl_password": "",
            "ticketplus_password": ""
        },
        "advanced": {
            "play_sound": {
                "ticket": true,
                "order": true,
                "filename": CONST_CAPTCHA_SOUND_FILENAME_DEFAULT
            },
            "disable_adjacent_seat": false,
            "hide_some_image": false,
            "block_facebook_network": false,
            "headless": false,
            "verbose": true,
            "show_timestamp": true,
            "auto_guess_options": false,
            "user_guess_string": "",
            "discount_code": "",
            "server_port": CONST_SERVER_PORT,
            "remote_url": "",
            "auto_reload_page_interval": 5,
            "auto_reload_page_interval_range": false,
            "auto_reload_page_interval_max": 0,
            "tixcraft_soft_block_delay": "",
            "reset_browser_interval": 0,
            "proxy_server_port": "",
            "window_size": "600,1024",
            "idle_keyword": "",
            "resume_keyword": "",
            "idle_keyword_second": "",
            "resume_keyword_second": "",
            "discord_webhook_url": "",
            "discord_message": "",
            "telegram_bot_token": "",
            "telegram_chat_id": "",
            "telegram_message": ""
        },
        "date_auto_fallback": false,
        "area_auto_fallback": false
    })
}

pub fn migrate_config(mut config: Value) -> Value {
    let Some(root) = config.as_object_mut() else {
        return get_default_config();
    };

    // Migrate advanced.ocr_model_path -> ocr_captcha.path
    if let Some(ocr_model_path) = root
        .get_mut("advanced")
        .and_then(Value::as_object_mut)
        .and_then(|adv| adv.remove("ocr_model_path"))
    {
        let ocr_entry = root
            .entry("ocr_captcha")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(ocr_map) = ocr_entry.as_object_mut() {
            ocr_map.entry("path").or_insert(ocr_model_path);
        }
    }

    // Migrate accounts.discount_code -> advanced.discount_code
    if let Some(discount_val) = root
        .get_mut("accounts")
        .and_then(Value::as_object_mut)
        .and_then(|acc| acc.remove("discount_code"))
    {
        let adv_entry = root
            .entry("advanced")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(adv_map) = adv_entry.as_object_mut() {
            let needs_fill = match adv_map.get("discount_code").and_then(Value::as_str) {
                Some(s) => s.is_empty(),
                None => true,
            };
            if needs_fill {
                adv_map.insert("discount_code".to_string(), discount_val);
            }
        }
    }

    // Merge all missing defaults
    let default_cfg = get_default_config();
    if let Some(def_map) = default_cfg.as_object() {
        for (key, def_val) in def_map {
            if let Some(def_section) = def_val.as_object() {
                let target_section = root
                    .entry(key.clone())
                    .or_insert_with(|| Value::Object(def_section.clone()));
                if !target_section.is_object() {
                    *target_section = Value::Object(def_section.clone());
                } else if let Some(sec_map) = target_section.as_object_mut() {
                    for (sub_k, sub_v) in def_section {
                        sec_map.entry(sub_k.clone()).or_insert_with(|| sub_v.clone());
                    }
                }
            } else {
                root.entry(key.clone()).or_insert_with(|| def_val.clone());
            }
        }
    }

    config
}

pub fn load_json(profile_name: &str) -> (PathBuf, Value) {
    let config_filepath = get_profile_filepath(profile_name);
    let config = if config_filepath.is_file() {
        match fs::read_to_string(&config_filepath)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        {
            Some(parsed) => parsed,
            None => {
                eprintln!(
                    "[ERROR] Failed to load {}. Using default settings.",
                    config_filepath.display()
                );
                get_default_config()
            }
        }
    } else {
        get_default_config()
    };

    (config_filepath, migrate_config(config))
}

pub fn reset_json() -> (PathBuf, Value) {
    let config_filepath = util::get_app_root().join(CONST_MAXBOT_CONFIG_FILE);
    util::force_remove_file(&config_filepath);
    (config_filepath, get_default_config())
}

pub fn read_last_url_from_file(profile_name: &str) -> String {
    let path = get_instance_state_filepath(profile_name, CONST_MAXBOT_LAST_URL_FILE);
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
        .unwrap_or_default()
}

pub fn get_heartbeat_busy_sec(content: &str, now_epoch: i64) -> i64 {
    let Ok(last_tick) = content.trim().parse::<i64>() else {
        return 0;
    };
    let lag = now_epoch - last_tick;
    if lag >= CONST_HEARTBEAT_BUSY_SEC {
        lag
    } else {
        0
    }
}

pub fn get_instance_status(profile_name: &str) -> Value {
    let heartbeat_path = get_instance_state_filepath(profile_name, CONST_HEARTBEAT_FILE);
    let mut alive = false;
    let mut busy_sec = 0i64;
    if let Ok(meta) = fs::metadata(&heartbeat_path) {
        if let Ok(mtime) = meta.modified() {
            let now = SystemTime::now();
            if let Ok(age) = now.duration_since(mtime) {
                alive = age.as_secs() < CONST_HEARTBEAT_ALIVE_SEC;
                if alive {
                    if let Ok(content) = fs::read_to_string(&heartbeat_path) {
                        let now_epoch = now
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        busy_sec = get_heartbeat_busy_sec(&content, now_epoch);
                    }
                }
            }
        }
    }
    let paused = get_instance_state_filepath(profile_name, CONST_MAXBOT_INT28_FILE).exists();
    json!({
        "id": profile_name,
        "alive": alive,
        "busy_sec": busy_sec,
        "paused": paused,
        "last_url": read_last_url_from_file(profile_name),
    })
}

fn clear_flag(profile: &str, filename: &str) -> std::io::Result<()> {
    match fs::remove_file(get_instance_state_filepath(profile, filename)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub fn maxbot_idle(profile: &str) -> std::io::Result<()> {
    util::write_string_to_file(&get_instance_state_filepath(profile, CONST_MAXBOT_INT28_FILE), "")
}

pub fn maxbot_resume(profile: &str) -> std::io::Result<()> {
    clear_flag(profile, CONST_MAXBOT_INT28_FILE)
}

pub fn maxbot_stop(profile: &str) -> std::io::Result<()> {
    util::write_string_to_file(&get_instance_state_filepath(profile, CONST_MAXBOT_INT28_QUIT_FILE), "")
}

fn scheduled_pause(advanced: &Value, hms: &str, second: &str) -> Option<bool> {
    // Same precedence as test: second rules run after the full time rules.
    let mut paused = None;
    for (key, text, value) in [
        ("idle_keyword", hms, true),
        ("resume_keyword", hms, false),
        ("idle_keyword_second", second, true),
        ("resume_keyword_second", second, false),
    ] {
        let keyword = advanced[key].as_str().unwrap_or("").trim();
        if !keyword.is_empty() && util::is_text_match_keyword(keyword, text) {
            paused = Some(value);
        }
    }
    paused
}

pub async fn run_profile_schedules() {
    let mut timer = tokio::time::interval(Duration::from_millis(400));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut previous = None;
    loop {
        timer.tick().await;
        let now = chrono::Local::now();
        if previous == Some(now.timestamp()) {
            continue;
        }
        previous = Some(now.timestamp());
        let hms = now.format("%H:%M:%S").to_string();
        for name in list_profile_names() {
            let Ok(raw) = fs::read(get_profile_filepath(&name)) else { continue };
            let Ok(cfg) = serde_json::from_slice::<Value>(&raw) else { continue };
            if let Some(paused) = scheduled_pause(&cfg["advanced"], &hms, &hms[6..]) {
                let result = if paused { maxbot_idle(&name) } else { maxbot_resume(&name) };
                if result.is_err() {
                    util::create_debug_logger(Some(&cfg)).log("[SCHEDULE] 無法更新實例狀態");
                }
            }
        }
    }
}

pub fn get_server_port() -> u16 {
    let (_, config) = load_json("");
    let port = config
        .get("advanced")
        .and_then(|a| a.get("server_port"))
        .and_then(Value::as_u64)
        .unwrap_or(CONST_SERVER_PORT as u64);
    if (1024..=65535).contains(&port) {
        port as u16
    } else {
        CONST_SERVER_PORT
    }
}

pub fn launch_maxbot(profile: &str, instance: &str) -> std::io::Result<()> {
    let exe = std::env::current_exe()?.with_file_name(
        format!("tickets-hunter{}", std::env::consts::EXE_SUFFIX),
    );
    if !exe.is_file() {
        return Err(std::io::ErrorKind::NotFound.into());
    }
    let mut cmd = Command::new(exe);
    cmd.arg("--app-root").arg(util::get_app_root());
    cmd.arg("--instance").arg(instance);
    if !profile.is_empty() && profile != CONST_DEFAULT_PROFILE {
        cmd.arg("--input").arg(get_profile_filepath(profile));
    }
    // Only reset the instance being launched, including numbered duplicates.
    clear_flag(instance, CONST_MAXBOT_INT28_QUIT_FILE)?;
    maxbot_resume(instance)?;
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || { let _ = child.wait(); });
    Ok(())
}

// ===== Axum Settings Web Server =====

#[derive(Clone)]
pub struct ServerState {
    pub version: String,
    pub shutdown_flag: Arc<AtomicBool>,
    pub shutdown_notify: Arc<Notify>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ProfileQuery {
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub instance: String,
}

async fn handle_version(State(state): State<ServerState>) -> Json<Value> {
    Json(json!({ "version": state.version }))
}

async fn handle_shutdown(State(state): State<ServerState>) -> Json<Value> {
    state.shutdown_flag.store(true, Ordering::SeqCst);
    state.shutdown_notify.notify_waiters();
    Json(json!({ "showdown": true }))
}

async fn handle_status(Query(q): Query<ProfileQuery>) -> (StatusCode, Json<Value>) {
    if !q.profile.is_empty() && !is_valid_profile_name(&q.profile) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid profile name" })),
        );
    }
    let is_paused = get_instance_state_filepath(&q.profile, CONST_MAXBOT_INT28_FILE).exists();
    let url = read_last_url_from_file(&q.profile);
    (
        StatusCode::OK,
        Json(json!({ "status": !is_paused, "last_url": url })),
    )
}

async fn handle_instances() -> Json<Value> {
    let instances: Vec<Value> = list_instance_ids()
        .into_iter()
        .map(|name| get_instance_status(&name))
        .collect();
    Json(json!({ "instances": instances }))
}

async fn handle_pause(Query(q): Query<ProfileQuery>) -> (StatusCode, Json<Value>) {
    if !q.profile.is_empty() && !is_valid_profile_name(&q.profile) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "pause": false, "error": "invalid profile name" })),
        );
    }
    if maxbot_idle(&q.profile).is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "pause": false, "error": "無法更新實例狀態" })),
        );
    }
    (StatusCode::OK, Json(json!({ "pause": true })))
}

async fn handle_resume(Query(q): Query<ProfileQuery>) -> (StatusCode, Json<Value>) {
    if !q.profile.is_empty() && !is_valid_profile_name(&q.profile) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "resume": false, "error": "invalid profile name" })),
        );
    }
    if maxbot_resume(&q.profile).is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "resume": false, "error": "無法更新實例狀態" })),
        );
    }
    (StatusCode::OK, Json(json!({ "resume": true })))
}

async fn handle_stop(Query(q): Query<ProfileQuery>) -> (StatusCode, Json<Value>) {
    if !q.profile.is_empty() && !is_valid_profile_name(&q.profile) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "stop": false, "error": "invalid profile name" })),
        );
    }
    if maxbot_stop(&q.profile).is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "stop": false, "error": "無法更新實例狀態" })),
        );
    }
    (StatusCode::OK, Json(json!({ "stop": true })))
}

async fn handle_run(Query(q): Query<ProfileQuery>) -> (StatusCode, Json<Value>) {
    if !q.profile.is_empty() && !is_valid_profile_name(&q.profile) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "run": false, "error": "invalid profile name" })),
        );
    }
    if !q.instance.is_empty() && !is_valid_profile_name(&q.instance) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "run": false, "error": "invalid instance name" })),
        );
    }
    let display_name = if !q.instance.is_empty() {
        q.instance.clone()
    } else if !q.profile.is_empty() {
        q.profile.clone()
    } else {
        CONST_DEFAULT_PROFILE.to_string()
    };
    if get_instance_status(&display_name)["alive"] == true {
        return (StatusCode::CONFLICT, Json(json!({ "run": false, "error": "實例已在執行中" })));
    }
    if launch_maxbot(&q.profile, &display_name).is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "run": false, "error": "無法啟動主程式" })));
    }
    (
        StatusCode::OK,
        Json(json!({ "run": true, "profile": display_name })),
    )
}

async fn handle_load(Query(q): Query<ProfileQuery>) -> (StatusCode, Json<Value>) {
    if !q.profile.is_empty() && !is_valid_profile_name(&q.profile) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid profile name" })),
        );
    }
    let (_, mut config) = load_json(&q.profile);
    let server_port = config
        .get("advanced")
        .and_then(|a| a.get("server_port"))
        .and_then(Value::as_u64)
        .filter(|p| (1024..=65535).contains(p))
        .unwrap_or(CONST_SERVER_PORT as u64);
    if let Some(adv) = config.get_mut("advanced").and_then(Value::as_object_mut) {
        adv.insert(
            "remote_url".to_string(),
            Value::String(format!("\"http://127.0.0.1:{}/\"", server_port)),
        );
    }
    (StatusCode::OK, Json(config))
}

async fn handle_reset(Query(q): Query<ProfileQuery>) -> (StatusCode, Json<Value>) {
    if !q.profile.is_empty() && q.profile != CONST_DEFAULT_PROFILE {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "reset only supports the default profile" })),
        );
    }
    let (filepath, config) = reset_json();
    let _ = util::save_json(&config, &filepath);
    (StatusCode::OK, Json(config))
}

async fn handle_save(Query(q): Query<ProfileQuery>, body: String) -> impl IntoResponse {
    let mut config: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": { "message": "wrong json format", "code": 1002 } })),
            );
        }
    };
    if !q.profile.is_empty() && !is_valid_profile_name(&q.profile) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "message": "invalid profile name", "code": 1003 } })),
        );
    }

    if let Some(dwell) = config
        .get_mut("kktix")
        .and_then(|k| k.get_mut("max_dwell_time"))
    {
        if let Some(v) = dwell.as_i64() {
            if v > 0 && v < 15 {
                *dwell = json!(15);
            }
        }
    }
    if let Some(reset_iv) = config
        .get_mut("advanced")
        .and_then(|a| a.get_mut("reset_browser_interval"))
    {
        if let Some(v) = reset_iv.as_i64() {
            if v > 0 && v < 20 {
                *reset_iv = json!(20);
            }
        }
    }
    let is_cityline = config
        .get("homepage")
        .and_then(Value::as_str)
        .map(|s| s.contains(".cityline.com"))
        .unwrap_or(false);
    if is_cityline {
        if let Some(root) = config.as_object_mut() {
            root.insert(
                "webdriver_type".to_string(),
                Value::String(CONST_WEBDRIVER_TYPE_NODRIVER.to_string()),
            );
        }
    }

    let filepath = get_profile_filepath(&q.profile);
    if util::save_json(&config, &filepath).is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "ok": false, "error": "設定儲存失敗" })));
    }
    (StatusCode::OK, Json(json!({ "ok": true })))
}

async fn handle_profiles_get() -> Json<Value> {
    let mut details = Vec::new();
    let names = list_profile_names();
    for name in &names {
        let homepage = fs::read_to_string(get_profile_filepath(name))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.get("homepage").and_then(Value::as_str).map(String::from))
            .unwrap_or_default();
        details.push(json!({ "name": name, "homepage": homepage }));
    }
    Json(json!({ "profiles": names, "details": details }))
}

async fn handle_profiles_post(body: String) -> (StatusCode, Json<Value>) {
    let parsed: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "success": false, "error": "wrong json format" })),
            );
        }
    };
    let name = parsed
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_valid_profile_name(name) || name == CONST_DEFAULT_PROFILE {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "success": false,
                "error": "invalid profile name (allowed: A-Z a-z 0-9 _ -, max 32 chars)"
            })),
        );
    }
    let filepath = get_profile_filepath(name);
    if filepath.exists() {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "success": false, "error": "profile already exists" })),
        );
    }
    let config = match parsed.get("config") {
        Some(cfg) if cfg.is_object() => migrate_config(cfg.clone()),
        _ => load_json("").1,
    };
    if let Err(e) = util::save_json(&config, &filepath) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "success": false, "error": e.to_string() })),
        );
    }
    (
        StatusCode::OK,
        Json(json!({ "success": true, "profile": name })),
    )
}

async fn handle_profiles_delete(Query(q): Query<ProfileQuery>) -> (StatusCode, Json<Value>) {
    if !is_valid_profile_name(&q.profile) || q.profile == CONST_DEFAULT_PROFILE {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "error": "invalid profile name" })),
        );
    }
    let filepath = get_profile_filepath(&q.profile);
    if !filepath.exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "success": false, "error": "profile not found" })),
        );
    }
    match fs::remove_file(&filepath) {
        Ok(_) => (StatusCode::OK, Json(json!({ "success": true }))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "success": false, "error": e.to_string() })),
        ),
    }
}

async fn handle_question(Query(q): Query<ProfileQuery>) -> (StatusCode, Json<Value>) {
    if !q.profile.is_empty() && !is_valid_profile_name(&q.profile) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "exists": false, "question": "", "error": "invalid profile name" })),
        );
    }
    let filepath = get_instance_state_filepath(&q.profile, CONST_MAXBOT_QUESTION_FILE);
    let exists = filepath.exists();
    let question = if exists {
        fs::read_to_string(&filepath)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    } else {
        String::new()
    };
    (
        StatusCode::OK,
        Json(json!({ "exists": exists, "question": question })),
    )
}

async fn handle_sendkey(body: String) -> Json<Value> {
    if let Ok(parsed) = serde_json::from_str::<Value>(&body) {
        if let Some(token) = parsed.get("token").and_then(Value::as_str) {
            if is_valid_profile_name(token) {
                let target = util::get_app_root().join(format!("{}.tmp", token));
                let _ = util::save_json(&parsed, &target);
            }
        }
    }
    Json(json!({ "return": true }))
}

async fn handle_test_discord(body: String) -> Json<Value> {
    let Ok(parsed) = serde_json::from_str::<Value>(&body) else {
        return Json(json!({ "success": false, "message": "wrong json format" }));
    };
    let webhook_url = parsed
        .get("webhook_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if webhook_url.is_empty() {
        return Json(json!({ "success": false, "message": "webhook URL is empty" }));
    }
    let Ok(url) = Url::parse(webhook_url) else {
        return Json(json!({ "success": false, "message": "invalid URL format" }));
    };
    if url.scheme() != "https" {
        return Json(json!({ "success": false, "message": "only HTTPS URLs are allowed" }));
    }
    let host = url.host_str().unwrap_or("");
    let allowed = ["discord.com", "discordapp.com"]
        .iter()
        .any(|h| host == *h || host.ends_with(&format!(".{}", h)));
    if !allowed {
        return Json(json!({ "success": false, "message": "only Discord webhook URLs are allowed" }));
    }
    if !url.path().starts_with("/api/webhooks/") {
        return Json(json!({ "success": false, "message": "invalid Discord webhook URL format" }));
    }
    let custom = parsed
        .get("custom_message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let content = if custom.is_empty() {
        "[Test] Tickets Hunter webhook test successful!"
    } else {
        custom
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build();
    match client {
        Ok(c) => match c
            .post(webhook_url)
            .json(&json!({ "content": content, "username": "Tickets Hunter" }))
            .send()
            .await
        {
            Ok(resp) if resp.status().as_u16() == 200 || resp.status().as_u16() == 204 => {
                Json(json!({ "success": true, "message": "ok" }))
            }
            Ok(resp) => Json(json!({
                "success": false,
                "message": format!("HTTP {}", resp.status().as_u16())
            })),
            Err(_) => Json(json!({ "success": false, "message": "request failed" })),
        },
        Err(_) => Json(json!({ "success": false, "message": "client init failed" })),
    }
}

async fn handle_test_telegram(body: String) -> Json<Value> {
    let Ok(parsed) = serde_json::from_str::<Value>(&body) else {
        return Json(json!({ "success": false, "message": "wrong json format" }));
    };
    let bot_token = parsed
        .get("bot_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let chat_id = parsed
        .get("chat_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let token_re = Regex::new(r"^\d+:[A-Za-z0-9_-]+$").expect("valid regex");
    let chat_re = Regex::new(r"^-?\d+$").expect("valid regex");

    if bot_token.is_empty() {
        return Json(json!({ "success": false, "message": "Bot Token is empty" }));
    }
    if !token_re.is_match(bot_token) {
        return Json(json!({ "success": false, "message": "Bot Token format invalid" }));
    }
    let chat_ids: Vec<&str> = chat_id
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if chat_ids.is_empty() {
        return Json(json!({ "success": false, "message": "Chat ID is empty" }));
    }
    let invalid: Vec<&str> = chat_ids
        .iter()
        .copied()
        .filter(|cid| !chat_re.is_match(cid))
        .collect();
    if !invalid.is_empty() {
        return Json(json!({
            "success": false,
            "message": format!("Chat ID format invalid: {}", invalid.join(", "))
        }));
    }

    let custom = parsed
        .get("custom_message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let text = if custom.is_empty() {
        "[Test] Tickets Hunter Telegram test successful!"
    } else {
        custom
    };
    let url = format!("https://api.telegram.org/bot{}/sendMessage", bot_token);
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return Json(json!({ "success": false, "message": "client init failed" }));
    };

    let mut ok_count = 0usize;
    let mut errors = Vec::new();
    for cid in &chat_ids {
        match client
            .post(&url)
            .json(&json!({ "chat_id": cid, "text": text }))
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let res_json = resp.json::<Value>().await.unwrap_or_default();
                if status == 200 && res_json.get("ok").and_then(Value::as_bool) == Some(true) {
                    ok_count += 1;
                } else {
                    let desc = res_json
                        .get("description")
                        .and_then(Value::as_str)
                        .map(String::from)
                        .unwrap_or_else(|| format!("HTTP {}", status));
                    errors.push(format!("{}: {}", cid, desc));
                }
            }
            Err(_) => errors.push(format!("{}: request failed", cid)),
        }
    }
    if ok_count == chat_ids.len() {
        Json(json!({ "success": true, "message": "ok" }))
    } else if ok_count > 0 {
        Json(json!({
            "success": true,
            "message": format!("{}/{} OK, errors: {}", ok_count, chat_ids.len(), errors.join("; "))
        }))
    } else {
        Json(json!({ "success": false, "message": errors.join("; ") }))
    }
}

async fn handle_ocr_disabled() -> Json<Value> {
    // The settings web server is standalone; CAPTCHA recognition runs inside
    // the bot engine's ocr_client worker, not this server.
    Json(json!({ "answer": "", "disabled": true }))
}

async fn handle_query() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        "{\"data\":[]}",
    )
}

pub fn build_router(state: ServerState, www_dir: PathBuf) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    Router::new()
        .route("/version", get(handle_version))
        .route("/shutdown", get(handle_shutdown))
        .route("/sendkey", post(handle_sendkey))
        .route("/status", get(handle_status))
        .route("/instances", get(handle_instances))
        .route("/pause", get(handle_pause))
        .route("/resume", get(handle_resume))
        .route("/stop", get(handle_stop))
        .route("/run", get(handle_run))
        .route("/load", get(handle_load))
        .route("/save", post(handle_save))
        .route("/reset", get(handle_reset))
        .route(
            "/profiles",
            get(handle_profiles_get)
                .post(handle_profiles_post)
                .delete(handle_profiles_delete),
        )
        .route("/test_discord_webhook", post(handle_test_discord))
        .route("/test_telegram", post(handle_test_telegram))
        .route("/ocr", get(handle_ocr_disabled).post(handle_ocr_disabled))
        .route("/query", get(handle_query))
        .route("/question", get(handle_question))
        .fallback_service(ServeDir::new(www_dir))
        .layer(axum::middleware::map_response(|mut response: axum::response::Response| async move {
            response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }))
        .layer(cors)
        .with_state(state)
}

#[cfg(test)]
mod tests {
    #[test]
    fn profile_schedule_precedence() {
        assert_eq!(scheduled_pause(&json!({}), "12:34:56", "56"), None);
        let cfg = json!({"idle_keyword": "12:34", "resume_keyword_second": "56"});
        assert_eq!(scheduled_pause(&cfg, "12:34:55", "55"), Some(true));
        assert_eq!(scheduled_pause(&cfg, "12:34:56", "56"), Some(false));
    }

    use super::*;

    #[test]
    fn test_default_config_and_migration() {
        let old = json!({
            "homepage": "https://tixcraft.com",
            "advanced": {
                "ocr_model_path": "custom/model"
            },
            "accounts": {
                "discount_code": "PROMO123"
            }
        });
        let migrated = migrate_config(old);
        assert_eq!(migrated["ocr_captcha"]["path"], "custom/model");
        assert!(migrated["advanced"].get("ocr_model_path").is_none());
        assert_eq!(migrated["advanced"]["discount_code"], "PROMO123");
        assert!(migrated["accounts"].get("discount_code").is_none());
        assert_eq!(migrated["advanced"]["server_port"], CONST_SERVER_PORT);
        assert_eq!(migrated["date_auto_fallback"], false);
        assert_eq!(migrated["area_auto_fallback"], false);
    }

    #[test]
    fn test_heartbeat_busy_sec() {
        assert_eq!(get_heartbeat_busy_sec("1000", 1020), 0);
        assert_eq!(get_heartbeat_busy_sec("1000", 1035), 35);
        assert_eq!(get_heartbeat_busy_sec("corrupt", 1035), 0);
    }
}
