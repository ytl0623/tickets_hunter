//! Shared cross-platform pure utilities (ported from `src/util.py`).
//!
//! No platform selectors, URLs, or business logic belong in this module.

use std::fs;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use chrono::{Datelike, Local, NaiveDate, NaiveDateTime};
use rand::Rng;
use regex::Regex;
use serde_json::{json, Value};

pub const CONST_FROM_TOP_TO_BOTTOM: &str = "from top to bottom";
pub const CONST_FROM_BOTTOM_TO_TOP: &str = "from bottom to top";
pub const CONST_CENTER: &str = "center";
pub const CONST_RANDOM: &str = "random";

pub const CONST_KEYWORD_DELIMITER: char = ';';
pub const CONST_DEFAULT_INSTANCE_ID: &str = "default";

static INSTANCE_ID: OnceLock<RwLock<String>> = OnceLock::new();
static APP_ROOT_OVERRIDE: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();
static SHOW_TIMESTAMP: AtomicBool = AtomicBool::new(false);

fn instance_id_lock() -> &'static RwLock<String> {
    INSTANCE_ID.get_or_init(|| RwLock::new(CONST_DEFAULT_INSTANCE_ID.to_string()))
}

fn app_root_override_lock() -> &'static RwLock<Option<PathBuf>> {
    APP_ROOT_OVERRIDE.get_or_init(|| RwLock::new(None))
}

fn profile_name_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{1,32}$").expect("valid regex"))
}

fn html_tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<.*?>").expect("valid regex"))
}

pub fn set_show_timestamp(enabled: bool) {
    SHOW_TIMESTAMP.store(enabled, Ordering::Relaxed);
}

pub fn show_timestamp() -> bool {
    SHOW_TIMESTAMP.load(Ordering::Relaxed)
}

pub fn log_line(msg: &str) {
    let instance = get_instance_id();
    if show_timestamp() {
        let ts = Local::now().format("[%H:%M:%S]");
        println!("{} [{}] {}", ts, instance, msg);
    } else {
        println!("[{}] {}", instance, msg);
    }
}

pub fn is_valid_instance_id(instance_id: &str) -> bool {
    !instance_id.is_empty() && profile_name_regex().is_match(instance_id)
}

pub fn set_instance_id(instance_id: &str) -> bool {
    if is_valid_instance_id(instance_id) {
        if let Ok(mut guard) = instance_id_lock().write() {
            *guard = instance_id.to_string();
            return true;
        }
    }
    false
}

pub fn reset_instance_id() {
    if let Ok(mut guard) = instance_id_lock().write() {
        *guard = CONST_DEFAULT_INSTANCE_ID.to_string();
    }
}

pub fn get_instance_id() -> String {
    instance_id_lock()
        .read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| CONST_DEFAULT_INSTANCE_ID.to_string())
}

pub fn set_app_root_override(path: Option<PathBuf>) {
    if let Ok(mut guard) = app_root_override_lock().write() {
        *guard = path;
    }
}

/// Resolve the application root directory.
/// Mirrors `src/util.py::get_app_root()`: checks override/env first, then current dir or `src/`.
pub fn get_app_root() -> PathBuf {
    if let Ok(guard) = app_root_override_lock().read() {
        if let Some(ref p) = *guard {
            return p.clone();
        }
    }
    if let Ok(env_root) = std::env::var("TICKETS_HUNTER_APP_ROOT") {
        if !env_root.trim().is_empty() {
            return PathBuf::from(env_root);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("src").join("www").is_dir() {
            return cwd.join("src");
        }
        if cwd.join("www").is_dir() {
            return cwd;
        }
        if let Some(parent) = cwd.parent() {
            if parent.join("src").join("www").is_dir() {
                return parent.join("src");
            }
        }
        return cwd;
    }
    PathBuf::from(".")
}

pub fn get_instance_state_path(filename: &str) -> PathBuf {
    let app_root = get_app_root();
    let instance_id = get_instance_id();
    if instance_id == CONST_DEFAULT_INSTANCE_ID {
        return app_root.join(filename);
    }
    // Read-only flag checks must not register a phantom instance. Writers create parents.
    app_root.join("instances").join(instance_id).join(filename)
}

pub fn is_connectable(port: u16, host: &str) -> bool {
    let addr_str = format!("{}:{}", host, port);
    let Ok(addrs) = addr_str.to_socket_addrs() else {
        return false;
    };
    let timeout = Duration::from_secs(1);
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return true;
        }
    }
    false
}

pub fn is_connectable_addr(addr: SocketAddr) -> bool {
    TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok()
}

pub fn remove_html_tags(text: &str) -> String {
    html_tag_regex().replace_all(text, "").trim().to_string()
}

pub fn find_between(s: &str, first: &str, last: &str) -> String {
    if let Some(start_idx) = s.find(first) {
        let after_first = &s[start_idx + first.len()..];
        if let Some(end_idx) = after_first.find(last) {
            return after_first[..end_idx].to_string();
        }
    }
    String::new()
}

pub fn format_keyword_string(keyword: &str) -> String {
    if keyword.is_empty() {
        return String::new();
    }
    keyword.replace('\u{3000}', "")
}

pub fn format_keyword_for_display(keyword_string: &str) -> String {
    if keyword_string.is_empty() {
        return String::new();
    }
    let delim = CONST_KEYWORD_DELIMITER.to_string();
    let s = keyword_string
        .replace("\",\"", &format!("\"{}\"", delim))
        .replace("','", &format!("'{}'", delim));
    s.replace('"', "").replace('\'', "")
}

pub fn format_config_keyword_for_json(user_input: &str) -> String {
    if user_input.is_empty() {
        return String::new();
    }
    let mut cleaned = user_input.replace('"', "").replace('\'', "");
    if cleaned.starts_with('{') && cleaned.ends_with('}') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(user_input) {
            if let Some((_, first_val)) = map.into_iter().next() {
                cleaned = match first_val {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
            }
        }
    }
    if cleaned.starts_with('[') && cleaned.ends_with(']') && cleaned.len() >= 2 {
        cleaned = cleaned[1..cleaned.len() - 1]
            .replace('"', "")
            .replace('\'', "");
    }
    if cleaned.contains(CONST_KEYWORD_DELIMITER) {
        cleaned
            .split(CONST_KEYWORD_DELIMITER)
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(|item| format!("\"{}\"", item))
            .collect::<Vec<_>>()
            .join(",")
    } else {
        format!("\"{}\"", cleaned.trim())
    }
}

pub fn parse_keyword_string_to_array(keyword_string: &str) -> Vec<String> {
    let trimmed = keyword_string.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let wrapped = format!("[{}]", trimmed);
    match serde_json::from_str::<Vec<Value>>(&wrapped) {
        Ok(arr) => arr
            .into_iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Check if `text` matches any keyword group in `keyword_string`.
/// Matches `src/util.py::is_text_match_keyword(keyword_string, text)` semantics:
/// - Empty keyword or empty text returns `true` (callers must guard empty text before exclude).
/// - Semicolon `;` or JSON-quoted comma `,` acts as OR; space inside a group acts as AND.
pub fn is_text_match_keyword(keyword_string: &str, text: &str) -> bool {
    if keyword_string.is_empty() || text.is_empty() {
        return true;
    }

    let mut normalized_kw = keyword_string.to_string();
    if normalized_kw.contains(CONST_KEYWORD_DELIMITER) && !normalized_kw.contains('"') {
        normalized_kw = normalized_kw
            .split(CONST_KEYWORD_DELIMITER)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("\"{}\"", s))
            .collect::<Vec<_>>()
            .join(",");
    }
    if !normalized_kw.is_empty() && !normalized_kw.contains('"') {
        normalized_kw = format!("\"{}\"", normalized_kw);
    }

    let keyword_array = parse_keyword_string_to_array(&normalized_kw);
    for item_list in keyword_array {
        if item_list.is_empty() {
            return true;
        }
        if item_list.contains(' ') {
            if item_list.split(' ').all(|part| text.contains(part)) {
                return true;
            }
        } else if text.contains(&item_list) {
            return true;
        }
    }
    false
}

pub fn is_row_match_keyword(keyword_string: &str, row_text: &str) -> bool {
    let formatted_row = format_keyword_string(row_text);
    if keyword_string.is_empty() || formatted_row.is_empty() {
        return true;
    }
    let keyword_array = parse_keyword_string_to_array(keyword_string);
    for item_list in keyword_array {
        if item_list.is_empty() {
            return true;
        }
        if item_list.contains(' ') {
            if item_list
                .split(' ')
                .all(|part| formatted_row.contains(&format_keyword_string(part)))
            {
                return true;
            }
        } else if formatted_row.contains(&format_keyword_string(&item_list)) {
            return true;
        }
    }
    false
}

pub fn reset_row_text_if_match_keyword_exclude(config: &Value, row_text: &str) -> bool {
    if row_text.is_empty() {
        return false;
    }
    let exclude = config
        .get("keyword_exclude")
        .and_then(Value::as_str)
        .unwrap_or("");
    if exclude.is_empty() {
        false
    } else {
        is_row_match_keyword(exclude, row_text)
    }
}

pub fn get_target_index_by_mode(list_length: usize, auto_select_mode: &str) -> Option<usize> {
    if list_length == 0 {
        return None;
    }
    let mode = auto_select_mode.replace('_', " ");
    match mode.as_str() {
        CONST_FROM_BOTTOM_TO_TOP => Some(list_length - 1),
        CONST_CENTER => Some(list_length / 2),
        CONST_RANDOM => Some(rand::thread_rng().gen_range(0..list_length)),
        _ => Some(0),
    }
}

pub fn get_target_item_from_matched_list<'a, T>(
    matched_blocks: &'a [T],
    auto_select_mode: &str,
) -> Option<&'a T> {
    let idx = get_target_index_by_mode(matched_blocks.len(), auto_select_mode)?;
    matched_blocks.get(idx)
}

