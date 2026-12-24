//! Shared cross-platform pure utilities (ported from `src/util.py`).
//!
//! No platform selectors, URLs, or business logic belong in this module.

use std::fs;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use chrono::Local;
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
}