pub fn get_debug_mode(config: &Value) -> bool {
    config
        .get("advanced")
        .and_then(|a| a.get("verbose"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
pub struct DebugLogger {
    pub enabled: bool,
}

impl DebugLogger {
    pub fn new(config: Option<&Value>, enabled_override: Option<bool>) -> Self {
        let enabled = match enabled_override {
            Some(v) => v,
            None => config.map(get_debug_mode).unwrap_or(false),
        };
        Self { enabled }
    }

    pub fn log(&self, msg: &str) {
        if self.enabled && !msg.is_empty() {
            log_line(msg);
        }
    }
}

pub fn create_debug_logger(config: Option<&Value>) -> DebugLogger {
    DebugLogger::new(config, None)
}

pub fn get_reload_interval(config: &Value, default_val: f64) -> f64 {
    let Some(adv) = config.get("advanced") else {
        return default_val;
    };
    let interval = adv
        .get("auto_reload_page_interval")
        .and_then(Value::as_f64)
        .unwrap_or(default_val);
    let use_range = adv
        .get("auto_reload_page_interval_range")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !use_range {
        return interval;
    }
    let upper = adv
        .get("auto_reload_page_interval_max")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if !(interval > 0.0 && interval < upper) {
        return interval;
    }
    let drawn = rand::thread_rng().gen_range(interval..=upper);
    let rounded = (drawn * 100.0).round() / 100.0;
    rounded.clamp(interval, upper)
}

pub fn format_quota_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '「' | '『' | '〔' | '﹝' | '〈' | '《' | '［' | '〖' | '[' | '（' | '(' => {
                out.push('【')
            }
            '」' | '』' | '〕' | '﹞' | '〉' | '》' | '］' | '〗' | ']' | '）' | ')' => {
                out.push('】')
            }
            other => out.push(other),
        }
    }
    out
}

pub fn full2half(keyword: &str) -> String {
    let mut out = String::with_capacity(keyword.len());
    for ch in keyword.chars() {
        let code = ch as u32;
        if code == 0x3000 {
            out.push(' ');
        } else if (0xFF01..=0xFF5E).contains(&code) {
            if let Some(c) = char::from_u32(code - 0xFEE0) {
                out.push(c);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn chinese_numeric_to_int(ch: char) -> Option<u8> {
    let lower = ch.to_lowercase().to_string();
    match lower.as_str() {
        "0" | "０" | "零" => Some(0),
        "1" | "１" | "一" | "壹" | "①" | "❶" | "⑴" => Some(1),
        "2" | "２" | "二" | "貳" | "②" | "❷" | "⑵" => Some(2),
        "3" | "３" | "三" | "叁" | "③" | "❸" | "⑶" => Some(3),
        "4" | "４" | "四" | "肆" | "④" | "❹" | "⑷" => Some(4),
        "5" | "５" | "五" | "伍" | "⑤" | "❺" | "⑸" => Some(5),
        "6" | "６" | "六" | "陸" | "⑥" | "❻" | "⑹" => Some(6),
        "7" | "７" | "七" | "柒" | "⑦" | "❼" | "⑺" => Some(7),
        "8" | "８" | "八" | "捌" | "⑧" | "❽" | "⑻" => Some(8),
        "9" | "９" | "九" | "玖" | "⑨" | "❾" | "⑼" => Some(9),
        _ => None,
    }
}

pub fn normalize_chinese_numeric(keyword: &str) -> String {
    let mut ret = String::new();
    for ch in keyword.chars() {
        if let Some(d) = chinese_numeric_to_int(ch) {
            ret.push((b'0' + d) as char);
        }
    }
    ret
}

pub fn find_continuous_pattern(allowed: &str, text: &str) -> String {
    let mut ret = String::new();
    let mut started = false;
    for ch in text.chars() {
        if allowed.contains(ch) {
            if !started {
                started = true;
            }
            ret.push(ch);
        } else if started {
            break;
        }
    }
    ret
}

pub fn find_continuous_number(text: &str) -> String {
    find_continuous_pattern("0123456789", text)
}

pub fn find_continuous_text(text: &str) -> String {
    find_continuous_pattern(
        "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ",
        text,
    )
}

pub fn t_or_f(arg: &str) -> bool {
    let ua = arg.trim().to_uppercase();
    if ua.is_empty() {
        return false;
    }
    "TRUE".starts_with(&ua) || "YES".starts_with(&ua)
}

pub fn save_json(config: &Value, target_path: &Path) -> std::io::Result<()> {
    if let Some(parent) = target_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let json_str = serde_json::to_string_pretty(config)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    fs::write(target_path, json_str)
}

pub fn write_string_to_file(path: &Path, data: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path, data)
}

pub fn force_remove_file(path: &Path) {
    if path.exists() {
        let _ = fs::remove_file(path);
    }
}

pub fn build_discord_message(stage: &str, platform_name: &str, custom_message: &str) -> String {
    let trimmed = custom_message.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    match stage {
        "order" => format!(
            "[Tickets Hunter] {} 已進入結帳／付款頁面，請儘速手動完成付款！",
            platform_name
        ),
        _ => format!(
            "[Tickets Hunter] {} 已進入訂票頁面，請確認操作！",
            platform_name
        ),
    }
}

pub fn send_discord_webhook_async(
    webhook_url: String,
    stage: String,
    platform_name: String,
    verbose: bool,
    custom_message: String,
) {
    if webhook_url.trim().is_empty() {
        return;
    }
    tokio::spawn(async move {
        let content = build_discord_message(&stage, &platform_name, &custom_message);
        let payload = json!({
            "content": content,
            "username": "Tickets Hunter"
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build();
        if let Ok(client) = client {
            match client.post(&webhook_url).json(&payload).send().await {
                Ok(resp) if resp.status().is_success() => {
                    if verbose {
                        log_line("[Discord Webhook] Notification sent");
                    }
                }
                Ok(resp) => {
                    if verbose {
                        log_line(&format!(
                            "[Discord Webhook] Notification failed: HTTP {}",
                            resp.status().as_u16()
                        ));
                    }
                }
                Err(_) => {
                    if verbose {
                        // Never log webhook URL in error output
                        log_line("[Discord Webhook] Notification request failed");
                    }
                }
            }
        }
    });
}

pub fn build_telegram_message(stage: &str, platform_name: &str, custom_message: &str) -> String {
    build_discord_message(stage, platform_name, custom_message)
}

pub fn send_telegram_message_async(
    bot_token: String,
    chat_id: String,
    stage: String,
    platform_name: String,
    verbose: bool,
    custom_message: String,
) {
    if bot_token.trim().is_empty() || chat_id.trim().is_empty() {
        return;
    }
    tokio::spawn(async move {
        let text = build_telegram_message(&stage, &platform_name, &custom_message);
        let url = format!("https://api.telegram.org/bot{}/sendMessage", bot_token.trim());
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
        {
            Ok(c) => c,
            Err(_) => return,
        };
        for cid in chat_id.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let payload = json!({ "chat_id": cid, "text": text });
            match client.post(&url).json(&payload).send().await {
                Ok(resp) if resp.status().is_success() => {
                    if verbose {
                        log_line("[Telegram] Notification sent");
                    }
                }
                Ok(resp) => {
                    if verbose {
                        log_line(&format!(
                            "[Telegram] Notification failed: HTTP {}",
                            resp.status().as_u16()
                        ));
                    }
                }
                Err(_) => {
                    if verbose {
                        // Never log bot token in error output
                        log_line("[Telegram] Notification request failed");
                    }
                }
            }
        }
    });
}

/// Yii2 CaptchaAction generateValidationHash: sum(ord(c) << i for i, c).
pub fn yii_captcha_hash(code: &str) -> u64 {
    code.to_lowercase()
        .chars()
        .enumerate()
        .fold(0u64, |acc, (i, c)| acc + ((c as u64) << i))
}

/// Verify a 4-char OCR answer against the Yii2 captcha hash1.
pub fn yii_captcha_verify(answer: &str, hash1: u64) -> bool {
    !answer.is_empty() && answer.chars().count() == 4 && yii_captcha_hash(answer) == hash1
}

/// Find edit-distance-1 corrections (a-z, length 4) matching expected_hash.
pub fn yii_captcha_edit1(pred: &str, expected_hash: u64) -> Vec<String> {
    let chars: Vec<char> = pred.to_lowercase().chars().collect();
    if chars.len() != 4 {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for pos in 0..4usize {
        let fixed_sum: u64 = (0..4usize)
            .filter(|&j| j != pos)
            .map(|j| (chars[j] as u64) << j)
            .sum();
        let shift: u64 = 1u64 << pos;
        if expected_hash <= fixed_sum {
            continue;
        }
        let remainder = expected_hash - fixed_sum;
        if remainder % shift != 0 {
            continue;
        }
        let c_code = remainder / shift;
        if !(97..=122).contains(&c_code) {
            continue;
        }
        let candidate_char = char::from_u32(c_code as u32).unwrap_or('\0');
        if candidate_char == chars[pos] {
            continue;
        }
        let mut corrected = chars.clone();
        corrected[pos] = candidate_char;
        candidates.push(corrected.into_iter().collect());
    }
    candidates
}

/// Strip the first and last Unicode scalar values of `s`.
fn trim_outer_chars(s: &str) -> String {
    let mut chars = s.chars();
    let _ = chars.next();
    let _ = chars.next_back();
    chars.as_str().to_string()
}

/// Return true if every character is an ASCII letter or ASCII digit.
/// Mirrors `src/util.py::is_all_alpha_or_numeric` (used to filter out CJK option labels).
pub fn is_all_alpha_or_numeric(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_ascii_alphabetic() || c.is_ascii_digit())
}

/// Convert a sample hint string (e.g. `"Ab12"`) into a regex pattern.
/// Mirrors `src/util.py::convert_string_to_pattern`.
pub fn convert_string_to_pattern(my_str: &str, dynamic_length: bool) -> String {
    if my_str.is_empty() {
        return String::new();
    }
    let mut formatted = String::new();
    for ch in my_str.chars() {
        if "()[]<>{}-".contains(ch) {
            formatted.push('\\');
            formatted.push(ch);
            continue;
        }
        if ch.is_ascii_uppercase() {
            formatted.push_str("[A-Z]");
        } else if ch.is_ascii_lowercase() {
            formatted.push_str("[a-z]");
        } else if ch.is_ascii_digit() {
            formatted.push_str(r"[\d]");
        }
    }
    if dynamic_length {
        for _ in 0..10 {
            formatted = formatted.replace("[A-Z][A-Z]", "[A-Z]");
            formatted = formatted.replace("[a-z][a-z]", "[a-z]");
            formatted = formatted.replace(r"[\d][\d]", r"[\d]");
        }
        formatted = formatted.replace("[A-Z]", "[A-Z]+");
        formatted = formatted.replace("[a-z]", "[a-z]+");
        formatted = formatted.replace(r"[\d]", r"[\d]+");
    }
    formatted
}

/// Detect whether the question explicitly asks to keep symbols/brackets in the answer.
/// Mirrors `src/util.py::check_answer_keep_symbol`.
pub fn check_answer_keep_symbol(captcha_text_div_text: &str) -> bool {
    let mut tmp = captcha_text_div_text.to_string();
    for (from, to) in [
        ("也", "須"),
        ("必須", "須"),
        ("全都", "都"),
        ("全部都", "都"),
        ("一致", "相同"),
        ("一樣", "相同"),
        ("相等", "相同"),
    ] {
        tmp = tmp.replace(from, to);
    }
    if tmp.contains("符號須都相同") || tmp.contains("符號都相同") || tmp.contains("符號須相同")
    {
        return true;
    }
    for word in [
        "含", "和", "與", "還有", "及", "以及", "需", "必須", "而且", "且", "一模",
    ] {
        tmp = tmp.replace(word, "");
    }
    tmp.contains("大小寫括號相同")
}

/// Normalize a verification question string before option/hint extraction.
/// Mirrors `src/util.py::format_question_string`.
pub fn format_question_string(
    example_symbol: &str,
    input_symbol: &str,
    captcha_text_div_text: &str,
) -> String {
    let mut tmp = captcha_text_div_text.replace("  ", " ").replace('：', ":");
    for stop in ["輸入法", "請問", "請將", "請在", "請以", "請回答", "請"] {
        tmp = tmp.replace(stop, "");
    }
    tmp = tmp.replace("例如", example_symbol);
    tmp = tmp.replace("如:", example_symbol);
    tmp = tmp.replace("如為", &format!("{}為", example_symbol));
    tmp = tmp.replace("舉例", example_symbol);
    if !tmp.contains(example_symbol) {
        tmp = tmp.replace('例', example_symbol);
    }
    tmp = tmp.replace("ex:", example_symbol);
    tmp = tmp.replace("Ex:", example_symbol);

    for symbol_if in ["假設", "如果", "若"] {
        if tmp.contains(symbol_if) && tmp.contains("答案") {
            tmp = tmp.replace("覺得", "").replace("認為", "");
            tmp = tmp.replace(
                &format!("{}你答案", symbol_if),
                &format!("{}答案", example_symbol),
            );
            tmp = tmp.replace(
                &format!("{}答案", symbol_if),
                &format!("{}答案", example_symbol),
            );
        }
    }

    tmp = tmp.replace("填入", input_symbol);
    tmp = tmp.replace('？', "?");
    tmp = tmp.replace('（', "(").replace('）', ")");
    tmp
}

/// Extract multiple-choice options from formatted question text (【A】/(A)/[A]/A)/etc.).
/// Mirrors `src/util.py::guess_answer_list_from_multi_options`.
pub fn guess_answer_list_from_multi_options(
    tmp_text: &str,
    config: Option<&Value>,
) -> Vec<String> {
    let debug = create_debug_logger(config);
    let mut options_list: Vec<String> = Vec::new();
    let mut matched_pattern = "";

    let try_regex = |pattern: &str, text: &str| -> Vec<String> {
        let Ok(re) = Regex::new(pattern) else {
            return Vec::new();
        };
        let found: Vec<String> = re.find_iter(text).map(|m| m.as_str().to_string()).collect();
        if found.len() <= 2 {
            Vec::new()
        } else {
            found
        }
    };

    let patterns: &[(&str, bool)] = &[
        ("【.{1,4}】", tmp_text.contains('【') && tmp_text.contains('】')),
        (r"\(.{1,4}\)", tmp_text.contains('(') && tmp_text.contains(')')),
        (r"\[.{1,4}\]", tmp_text.contains('[') && tmp_text.contains(']')),
        (r"\n.{1,4}\)", tmp_text.contains('\n') && tmp_text.contains(')')),
        (r"\n.{1,4}\]", tmp_text.contains('\n') && tmp_text.contains(']')),
        (r"\n.{1,4}】", tmp_text.contains('\n') && tmp_text.contains('】')),
        (r"\n.{1,4}:", tmp_text.contains('\n') && tmp_text.contains(':')),
    ];

    for (pat, cond) in patterns {
        if !options_list.is_empty() {
            break;
        }
        if *cond {
            let found = try_regex(pat, tmp_text);
            if !found.is_empty() {
                options_list = found;
                matched_pattern = pat;
            }
        }
    }

    if options_list.is_empty()
        && tmp_text.contains(' ')
        && tmp_text.contains('?')
        && ['.', ':', ')', ']', '>'].iter().any(|c| tmp_text.contains(*c))
    {
        let pat = r"[ /\n\|;\.\?]{1}.{1}[\.:)\]>]{1}.{2,3}";
        let found = try_regex(pat, tmp_text);
        if !found.is_empty() {
            options_list = found
                .into_iter()
                .filter_map(|item| {
                    let mut s = item.trim();
                    for prefix in ['.', '?', '|', ';', '/'] {
                        if let Some(rest) = s.strip_prefix(prefix) {
                            s = rest;
                        }
                    }
                    s.trim().chars().next().map(|c| c.to_string())
                })
                .collect();
            matched_pattern = pat;
        }
    }

    debug.log(&format!("matched pattern: {}", matched_pattern));
    let is_trim_quota = !check_answer_keep_symbol(tmp_text);
    debug.log(&format!("is_trim_quota: {}", is_trim_quota));

    let mut return_list: Vec<String> = Vec::new();
    if options_list.len() > 2 {
        let mut is_all_same_len = true;
        let mut len_counts: std::collections::HashMap<usize, usize> =
            std::collections::HashMap::new();
        let char_lens: Vec<usize> = options_list.iter().map(|s| s.chars().count()).collect();
        for i in 0..char_lens.len() {
            if i + 1 < char_lens.len() && char_lens[i] != char_lens[i + 1] {
                is_all_same_len = false;
            }
            *len_counts.entry(char_lens[i]).or_insert(0) += 1;
        }

        if is_all_same_len {
            for each_option in &options_list {
                if each_option.chars().count() > 2 && is_trim_quota {
                    return_list.push(trim_outer_chars(each_option));
                } else {
                    return_list.push(each_option.clone());
                }
            }
        } else if let Some((&target_len, _)) = len_counts.iter().max_by_key(|&(_, count)| count) {
            if target_len > 0 {
                for each_option in &options_list {
                    if each_option.chars().count() == target_len {
                        if each_option.chars().count() > 2 && is_trim_quota {
                            return_list.push(trim_outer_chars(each_option));
                        } else {
                            return_list.push(each_option.clone());
                        }
                    }
                }
            }
        }
    }

    if return_list.len() <= 2 {
        return Vec::new();
    }

    let alnum_only: Vec<String> = return_list
        .iter()
        .filter(|item| is_all_alpha_or_numeric(item))
        .cloned()
        .collect();
    if alnum_only.len() >= 3 {
        return_list = alnum_only;
    }

    return_list
}

/// Extract option tokens wrapped in delimiter pairs when half-width ("半形") is requested.
/// Mirrors `src/util.py::guess_answer_list_from_symbols`.
pub fn guess_answer_list_from_symbols(captcha_text_div_text: &str) -> Vec<String> {
    let tmp_text = captcha_text_div_text
        .replace(['?', '？', '。'], " ");
    if !tmp_text.contains("半形") {
        return Vec::new();
    }
    let pairs = [
        ("(", ")"),
        ("[", "]"),
        ("{", "}"),
        (" ", ":"),
        (" ", "."),
        (" ", ")"),
        (" ", "-"),
    ];
    for (left, right) in pairs {
        if tmp_text.contains(left) && tmp_text.contains(right) {
            let pat = format!(r"\{}[\w]+\{}", left, right);
            if let Ok(re) = Regex::new(&pat) {
                let matches: Vec<&str> = re.find_iter(&tmp_text).map(|m| m.as_str()).collect();
                if matches.len() > 1 {
                    let mut out = Vec::new();
                    for opt in matches {
                        if opt.chars().count() > 2 {
                            let inner = trim_outer_chars(opt);
                            if !inner.is_empty() {
                                out.push(inner);
                            }
                        }
                    }
                    if !out.is_empty() {
                        return out;
                    }
                }
            }
        }
    }
    Vec::new()
}

/// Locate the bracketed official hint segment containing `symbol`.
/// Mirrors `src/util.py::get_offical_hint_string_from_symbol`.
pub fn get_offical_hint_string_from_symbol(
    symbol: &str,
    tmp_text: &str,
    config: Option<&Value>,
) -> String {
    let debug = create_debug_logger(config);
    if !tmp_text.contains(symbol) {
        return String::new();
    }
    let bracket_patterns = [
        ('【', '】', "【.*?】"),
        ('(', ')', r"\(.*?\)"),
        ('[', ']', r"\[.*?\]"),
    ];
    for (open, close, pat) in bracket_patterns {
        if tmp_text.contains(open) && tmp_text.contains(close) {
            if let Ok(re) = Regex::new(pat) {
                for m in re.find_iter(tmp_text) {
                    let hint = m.as_str();
                    if hint.contains(symbol) {
                        debug.log(&format!("official hint matched: {}", hint));
                        return trim_outer_chars(hint);
                    }
                }
            }
        }
    }
    tmp_text.to_string()
}

/// Extract the numeric count character immediately preceding `target_symbol` in `tmp_text`.
fn extract_hint_char_count(tmp_text: &str, target_symbol: &str) -> Option<(usize, usize, usize)> {
    let star_idx = tmp_text.find(target_symbol)?;
    let space_idx = tmp_text[star_idx..]
        .find(' ')
        .map(|rel| star_idx + rel)
        .unwrap_or(tmp_text.len());
    let prev_char = tmp_text[..star_idx].chars().next_back();
    if let Some(ch) = prev_char {
        if let Some(n) = chinese_numeric_to_int(ch) {
            let adjusted_start = star_idx - ch.len_utf8();
            return Some((adjusted_start, space_idx, n as usize));
        }
    }
    Some((star_idx, space_idx, 0))
}

/// Internal hint extractor returning `(Option<Vec<String>>, official_hint_answer)`.
/// `None` distinguishes a single example-only match from an empty match (used for permutation checks).
fn guess_answer_list_from_hint_inner(
    example_symbol: &str,
    input_symbol: &str,
    captcha_text_div_text: &str,
    config: Option<&Value>,
) -> (Option<Vec<String>>, String) {
    let debug = create_debug_logger(config);
    let tmp_text = format_question_string(example_symbol, input_symbol, captcha_text_div_text);

    let my_question = if let Some(idx) = tmp_text.find('?') {
        &tmp_text[..idx + '?'.len_utf8()]
    } else if let Some(idx) = tmp_text.find('。') {
        &tmp_text[..idx + '。'.len_utf8()]
    } else {
        tmp_text.as_str()
    };

    let mut official_hint = String::new();
    let mut official_hint_answer = String::new();
    let mut my_answer_formatted = String::new();

    if tmp_text.contains("答案") && tmp_text.contains(input_symbol) {
        official_hint = get_offical_hint_string_from_symbol(input_symbol, &tmp_text, config);
        if !official_hint.is_empty() {
            if let Some((_, right_part)) = official_hint.split_once(input_symbol) {
                let right_owned = right_part.to_string();
                if official_hint.len() == tmp_text.len() {
                    official_hint = right_owned.clone();
                }
                let new_hint = find_continuous_text(&right_owned);
                if !new_hint.is_empty() {
                    official_hint_answer = new_hint;
                }
            }
        }
    }

    if official_hint.is_empty() {
        official_hint = get_offical_hint_string_from_symbol(example_symbol, &tmp_text, config);
        if !official_hint.is_empty() {
            if let Some((_, right_part)) = official_hint.split_once(example_symbol) {
                let right_owned = right_part.to_string();
                if official_hint.len() == tmp_text.len() {
                    official_hint = right_owned.clone();
                }
                let new_hint = find_continuous_text(&right_owned);
                if !new_hint.is_empty() {
                    official_hint_answer = new_hint;
                }
            }
        }
    }

    if !official_hint_answer.is_empty() {
        if let Some((prefix, _)) = official_hint.split_once(&official_hint_answer) {
            official_hint = prefix.to_string();
        }
    }

    // Rule 4: "*" marker without parentheses
    if official_hint.is_empty() {
        if let Some(star_idx) = tmp_text.find('*') {
            let after_star = star_idx + 1;
            let end_idx = tmp_text[after_star..]
                .find(' ')
                .map(|rel| after_star + rel)
                .unwrap_or(tmp_text.len());
            official_hint = tmp_text[star_idx..end_idx].to_string();
        }
    }

    // Merge next space-delimited block if it contains the example symbol
    if !official_hint.is_empty() {
        let target_sym = format!("{} ", official_hint);
        if let Some(star_idx) = tmp_text.find(&target_sym) {
            let next_start = star_idx + target_sym.len();
            let next_end = tmp_text[next_start..]
                .find(' ')
                .map(|rel| next_start + rel)
                .unwrap_or(tmp_text.len());
            let next_block = &tmp_text[next_start..next_end];
            if next_block.contains(example_symbol) {
                official_hint.push(' ');
                official_hint.push_str(next_block);
            }
        }
    }

    // Rule 5: explicit character-count prompts ("n個半形英文大寫", etc.)
    if official_hint.is_empty() {
        let count_rules: &[(&str, Option<char>, bool)] = &[
            ("個半形英文大寫", Some('A'), false),
            ("個英文大寫", Some('A'), false),
            ("個半形英文小寫", Some('a'), false),
            ("個英文小寫", Some('a'), false),
            ("個英數半形字", None, true),
            ("個半形", None, true),
        ];
        for &(sym, fill_ch, is_alnum_pat) in count_rules {
            if let Some((start, end, count)) = extract_hint_char_count(&tmp_text, sym) {
                if count > 0 {
                    if let Some(ch) = fill_ch {
                        official_hint_answer = ch.to_string().repeat(count);
                    } else if is_alnum_pat {
                        my_answer_formatted = r"[A-Za-z\d]".repeat(count);
                    }
                }
                official_hint = tmp_text[start..end].to_string();
            }
        }
    }

    if !official_hint.is_empty() && !official_hint_answer.is_empty() {
        debug.log(&format!("official_hint_answer: {}", official_hint_answer));
        my_answer_formatted = convert_string_to_pattern(&official_hint_answer, true);
    }

    let mut my_options = tmp_text.clone();
    if my_question.len() < tmp_text.len() {
        my_options = my_options.replace(my_question, "");
    }
    if !official_hint.is_empty() {
        my_options = my_options.replace(&official_hint, "");
    }

    // Rule 7: "ex:" in raw question text
    if !official_hint.is_empty() && tmp_text.contains(example_symbol) {
        let raw_lower = captcha_text_div_text.replace("Ex:", "ex:");
        if let Some(idx) = raw_lower.find("ex:") {
            let start = if idx > 0 {
                raw_lower[..idx]
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0)
            } else {
                0
            };
            my_options = raw_lower[start..].to_string();
        }
    }

    let mut my_answer_delimitor: Option<char> = None;
    if !my_answer_formatted.is_empty() {
        if let Ok(re) = Regex::new(&my_answer_formatted) {
            if let Some(m) = re.find(&my_options) {
                let tail = &my_options[m.end()..];
                if tail.chars().count() >= 2 {
                    if let Some(ch) = tail.chars().next() {
                        if ")].: }".contains(ch) {
                            my_answer_delimitor = Some(ch);
                        }
                    }
                }
            }
        }
    }

    let is_trim_quota = !check_answer_keep_symbol(&tmp_text);
    if my_answer_formatted.is_empty() {
        return (Some(Vec::new()), official_hint_answer);
    }

    let new_pattern = if let Some(delim) = my_answer_delimitor {
        format!("{}\\{}", my_answer_formatted, delim)
    } else {
        my_answer_formatted.clone()
    };

    let mut found: Vec<String> = Regex::new(&new_pattern)
        .map(|re| re.find_iter(&my_options).map(|m| m.as_str().to_string()).collect())
        .unwrap_or_default();

    if found.len() == 1 {
        found = Regex::new(&my_answer_formatted)
            .map(|re| re.find_iter(&my_options).map(|m| m.as_str().to_string()).collect())
            .unwrap_or_default();
    }

    if found.len() == 1 {
        // Single match typically corresponds only to the example text itself.
        return (None, official_hint_answer);
    }

    if is_trim_quota {
        if let Some(delim) = my_answer_delimitor {
            for item in &mut found {
                *item = item.replace(delim, "");
            }
        }
    }

    (Some(found), official_hint_answer)
}

/// Generate all r-length permutations joined as strings (bounded to prevent combinatorial blowup).
fn generate_joined_permutations(items: &[String], r: usize) -> Vec<String> {
    if r == 0 || r > items.len() || items.len() > 8 || r > 5 {
        return Vec::new();
    }
    let mut results = Vec::new();
    let mut used = vec![false; items.len()];
    let mut current: Vec<&str> = Vec::with_capacity(r);

    fn backtrack<'a>(
        items: &'a [String],
        r: usize,
        used: &mut [bool],
        current: &mut Vec<&'a str>,
        results: &mut Vec<String>,
    ) {
        if current.len() == r {
            results.push(current.concat());
            return;
        }
        for i in 0..items.len() {
            if !used[i] {
                used[i] = true;
                current.push(&items[i]);
                backtrack(items, r, used, current, results);
                current.pop();
                used[i] = false;
            }
        }
    }

    backtrack(items, r, &mut used, &mut current, &mut results);
    results
}

/// Guess candidate answers from a verification question using options, hints, permutations, and symbols.
/// Mirrors `src/util.py::get_answer_list_by_question`.
pub fn get_answer_list_by_question(
    example_symbol: &str,
    input_symbol: &str,
    captcha_text_div_text: &str,
    config: Option<&Value>,
) -> Vec<String> {
    let debug = create_debug_logger(config);
    let tmp_text = format_question_string(example_symbol, input_symbol, captcha_text_div_text);

    let mut return_list = guess_answer_list_from_multi_options(&tmp_text, config);
    if !return_list.is_empty() {
        debug.log(&format!(
            "found, guess_answer_list_from_multi_options: {:?}",
            return_list
        ));
    }

    if return_list.is_empty() {
        let (hint_list, _) = guess_answer_list_from_hint_inner(
            example_symbol,
            input_symbol,
            captcha_text_div_text,
            config,
        );
        return_list = hint_list.unwrap_or_default();
    } else {
        let (hint_list_2, official_hint_answer) = guess_answer_list_from_hint_inner(
            example_symbol,
            input_symbol,
            captcha_text_div_text,
            config,
        );
        let mut is_match_factorial = false;
        let mut multiple = 0usize;
        if hint_list_2.is_none()
            && official_hint_answer.chars().count() >= 3
            && return_list.len() >= 3
        {
            let first_len = return_list[0].chars().count();
            if first_len > 0 {
                multiple = official_hint_answer.chars().count() / first_len;
                if multiple >= 3 {
                    is_match_factorial = true;
                }
            }
        }
        if is_match_factorial {
            let order_keywords = [
                "排列", "排序", "依序", "順序", "遞增", "遞減", "升冪", "降冪", "新到舊",
                "舊到新", "小到大", "大到小", "高到低", "低到高",
            ];
            is_match_factorial = order_keywords.iter().any(|kw| tmp_text.contains(kw));
        }
        if is_match_factorial {
            let perms = generate_joined_permutations(&return_list, multiple);
            if !perms.is_empty() {
                return_list = perms;
            }
        }
    }

    if return_list.is_empty() {
        return_list = guess_answer_list_from_symbols(captcha_text_div_text);
        if !return_list.is_empty() {
            debug.log(&format!(
                "found, guess_answer_list_from_symbols: {:?}",
                return_list
            ));
        }
    }

    return_list
}

/// Parse a KKTIX web date string (e.g. `"2026/05/01 19:30"` or `"2026/05/01(五) 19:30"`)
/// into the answer format requested by a date verification question.
/// Mirrors `src/util.py::get_answer_string_from_web_date`.
pub fn get_answer_string_from_web_date(
    example_symbol: &str,
    input_symbol: &str,
    web_datetime: Option<&str>,
    captcha_text_div_text: &str,
    config: Option<&Value>,
) -> Option<String> {
    let debug = create_debug_logger(config);
    let raw_web = web_datetime?.trim();
    if raw_web.is_empty() {
        return None;
    }

    let is_date_q = (captcha_text_div_text.contains("半形")
        && captcha_text_div_text.contains('字')
        && [
            "演出日期",
            "活動日期",
            "表演日期",
            "開始日期",
            "演唱會日期",
            "展覽日期",
            "音樂會日期",
        ]
        .iter()
        .any(|kw| captcha_text_div_text.contains(kw)))
        || captcha_text_div_text.contains("the date of the show you purchased");

    if !is_date_q {
        return None;
    }

    let formatted = format_question_string(example_symbol, input_symbol, captcha_text_div_text);
    let mut fmt_str: Option<&str> = None;

    if formatted.contains("4位半形") {
        fmt_str = Some("%m%d");
    }

    if fmt_str.is_none() {
        if let Some((_, after_ex)) = formatted.split_once(example_symbol) {
            if let Some((_, after_in)) = after_ex.split_once(input_symbol) {
                let num_text = find_continuous_number(after_in);
                let pat = convert_string_to_pattern(&num_text, false);
                if pat == r"[\d][\d][\d][\d][\d][\d][\d][\d]" {
                    fmt_str = Some("%Y%m%d");
                } else if pat == r"[\d][\d][\d][\d]" {
                    fmt_str = Some("%m%d");
                }
            } else {
                // Also support direct "範例：0501" or "範例：20260501" without second "輸入"
                let num_text = find_continuous_number(after_ex);
                let pat = convert_string_to_pattern(&num_text, false);
                if pat == r"[\d][\d][\d][\d][\d][\d][\d][\d]" {
                    fmt_str = Some("%Y%m%d");
                } else if pat == r"[\d][\d][\d][\d]" {
                    fmt_str = Some("%m%d");
                }
            }
        }
    }

    if fmt_str.is_none() {
        let cur_year = Local::now().year();
        for guess_year in (cur_year - 4)..=(cur_year + 2) {
            let year_str = guess_year.to_string();
            if let Some(idx) = formatted.find(&year_str) {
                let mut hint = &formatted[idx..];
                if let Some((_, right)) = hint.split_once(example_symbol) {
                    hint = right;
                }
                for delim in ['，', '。', ' '] {
                    if let Some((left, _)) = hint.split_once(delim) {
                        hint = left;
                    }
                }
                let hint = hint.trim_end_matches([')', '(', '.', '。', '）', '（', '[', ']']);
                let pat = convert_string_to_pattern(hint, false);
                if pat == r"[\d][\d][\d][\d][\d][\d][\d][\d]" {
                    fmt_str = Some("%Y%m%d");
                } else if hint.contains('/') {
                    let parts: Vec<&str> = hint.split('/').collect();
                    if parts.len() == 3
                        && parts[0].len() == 4
                        && parts[1].len() == 2
                        && parts[2].len() == 2
                        && parts.iter().all(|p| p.chars().all(|c| c.is_ascii_digit()))
                    {
                        fmt_str = Some("%Y/%m/%d");
                    }
                }
                break;
            }
        }
    }

    let fmt = fmt_str?;
    // Extract YYYY/MM/DD from strings like "2026/05/01 19:30" or "2026/05/01(五) 19:30"
    let date_part = raw_web
        .split([' ', '(', '（'])
        .next()
        .unwrap_or(raw_web)
        .trim();
    let parsed = NaiveDate::parse_from_str(date_part, "%Y/%m/%d").ok()?;
    let ans = parsed.format(fmt).to_string();
    debug.log(&format!("web date_time answer: {}", ans));
    Some(ans)
}

/// Parse a KKTIX web date/time string (e.g. `"2026/05/01 19:30 (+0800)"`)
/// into the answer format requested by a time verification question.
/// Mirrors `src/util.py::get_answer_string_from_web_time`.
pub fn get_answer_string_from_web_time(
    example_symbol: &str,
    input_symbol: &str,
    web_datetime: Option<&str>,
    captcha_text_div_text: &str,
    config: Option<&Value>,
) -> Option<String> {
    let debug = create_debug_logger(config);
    let raw_web = web_datetime?.trim();
    if raw_web.is_empty() {
        return None;
    }

    let is_time_q = captcha_text_div_text.contains("半形")
        && [
            "演出時間",
            "表演時間",
            "開始時間",
            "演唱會時間",
            "展覽時間",
            "音樂會時間",
            "the time of the show you purchased",
        ]
        .iter()
        .any(|kw| captcha_text_div_text.contains(kw));

    if !is_time_q {
        return None;
    }

    let tmp_text = format_question_string(example_symbol, input_symbol, captcha_text_div_text);
    let mut hint = tmp_text.as_str();
    if let Some((_, right)) = hint.split_once(example_symbol) {
        hint = right;
    }
    for delim in ['，', '。', ' '] {
        if let Some((left, _)) = hint.split_once(delim) {
            hint = left;
        }
    }
    let hint = hint
        .trim_start_matches([':', '：', '(', '（', '[', '【', ' '])
        .trim_end_matches([')', '(', '.', '。', '）', '（', '[', ']', '】', ' ']);
    let is_12h = tmp_text.contains("12小時");
    let pat = convert_string_to_pattern(hint, false);
    let fmt = if hint.contains(':') && pat == r"[\d][\d][\d][\d]" {
        if is_12h { "%I:%M" } else { "%H:%M" }
    } else if pat == r"[\d][\d][\d][\d]" {
        if is_12h { "%I%M" } else { "%H%M" }
    } else {
        return None;
    };

    // Strip parenthesized weekday/timezone markers like "2026/05/01(五) 19:30 (+0800)"
    let mut cleaned = String::with_capacity(raw_web.len());
    let mut depth = 0usize;
    for ch in raw_web.chars() {
        match ch {
            '(' | '（' => depth += 1,
            ')' | '）' => depth = depth.saturating_sub(1),
            _ if depth == 0 => cleaned.push(ch),
            _ => {}
        }
    }
    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    if tokens.len() < 2 {
        return None;
    }
    let joined = format!("{} {}", tokens[0], tokens[1]);
    let parsed = NaiveDateTime::parse_from_str(&joined, "%Y/%m/%d %H:%M").ok()?;
    let ans = parsed.format(fmt).to_string();
    debug.log(&format!("web time answer: {}", ans));
    Some(ans)
}

/// Parse a verification prompt string into a list of candidate answers.
/// Mirrors `src/util.py::get_answer_list_from_question_string`.
pub fn get_answer_list_from_question_string(
    captcha_text_div_text: &str,
    config: Option<&Value>,
) -> Vec<String> {
    get_answer_list_from_question_string_with_web_datetime(captcha_text_div_text, None, config)
}

/// Parse a verification prompt string with optional KKTIX event date/time context.
pub fn get_answer_list_from_question_string_with_web_datetime(
    captcha_text_div_text: &str,
    web_datetime: Option<&str>,
    config: Option<&Value>,
) -> Vec<String> {
    let debug = create_debug_logger(config);
    const CONST_EXAMPLE_SYMBOL: &str = "範例";
    const CONST_INPUT_SYMBOL: &str = "輸入";

    let mut inferred_answer: Option<String> = None;

    // Rule 1: 「...」 quoted instruction ("請在下方空白處輸入引號內文字：「DELIGHT」")
    if captcha_text_div_text.contains('「')
        && captcha_text_div_text.contains('」')
        && ["空白", "輸入", "引號", "文字"]
            .iter()
            .all(|kw| captcha_text_div_text.contains(kw))
    {
        let temp = find_between(captcha_text_div_text, "「", "」")
            .trim()
            .to_string();
        if !temp.is_empty() {
            inferred_answer = Some(temp);
        }
    }

    // Rule 2: Short single-line bracketed instruction ("請在下方空白處輸入括號內數字【一二三】")
    if inferred_answer.is_none() {
        let mut formatted = format_quota_string(captcha_text_div_text.trim());
        for (from, to) in [
            ("請輸入", "輸入"),
            ("的", ""),
            ("之內", "內"),
            ("之中", "中"),
            ("括弧", "括號"),
            ("引號", "括號"),
            ("括號中", "括號內"),
            ("數字", "文字"),
        ] {
            formatted = formatted.replace(from, to);
        }
        if formatted.chars().count() <= 30
            && !formatted.contains('\n')
            && formatted.contains('【')
            && formatted.contains('】')
            && ["輸入", "括號", "文字"]
                .iter()
                .all(|kw| formatted.contains(kw))
        {
            let mut temp = find_between(&formatted, "【", "】")
                .trim()
                .replace(' ', "");
            if !temp.is_empty() {
                if captcha_text_div_text.contains("數字") {
                    temp = normalize_chinese_numeric(&temp);
                }
                if !temp.is_empty() {
                    inferred_answer = Some(temp);
                }
            }
        }
    }

    // Rule 3: Convert Chinese numerals in brackets to Arabic numerals ("請將括弧內文字轉換為阿拉伯數字")
    if inferred_answer.is_none() {
        let mut formatted = format_quota_string(captcha_text_div_text.trim());
        for (from, to) in [
            ("請輸入", "輸入"),
            ("的", ""),
            ("之內", "內"),
            ("之中", "中"),
            ("括弧", "括號"),
            ("引號", "括號"),
            ("括號中", "括號內"),
            ("修改", "轉換"),
            ("調整", "轉換"),
            ("改變", "轉換"),
            ("改為", "轉換"),
            ("置換", "轉換"),
            ("換成", "轉換"),
        ] {
            formatted = formatted.replace(from, to);
        }
        if formatted.chars().count() <= 30
            && !formatted.contains('\n')
            && formatted.contains('【')
            && formatted.contains('】')
            && ["轉換", "數字", "文字"]
                .iter()
                .all(|kw| formatted.contains(kw))
        {
            let temp = find_between(&formatted, "【", "】")
                .trim()
                .replace(' ', "");
            let converted = normalize_chinese_numeric(&temp);
            if !converted.is_empty() {
                inferred_answer = Some(converted);
            }
        }
    }

    // Rule 4: 【...】 with quote instruction ("請在下方空格輸入引號內文字【...】" / "半形...輸入...引號...字")
    if inferred_answer.is_none()
        && captcha_text_div_text.contains('【')
        && captcha_text_div_text.contains('】')
    {
        let cond1 = captcha_text_div_text.contains('下')
            && captcha_text_div_text.contains('空')
            && captcha_text_div_text.contains(CONST_INPUT_SYMBOL)
            && captcha_text_div_text.contains("引號")
            && captcha_text_div_text.contains('字');
        let cond2 = captcha_text_div_text.contains("半形")
            && captcha_text_div_text.contains(CONST_INPUT_SYMBOL)
            && captcha_text_div_text.contains("引號")
            && captcha_text_div_text.contains('字');
        if cond1 || cond2 {
            let temp = find_between(captcha_text_div_text, "【", "】")
                .trim()
                .to_string();
            if !temp.is_empty() {
                inferred_answer = Some(temp);
            }
        }
    }

    // Rule 4b: KKTIX event date / time questions ("演出日期" / "演出時間")
    if inferred_answer.is_none() {
        inferred_answer = get_answer_string_from_web_date(
            CONST_EXAMPLE_SYMBOL,
            CONST_INPUT_SYMBOL,
            web_datetime,
            captcha_text_div_text,
            config,
        );
    }
    if inferred_answer.is_none() {
        inferred_answer = get_answer_string_from_web_time(
            CONST_EXAMPLE_SYMBOL,
            CONST_INPUT_SYMBOL,
            web_datetime,
            captcha_text_div_text,
            config,
        );
    }

    // Rule 5: "name of event" with "(...ans:VALUE)"
    if inferred_answer.is_none()
        && captcha_text_div_text.contains("name of event")
        && captcha_text_div_text.contains('(')
        && captcha_text_div_text.contains(')')
        && captcha_text_div_text.to_lowercase().contains("ans:")
    {
        if let Some(open_idx) = captcha_text_div_text.find('(') {
            if let Some(colon_rel) = captcha_text_div_text[open_idx..].find(':') {
                let val_start = open_idx + colon_rel + 1;
                if let Some(close_rel) = captcha_text_div_text[val_start..].find(')') {
                    let ans = captcha_text_div_text[val_start..val_start + close_rel].to_string();
                    if !ans.is_empty() {
                        inferred_answer = Some(ans);
                    }
                }
            }
        }
    }

    // Combined two-question guard: skip guessing when two separate questions are combined
    let mut is_combine_two =
        captcha_text_div_text.contains("第一題") && captcha_text_div_text.contains("第二題");
    let has_two_word =
        captcha_text_div_text.contains("二題") || captcha_text_div_text.contains("2題");
    if has_two_word {
        if (captcha_text_div_text.contains("Q1.") && captcha_text_div_text.contains("Q2."))
            || (captcha_text_div_text.contains("Q1:") && captcha_text_div_text.contains("Q2:"))
            || (captcha_text_div_text.contains("Q1 ") && captcha_text_div_text.contains("Q2 "))
        {
            is_combine_two = true;
        }
    }
    if is_combine_two {
        inferred_answer = None;
    }

    if let Some(ans) = inferred_answer {
        debug.log(&format!("got an inferred_answer_string: {}", ans));
        vec![ans]
    } else if !is_combine_two {
        let answers = get_answer_list_by_question(
            CONST_EXAMPLE_SYMBOL,
            CONST_INPUT_SYMBOL,
            captcha_text_div_text,
            config,
        );
        debug.log(&format!("guess answer list: {:?}", answers));
        answers
    } else {
        debug.log("skip to guess answer because of combine question...");
        Vec::new()
    }
}

/// Guess candidate answers for a TixCraft `/ticket/verify/` prompt.
/// Mirrors `src/util.py::guess_tixcraft_question` (and fixes Python's `[answer_list]` bug).
pub fn guess_tixcraft_question(question_text: &str, config: Option<&Value>) -> Vec<String> {
    let debug = create_debug_logger(config);
    if question_text.is_empty() {
        return Vec::new();
    }
    let formatted = format_quota_string(question_text);
    debug.log(&format!("formated_html_text: {}", formatted));

    if formatted.contains("輸入\"YES\"")
        && (formatted.contains("已詳閱") || formatted.contains("請詳閱"))
        && formatted.contains("同意")
    {
        return vec!["YES".to_string()];
    }

    if (formatted.contains("驗證碼") || formatted.contains("驗證欄位"))
        && (formatted.contains("已詳閱") || formatted.contains("請詳閱"))
        && formatted.contains("輸入【同意】")
    {
        return vec!["同意".to_string()];
    }

    get_answer_list_from_question_string(question_text, config)
}

fn parse_guess_string_items(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let wrapped = format!("[{}]", trimmed);
    if let Ok(arr) = serde_json::from_str::<Vec<Value>>(&wrapped) {
        return arr
            .into_iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s),
                Value::Number(n) => Some(n.to_string()),
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            })
            .collect();
    }
    // Convenience fallback when a user hand-edited plain unquoted answers (e.g. "CODE1;CODE2")
    if !trimmed.contains('"') && !trimmed.contains('[') && !trimmed.contains('{') {
        let sep = if trimmed.contains(CONST_KEYWORD_DELIMITER) {
            CONST_KEYWORD_DELIMITER
        } else {
            ','
        };
        return trimmed
            .split(sep)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
    }
    Vec::new()
}

/// Read candidate answers from `advanced.user_guess_string` plus the per-instance online answer file.
/// Mirrors `src/util.py::get_answer_list_from_user_guess_string`.
pub fn get_answer_list_from_user_guess_string(
    config: &Value,
    online_answer_filename: &str,
) -> Vec<String> {
    let mut result = Vec::new();
    let local_raw = config
        .get("advanced")
        .and_then(|a| a.get("user_guess_string"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !local_raw.is_empty() {
        result.extend(parse_guess_string_items(local_raw));
    }

    if !online_answer_filename.is_empty() {
        let answer_path = get_instance_state_path(online_answer_filename);
        if let Ok(contents) = fs::read_to_string(&answer_path) {
            if let Some(first_line) = contents.lines().next() {
                if !first_line.trim().is_empty() {
                    result.extend(parse_guess_string_items(first_line));
                }
            }
        }
    }

    result
}

/// Extract first/last N characters from `answer_list` when the question asks for e.g. 末4碼 or 前6碼.
/// Mirrors `src/util.py::extract_answer_by_question_pattern`.
pub fn extract_answer_by_question_pattern(
    answer_list: &[String],
    question_text: &str,
) -> Option<String> {
    if answer_list.is_empty() || question_text.is_empty() {
        return None;
    }
    let mut processed = question_text.to_string();
    for (cn, digit) in [
        ("一", "1"),
        ("二", "2"),
        ("三", "3"),
        ("四", "4"),
        ("五", "5"),
        ("六", "6"),
        ("七", "7"),
        ("八", "8"),
        ("九", "9"),
        ("十", "10"),
    ] {
        processed = processed.replace(cn, digit);
    }

    for pat in [r"末(\d+)碼", r"後(\d+)碼", r"最後(\d+)碼", r"末(\d+)位"] {
        if let Ok(re) = Regex::new(pat) {
            if let Some(caps) = re.captures(&processed) {
                if let Ok(n) = caps[1].parse::<usize>() {
                    if n > 0 {
                        for ans in answer_list {
                            let chars: Vec<char> = ans.chars().collect();
                            if chars.len() >= n {
                                return Some(chars[chars.len() - n..].iter().collect());
                            }
                        }
                    }
                }
            }
        }
    }

    for pat in [r"前(\d+)碼", r"首(\d+)碼", r"前(\d+)位"] {
        if let Ok(re) = Regex::new(pat) {
            if let Some(caps) = re.captures(&processed) {
                if let Ok(n) = caps[1].parse::<usize>() {
                    if n > 0 {
                        for ans in answer_list {
                            let chars: Vec<char> = ans.chars().collect();
                            if chars.len() >= n {
                                return Some(chars[..n].iter().collect());
                            }
                        }
                    }
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_keyword_matching_or_and_semicolon() {
        assert!(is_text_match_keyword("\"VIP\",\"1F\"", "VIP Rock Area"));
        assert!(is_text_match_keyword("\"VIP Rock\"", "VIP Rock Area"));
        assert!(!is_text_match_keyword("\"VIP 2F\"", "VIP Rock Area"));
        assert!(is_text_match_keyword("3,280;2,680", "票價 2,680 元"));
        assert!(!is_text_match_keyword("3,280;2,680", "票價 1,880 元"));
    }

    #[test]
    fn test_keyword_display_and_json_roundtrip() {
        let json_kw = format_config_keyword_for_json("AA BB;3,280;CC");
        assert_eq!(json_kw, "\"AA BB\",\"3,280\",\"CC\"");
        let display_kw = format_keyword_for_display(&json_kw);
        assert_eq!(display_kw, "AA BB;3,280;CC");
    }

    #[test]
    fn test_exclude_guards_empty_text() {
        let cfg = json!({ "keyword_exclude": "\"輪椅\",\"身障\"" });
        assert!(!reset_row_text_if_match_keyword_exclude(&cfg, ""));
        assert!(reset_row_text_if_match_keyword_exclude(&cfg, "身障席 800"));
        assert!(!reset_row_text_if_match_keyword_exclude(&cfg, "特區 A 5800"));
    }

    #[test]
    fn test_selection_modes() {
        assert_eq!(get_target_index_by_mode(5, CONST_FROM_TOP_TO_BOTTOM), Some(0));
        assert_eq!(get_target_index_by_mode(5, "from_bottom_to_top"), Some(4));
        assert_eq!(get_target_index_by_mode(5, CONST_CENTER), Some(2));
        assert_eq!(get_target_index_by_mode(0, CONST_RANDOM), None);
    }

    #[test]
    fn test_remove_html_tags_and_full2half() {
        assert_eq!(remove_html_tags("<td><b>2026/05/01</b> 立即訂購</td>"), "2026/05/01 立即訂購");
        assert_eq!(full2half("ＡＢＣ　１２３"), "ABC 123");
        assert_eq!(normalize_chinese_numeric("貳零二六"), "2026");
    }

    #[test]
    fn test_yii_captcha_hash_and_edit1() {
        assert_eq!(yii_captcha_hash("abcd"), 1489);
        assert!(yii_captcha_verify("abcd", yii_captcha_hash("abcd")));
        assert!(!yii_captcha_verify("abc", yii_captcha_hash("abcd")));
        // Change one character of a code and confirm edit1 recovers a candidate
        // whose Yii2 hash matches (collisions are possible with base-2 weights).
        for (pred, actual) in [("abce", "abcd"), ("zbcd", "abcd"), ("abcx", "abcd")] {
            let hash = yii_captcha_hash(actual);
            assert!(!yii_captcha_verify(pred, hash));
            let candidates = yii_captcha_edit1(pred, hash);
            assert!(candidates.iter().any(|c| c == actual));
            assert!(candidates.iter().all(|c| yii_captcha_hash(c) == hash));
        }
    }

    #[test]
    fn test_reload_interval_range() {
        let cfg = json!({
            "advanced": {
                "auto_reload_page_interval": 2.0,
                "auto_reload_page_interval_range": true,
                "auto_reload_page_interval_max": 3.5
            }
        });
        for _ in 0..20 {
            let v = get_reload_interval(&cfg, 0.0);
            assert!((2.0..=3.5).contains(&v));
        }
    }

    #[test]
    fn test_guess_tixcraft_question_rules() {
        // Rule: YES / 同意
        assert_eq!(
            guess_tixcraft_question("已詳閱上述注意事項並同意，請輸入\"YES\"", None),
            vec!["YES"]
        );
        assert_eq!(
            guess_tixcraft_question("請詳閱規定，驗證碼欄位輸入【同意】", None),
            vec!["同意"]
        );
        // Rule: quoted text 「...」
        assert_eq!(
            guess_tixcraft_question("請在下方空白處輸入引號內文字：「DELIGHT」", None),
            vec!["DELIGHT"]
        );
        // Rule: bracketed Chinese numeric conversion
        assert_eq!(
            guess_tixcraft_question("請將括弧內文字轉換為阿拉伯數字【貳零二六】", None),
            vec!["2026"]
        );
        // Rule: multiple-choice options
        let mc = "請問本場演唱會的日期為何？\n(A) 5/1\n(B) 5/2\n(C) 5/3\n(D) 5/4";
        assert_eq!(guess_tixcraft_question(mc, None), vec!["A", "B", "C", "D"]);
        // Rule: combined two questions skipped
        let two_q = "第一題：請輸入(A) 第二題：請輸入(B)\n(A) 1 (B) 2 (C) 3";
        assert!(guess_tixcraft_question(two_q, None).is_empty());
    }

    #[test]
    fn test_user_guess_string_and_pattern_extraction() {
        let cfg = json!({
            "advanced": {
                "user_guess_string": "\"ANS1\",\"ANS2\",123456"
            }
        });
        let answers = get_answer_list_from_user_guess_string(&cfg, "");
        assert_eq!(answers, vec!["ANS1", "ANS2", "123456"]);

        let plain_cfg = json!({
            "advanced": {
                "user_guess_string": "CODEA;CODEB"
            }
        });
        assert_eq!(
            get_answer_list_from_user_guess_string(&plain_cfg, ""),
            vec!["CODEA", "CODEB"]
        );

        let nums = vec!["0912345678".to_string()];
        assert_eq!(
            extract_answer_by_question_pattern(&nums, "請輸入手機末四碼"),
            Some("5678".to_string())
        );
        assert_eq!(
            extract_answer_by_question_pattern(&nums, "請輸入會員卡號前6碼"),
            Some("091234".to_string())
        );
        assert_eq!(
            extract_answer_by_question_pattern(&nums, "請問主題曲名稱"),
            None
        );

        // KKTIX event date / time questions
        assert_eq!(
            get_answer_list_from_question_string_with_web_datetime(
                "請問本場演出日期為何？請以4位半形數字輸入（如為2月30日，請輸入0230）",
                Some("2026/05/09 19:30 (+0800)"),
                None,
            ),
            vec!["0509"]
        );
        assert_eq!(
            get_answer_list_from_question_string_with_web_datetime(
                "請問本場演出時間為何？請以半形數字輸入（例如：1830）",
                Some("2026/05/09(六) 19:30 (+0800)"),
                None,
            ),
            vec!["1930"]
        );
        assert_eq!(
            get_answer_list_from_question_string_with_web_datetime(
                "請問本場演出時間為何？請以半形輸入（例如：18:30）",
                Some("2026/05/09 19:30 (+0800)"),
                None,
            ),
            vec!["19:30"]
        );
    }
}
