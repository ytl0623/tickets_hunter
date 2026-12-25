//! TixCraft platform module (ported from `src/platforms/tixcraft.py`).
//!
//! Implements Stages 3-11 (activity detail redirect, date selection, area selection,
//! ticket quantity assignment, terms agreement, no-CAPTCHA submission, and checkout
//! detection/notification).
//!
//! Safety boundaries:
//! - Never auto-pays on checkout pages (notifies user only).
//! - On TixCraft's own image CAPTCHA, recognition runs locally via ddddocr
//!   (Python worker) and falls back to focusing the input for manual entry when
//!   the worker is unavailable; anti-bot challenges are never bypassed.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Value};
use url::Url;

use crate::cdp_common::{
    asyncio_sleep_with_pause_check, check_and_handle_pause, nodriver_check_checkbox_enhanced,
    nodriver_current_url, nodriver_press_button, send_discord_notification,
    send_telegram_notification, write_question_to_file, CdpTab, CONST_NATIVE_INPUT_SETTER_JS,
};
use crate::ocr_client::OcrWorker;
use crate::settings::CONST_MAXBOT_ANSWER_ONLINE_FILE;
use crate::util;

const CONST_TIXCRAFT_CAPTCHA_IMAGE_ID: &str = "TicketForm_verifyCode-image";
const CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR: &str = "#TicketForm_verifyCode";
const CONST_TIXCRAFT_FAST_POLL_INTERVAL_MS: u64 = 20;
const CONST_TIXCRAFT_CAPTCHA_ERROR_KEYWORDS: &[&str] = &[
    "verification code",
    "incorrect",
    "try again",
    "captcha",
    "wrong code",
    "驗證碼",
    "验证码",
    "認証コード",
    "確認コード",
];
const CONST_TIXCRAFT_OCR_MAX_ATTEMPTS: usize = 5;
const CONST_TIXCRAFT_OCR_RELOAD_AFTER_FAILS: usize = 3;
const CONST_TIXCRAFT_OCR_CANVAS_WAIT: Duration = Duration::from_secs(3);
const CONST_TIXCRAFT_OCR_RELOAD_WAIT: Duration = Duration::from_millis(2500);
const CONST_TIXCRAFT_CAPTCHA_SUBMIT_GUARD_SEC: f64 = 1.5;
const CONST_TIXCRAFT_VERIFY_READY_WAIT_SEC: f64 = 3.0;

// Keywords that identify serial-number / membership-code / promo-code style
// verify prompts -- i.e. prompts the discount_code setting can actually answer.
// Used as a guard for the discount_code fallback in nodriver_tixcraft_input_check_code
// to avoid wasting an attempt on unrelated questions (math, common knowledge, etc.).
const SERIAL_CODE_QUESTION_KEYWORDS: &[&str] = &[
    "會員",
    "会员",
    "序號",
    "序号",
    "編號",
    "编号",
    "員編",
    "会員番号",
    "シリアル",
    "회원",
    "멤버십",
    "membership",
    "member id",
    "member no",
    "serial",
    "weverse",
    "優惠碼",
    "优惠码",
    "折扣碼",
    "折扣码",
    "兌換碼",
    "兑换码",
    "promo",
    "discount",
    "coupon",
];

const SOLD_OUT_KEYWORDS: &[&str] = &[
    "選購一空",
    "已售完",
    "Sold out",
    "No tickets available",
    "空席なし",
    "完売した",
];

const FIND_TICKET_KEYWORDS: &[&str] = &[
    "立即訂購",
    "Find tickets",
    "Start ordering",
    "お申込みへ進む",
];

const CONST_TIXCRAFT_TICKET_SELECTS_JS: &str = r#"
(() => {
    let selects = Array.from(document.querySelectorAll('.mobile-select'));
    if (selects.length === 0) {
        selects = Array.from(document.querySelectorAll('select[id*="TicketForm_ticketPrice_"]'));
    }
    return selects.map((sel, idx) => {
        const row = sel.closest ? sel.closest('tr') : null;
        const nameEl = row ? (row.querySelector('h4') || row.querySelector('td.fcBlue')) : null;
        return {
            index: idx,
            id: sel.id || '',
            disabled: !!sel.disabled,
            value: sel.value || '0',
            nameHtml: nameEl ? nameEl.outerHTML : '',
            options: Array.from(sel.options).map((opt) => ({
                value: opt.value || '',
                text: (opt.textContent || '').trim(),
                disabled: !!opt.disabled,
            })),
        };
    });
})()
"#;

#[derive(Debug, Clone)]
struct GameRowMeta {
    html: String,
    data_href: String,
}

#[derive(Debug, Clone)]
struct GameListSnapshot {
    status: String,
    lang: String,
    rows: Vec<GameRowMeta>,
}

#[derive(Debug, Clone)]
struct PrefetchedGameList {
    url: String,
    result: GameListSnapshot,
    ts: Instant,
}

#[derive(Debug, Clone)]
struct AreaMeta {
    text: String,
    font_text: String,
    href: String,
    area_url: String,
}

#[derive(Debug, Clone)]
struct ZoneSnapshot {
    has_zone: bool,
    areas: Vec<AreaMeta>,
    li_count: usize,
}

#[derive(Debug, Clone)]
struct AtomicTicketProbe {
    ticket_filled: bool,
    agree_ok: bool,
    agree_reason: String,
    has_captcha: bool,
    input_exists: bool,
    yii_hash: u64,
    captcha_status: String,
    captcha_src: String,
    captcha_data_url: String,
}

/// Shared alert state updated by the background JS dialog handler.
#[derive(Debug, Default)]
struct AlertSharedState {
    sold_out_cooldown_until: f64,
    captcha_submit_until: f64,
    captcha_submit_url: String,
    captcha_alert_detected: bool,
}

/// Per-session state replacing Python's module-level `_state` dict.
pub struct TixcraftState {
    pub start_time: Option<Instant>,
    pub done_time: Option<Instant>,
    pub elapsed_printed: Option<f64>,
    pub is_popup_checkout: bool,
    pub played_sound_ticket: bool,
    pub played_sound_order: bool,
    pub printed_completed: bool,
    pub alert_handler_registered: bool,
    pub area_retry_count: usize,
    pub last_homepage_redirect_time: f64,
    pub html_lang: String,
    pub queue_it_enter_time: Option<Instant>,
    date_nav_until: f64,
    date_nav_url: String,
    area_click_until: f64,
    area_click_url: String,
    chained_next_url: String,
    prefetched_game_list: Option<PrefetchedGameList>,
    ticket_assigned_keys: HashSet<String>,
    manual_captcha_prompted_url: String,
    ocr_completed_url: String,
    ocr_manual_fallback_url: String,
    tm_phase: String,
    tm_area_url: String,
    tm_retry_count: usize,
    tm_date_clicked_url: String,
    tm_last_reload_at: Option<Instant>,
    verify_fail_list: Vec<String>,
    verify_ready_wait: Option<(i64, Instant)>,
    verify_last_question: String,
    ocr: OcrWorker,
    shared_alerts: Arc<Mutex<AlertSharedState>>,
}

impl Default for TixcraftState {
    fn default() -> Self {
        Self {
            start_time: None,
            done_time: None,
            elapsed_printed: None,
            is_popup_checkout: false,
            played_sound_ticket: false,
            played_sound_order: false,
            printed_completed: false,
            alert_handler_registered: false,
            area_retry_count: 0,
            last_homepage_redirect_time: 0.0,
            html_lang: String::new(),
            queue_it_enter_time: None,
            date_nav_until: 0.0,
            date_nav_url: String::new(),
            area_click_until: 0.0,
            area_click_url: String::new(),
            chained_next_url: String::new(),
            prefetched_game_list: None,
            ticket_assigned_keys: HashSet::new(),
            manual_captcha_prompted_url: String::new(),
            ocr_completed_url: String::new(),
            ocr_manual_fallback_url: String::new(),
            tm_phase: "area_select".to_string(),
            tm_area_url: String::new(),
            tm_retry_count: 0,
            tm_date_clicked_url: String::new(),
            tm_last_reload_at: None,
            verify_fail_list: Vec::new(),
            verify_ready_wait: None,
            verify_last_question: String::new(),
            ocr: OcrWorker::default(),
            shared_alerts: Arc::new(Mutex::new(AlertSharedState::default())),
        }
    }
}

impl TixcraftState {
    /// Load the local ddddocr model in the background during startup.
    pub fn prewarm_ocr(&self, config: &Value) {
        self.ocr.prewarm(config, "tixcraft");
    }
}

fn now_epoch_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn should_leave_dialog_to_user(url: &str) -> bool {
    let lower = url.to_lowercase();
    lower.contains("/ticket/checkout") || lower.contains("/ticket/order")
}

/// Return true when a `/ticket/verify/` prompt asks for a member/serial/promo code.
pub fn is_serial_code_question(question_text: &str) -> bool {
    if question_text.is_empty() {
        return false;
    }
    let lower = question_text.to_lowercase();
    SERIAL_CODE_QUESTION_KEYWORDS
        .iter()
        .any(|kw| lower.contains(&kw.to_lowercase()))
}

/// Stage 7/8: Fill and submit a TixCraft verification form (`/ticket/verify/`).
/// Mirrors `src/platforms/tixcraft.py::nodriver_fill_verify_form`.
#[allow(clippy::too_many_arguments)]
async fn nodriver_fill_verify_form(
    tab: &CdpTab,
    config: &Value,
    inferred_answer_string: &str,
    input_text_css: &str,
    next_step_button_css: &str,
    submit_by_enter: bool,
    check_input_interval_sec: f64,
    state: &mut TixcraftState,
) -> bool {
    let debug = util::create_debug_logger(Some(config));
    let selector_js = serde_json::to_string(input_text_css).unwrap_or_else(|_| "\"\"".to_string());

    let probe_js = format!(
        r#"(() => {{
            const input = document.querySelector({selector});
            if (input) {{
                const form = input.closest("form");
                const $ = window.jQuery;
                const events = (form && $ && $._data) ? ($._data(form, "events") || {{}}) : {{}};
                return {{
                    exists: true,
                    value: input.value || "",
                    ready: document.readyState === "complete" || !!events.submit,
                    page: Math.round(performance.timeOrigin || 0)
                }};
            }}
            return {{ exists: false, value: "", ready: false, page: 0 }};
        }})()"#,
        selector = selector_js
    );

    let Ok(input_info) = tab
        .evaluate_with_timeout(&probe_js, Duration::from_secs(2))
        .await
    else {
        return false;
    };

    if !input_info
        .get("exists")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        debug.log(&format!(
            "[VERIFY FORM] Input field not found: {}",
            input_text_css
        ));
        return false;
    }

    // TixCraft binds the ajax submit handler on jQuery ready. Submitting before
    // that posts natively and reloads the page without an alert while marking the
    // answer in verify_fail_list. Cap the wait per document (timeOrigin).
    let is_ready = input_info
        .get("ready")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !inferred_answer_string.is_empty() && !is_ready {
        let page_id = input_info.get("page").and_then(Value::as_i64).unwrap_or(0);
        let wait_started = match state.verify_ready_wait {
            Some((prev_page, ts)) if prev_page == page_id => ts,
            _ => {
                let now = Instant::now();
                state.verify_ready_wait = Some((page_id, now));
                now
            }
        };
        if wait_started.elapsed().as_secs_f64() < CONST_TIXCRAFT_VERIFY_READY_WAIT_SEC {
            debug.log("[VERIFY FORM] Page still loading, waiting before submit");
            let wait_sec = 0.05_f64.min(check_input_interval_sec.max(0.01));
            let _ = asyncio_sleep_with_pause_check(Duration::from_secs_f64(wait_sec)).await;
            return false;
        }
        debug.log(&format!(
            "[VERIFY FORM] Submit handler not detected after {:.0}s, submitting anyway",
            CONST_TIXCRAFT_VERIFY_READY_WAIT_SEC
        ));
    } else {
        state.verify_ready_wait = None;
    }

    let inputed_value = input_info
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or("");
    debug.log(&format!(
        "[VERIFY FORM] Current input value: '{}', answer to fill: '{}'",
        inputed_value, inferred_answer_string
    ));

    if !inferred_answer_string.is_empty() {
        if inputed_value != inferred_answer_string {
            let answer_js =
                serde_json::to_string(inferred_answer_string).unwrap_or_else(|_| "\"\"".to_string());
            let fill_js = format!(
                r#"(() => {{
                    {setter}
                    const input = document.querySelector({selector});
                    if (!input || input.disabled) return false;
                    return setNativeInputValue(input, {answer});
                }})()"#,
                setter = CONST_NATIVE_INPUT_SETTER_JS,
                selector = selector_js,
                answer = answer_js
            );
            let filled_ok = tab
                .evaluate_with_timeout(&fill_js, Duration::from_secs(2))
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !filled_ok {
                debug.log(
                    "[VERIFY FORM] Native input setter did not confirm value, skipping submit",
                );
                return false;
            }
            debug.log(&format!(
                "[VERIFY FORM] Filled answer: {}",
                inferred_answer_string
            ));
        }

        let pre_submit_url = tab.cached_url();
        let mut is_button_clicked = false;

        if submit_by_enter {
            let enter_js = format!(
                r#"(() => {{
                    const input = document.querySelector({selector});
                    if (!input) return false;
                    const event = new KeyboardEvent('keydown', {{
                        key: 'Enter',
                        code: 'Enter',
                        keyCode: 13,
                        which: 13,
                        bubbles: true
                    }});
                    input.dispatchEvent(event);
                    const form = input.closest('form');
                    if (form) form.submit();
                    return true;
                }})()"#,
                selector = selector_js
            );
            is_button_clicked = tab
                .evaluate_with_timeout(&enter_js, Duration::from_secs(2))
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if is_button_clicked {
                debug.log("[VERIFY FORM] Submitted by Enter key");
            }
        } else if !next_step_button_css.is_empty() {
            if nodriver_press_button(tab, next_step_button_css).await {
                is_button_clicked = true;
                debug.log(&format!(
                    "[VERIFY FORM] Clicked submit button: {}",
                    next_step_button_css
                ));
            }
        }

        if is_button_clicked {
            state.verify_ready_wait = None;
            if !state
                .verify_fail_list
                .iter()
                .any(|x| x == inferred_answer_string)
            {
                state
                    .verify_fail_list
                    .push(inferred_answer_string.to_string());
            }
            debug.log(&format!(
                "[VERIFY FORM] Answer sent, attempt #{}",
                state.verify_fail_list.len()
            ));

            // Stage 8: exit immediately on URL transition instead of a blind 300ms sleep
            for _ in 0..5 {
                if asyncio_sleep_with_pause_check(Duration::from_millis(50)).await {
                    break;
                }
                let mut cur_url = tab.cached_url();
                if cur_url.is_empty() || cur_url == pre_submit_url {
                    if let Ok(Value::String(href)) = tab
                        .evaluate_with_timeout("window.location.href", Duration::from_millis(250))
                        .await
                    {
                        if !href.is_empty() {
                            tab.set_cached_url(&href);
                            cur_url = href;
                        }
                    }
                }
                if !pre_submit_url.is_empty() && !cur_url.is_empty() && cur_url != pre_submit_url {
                    state.chained_next_url = cur_url;
                    break;
                }
            }
            return true;
        }
    } else if inputed_value.is_empty() {
        let focus_js = format!(
            r#"(() => {{
                const input = document.querySelector({selector});
                if (input && document.activeElement !== input) {{
                    input.focus();
                    return true;
                }}
                return false;
            }})()"#,
            selector = selector_js
        );
        let _ = tab
            .evaluate_with_timeout(&focus_js, Duration::from_secs(1))
            .await;
        let _ = asyncio_sleep_with_pause_check(Duration::from_secs_f64(
            check_input_interval_sec.max(0.05),
        ))
        .await;
        debug.log("[VERIFY FORM] No answer, focused input field");
    }

    false
}

/// Stage 7/8: Read `.zone-verify` prompt, resolve candidate answer, and submit checkCode.
/// Mirrors `src/platforms/tixcraft.py::nodriver_tixcraft_input_check_code`.
async fn nodriver_tixcraft_input_check_code(
    tab: &CdpTab,
    config: &Value,
    state: &mut TixcraftState,
    question_selector: &str,
) -> bool {
    let debug = util::create_debug_logger(Some(config));
    let sel_js = serde_json::to_string(question_selector).unwrap_or_else(|_| "\"\"".to_string());
    let read_js = format!(
        r#"(() => {{
            const el = document.querySelector({selector});
            if (!el) return "";
            return (el.innerText || el.textContent || "").trim();
        }})()"#,
        selector = sel_js
    );

    let question_text = tab
        .evaluate_with_timeout(&read_js, Duration::from_secs(2))
        .await
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();

    if question_text.is_empty() {
        return false;
    }

    if state.verify_last_question != question_text {
        write_question_to_file(&question_text);
        state.verify_last_question = question_text.clone();
    }

    // Priority 1: user_guess_string + MAXBOT_ONLINE_ANSWER.txt
    let mut answer_list =
        util::get_answer_list_from_user_guess_string(config, CONST_MAXBOT_ANSWER_ONLINE_FILE);

    // Priority 2: auto_guess_options (rule-based question / option inference)
    if answer_list.is_empty() {
        let auto_guess = config
            .get("advanced")
            .and_then(|a| a.get("auto_guess_options"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if auto_guess {
            answer_list = util::guess_tixcraft_question(&question_text, Some(config));
        }
    }

    // Priority 3: discount_code fallback only for member/serial/promo-code prompts
    if answer_list.is_empty() {
        let discount_code = config
            .get("advanced")
            .and_then(|a| a.get("discount_code"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !discount_code.is_empty() && is_serial_code_question(&question_text) {
            debug.log("[VERIFY] Using discount_code as serial-code fallback answer");
            answer_list.push(discount_code.to_string());
        }
    }

    let inferred_answer = answer_list
        .iter()
        .find(|item| !state.verify_fail_list.iter().any(|failed| failed == *item))
        .cloned()
        .unwrap_or_default();

    debug.log(&format!(
        "[VERIFY] inferred_answer='{}', candidates={:?}",
        inferred_answer, answer_list
    ));

    nodriver_fill_verify_form(
        tab,
        config,
        &inferred_answer,
        "input[name='checkCode']",
        "button.btn.btn-primary",
        false,
        0.2,
        state,
    )
    .await
}

/// Stage 7/8: TixCraft `/ticket/verify/` verification entry point.
/// Mirrors `src/platforms/tixcraft.py::nodriver_tixcraft_verify`.
pub async fn nodriver_tixcraft_verify(
    tab: &CdpTab,
    config: &Value,
    state: &mut TixcraftState,
) -> bool {
    nodriver_tixcraft_input_check_code(tab, config, state, ".zone-verify").await
}

fn is_page_reload_enabled(config: &Value, debug: &util::DebugLogger, tag: &str) -> bool {
    let interval = util::get_reload_interval(config, 0.0);
    if interval < 0.0 {
        debug.log(&format!("[{}] Page reload disabled (interval < 0)", tag));
        false
    } else {
        true
    }
}

fn resolve_target_url(base_url: &str, target_url: &str) -> String {
    if target_url.starts_with('/') {
        if let Ok(base) = Url::parse(base_url) {
            if let Ok(joined) = base.join(target_url) {
                return joined.to_string();
            }
        }
    }
    target_url.to_string()
}

async fn tixcraft_fast_navigate(tab: &CdpTab, target_url: &str) -> bool {
    let base = tab.cached_url();
    let resolved = resolve_target_url(&base, target_url);
    tab.navigate(&resolved).await.is_ok()
}

async fn tixcraft_wait_url_change(
    tab: &CdpTab,
    prev_url: &str,
    state: &TixcraftState,
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if check_and_handle_pause() {
            return String::new();
        }
        let cooldown = state
            .shared_alerts
            .lock()
            .map(|g| g.sold_out_cooldown_until)
            .unwrap_or(0.0);
        if cooldown > now_epoch_f64() {
            return String::new();
        }
        let cached = tab.cached_url();
        if !cached.is_empty() && cached != prev_url {
            return cached;
        }
        if let Ok(Value::String(cur)) = tab
            .evaluate_with_timeout("window.location.href", Duration::from_millis(300))
            .await
        {
            if !cur.is_empty() && cur != prev_url {
                tab.set_cached_url(&cur);
                return cur;
            }
        }
        if asyncio_sleep_with_pause_check(Duration::from_millis(
            CONST_TIXCRAFT_FAST_POLL_INTERVAL_MS,
        ))
        .await
        {
            return String::new();
        }
    }
    String::new()
}

async fn tixcraft_wait_and_read_game_list(
    tab: &CdpTab,
    timeout: Duration,
    expected_path: &str,
) -> GameListSnapshot {
    let deadline = Instant::now() + timeout;
    let expected_js = serde_json::to_string(expected_path).unwrap_or_else(|_| "\"\"".to_string());
    let js = format!(
        r#"(() => {{
            const expectedPath = {expected};
            if (expectedPath && !window.location.pathname.includes(expectedPath)) {{
                return {{ status: 'navigating', lang: '', rows: [] }};
            }}
            const trs = document.querySelectorAll('#gameList > table > tbody > tr');
            const lang = document.documentElement.lang || 'en-US';
            if (trs.length > 0) {{
                const rows = Array.from(trs).map((r) => {{
                    const btn = r.querySelector('button[data-href]');
                    return {{
                        html: r.outerHTML,
                        dataHref: btn ? (btn.getAttribute('data-href') || '') : '',
                    }};
                }});
                return {{ status: 'rows', lang: lang, rows: rows }};
            }}
            if (document.readyState === 'complete' && document.querySelector('#gameList')) {{
                return {{ status: 'empty', lang: lang, rows: [] }};
            }}
            return {{ status: 'loading', lang: lang, rows: [] }};
        }})()"#,
        expected = expected_js
    );

    loop {
        if let Ok(res) = tab.evaluate_with_timeout(&js, Duration::from_millis(500)).await {
            let status = res
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("loading")
                .to_string();
            if status == "rows" || status == "empty" {
                let lang = res
                    .get("lang")
                    .and_then(Value::as_str)
                    .unwrap_or("en-US")
                    .to_string();
                let rows = res
                    .get("rows")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|item| GameRowMeta {
                                html: item
                                    .get("html")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                data_href: item
                                    .get("dataHref")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                return GameListSnapshot { status, lang, rows };
            }
        }
        if Instant::now() >= deadline {
            return GameListSnapshot {
                status: "timeout".to_string(),
                lang: String::new(),
                rows: Vec::new(),
            };
        }
        if asyncio_sleep_with_pause_check(Duration::from_millis(
            CONST_TIXCRAFT_FAST_POLL_INTERVAL_MS,
        ))
        .await
        {
            return GameListSnapshot {
                status: "paused".to_string(),
                lang: String::new(),
                rows: Vec::new(),
            };
        }
    }
}

/// Stage 3: Redirect from `/activity/detail/{game_name}` to `/activity/game/{game_name}`
/// once the buy link exists, prefetching `#gameList` for immediate Stage 4 chaining.
pub async fn nodriver_tixcraft_redirect(tab: &CdpTab, url: &str, state: &mut TixcraftState) -> bool {
    let url_split: Vec<&str> = url.split('/').collect();
    if url_split.len() < 6 {
        return false;
    }
    let game_name = url_split[5]
        .split('#')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    if game_name.is_empty() {
        return false;
    }
    let detail_needle = format!("/activity/detail/{}", game_name);
    if !url.contains(&detail_needle) {
        return false;
    }

    let selector = format!("a[href*=\"/activity/game/{}\"]", game_name);
    let selector_js = serde_json::to_string(&selector).unwrap_or_else(|_| "\"\"".to_string());
    let js = format!("document.querySelector({}) !== null", selector_js);
    let has_buy_link = tab
        .evaluate_with_timeout(&js, Duration::from_millis(500))
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !has_buy_link {
        return false;
    }

    let entry_url = url
        .replace("/activity/detail/", "/activity/game/")
        .split('#')
        .next()
        .unwrap_or("")
        .to_string();
    util::log_line(&format!("redirect to new url: {}", entry_url));
    if tixcraft_fast_navigate(tab, &entry_url).await {
        let game_res =
            tixcraft_wait_and_read_game_list(tab, Duration::from_millis(2500), "/activity/game/")
                .await;
        if game_res.status == "rows" || game_res.status == "empty" {
            state.prefetched_game_list = Some(PrefetchedGameList {
                url: entry_url,
                result: game_res,
                ts: Instant::now(),
            });
        }
        return true;
    }
    false
}

/// Stage 4: Date/show selection on `/activity/game/{game_name}`.
pub async fn nodriver_tixcraft_date_auto_select(
    tab: &CdpTab,
    url: &str,
    config: &Value,
    state: &mut TixcraftState,
) -> bool {
    let debug = util::create_debug_logger(Some(config));

    let cooldown_until = state
        .shared_alerts
        .lock()
        .map(|g| g.sold_out_cooldown_until)
        .unwrap_or(0.0);
    let now = now_epoch_f64();
    if cooldown_until > now {
        let remaining = cooldown_until - now;
        debug.log(&format!(
            "[DATE SELECT] Sold out cooldown active, waiting {:.1}s...",
            remaining
        ));
        if asyncio_sleep_with_pause_check(Duration::from_secs_f64(remaining)).await {
            return false;
        }
        if let Ok(mut g) = state.shared_alerts.lock() {
            g.sold_out_cooldown_until = 0.0;
        }
    }

    if !config
        .get("date_auto_select")
        .and_then(|d| d.get("enable"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        debug.log("[DATE SELECT] Main switch is disabled, skipping date selection");
        return false;
    }

    if state.date_nav_until > now_epoch_f64() && state.date_nav_url == url {
        debug.log("[DATE SELECT] Navigation already in flight, waiting for page change");
        return false;
    }

    let auto_select_mode = config
        .get("date_auto_select")
        .and_then(|d| d.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or(util::CONST_RANDOM);
    let date_keyword = config
        .get("date_auto_select")
        .and_then(|d| d.get("date_keyword"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let date_auto_fallback = config
        .get("date_auto_fallback")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pass_sold_out = config
        .get("tixcraft")
        .and_then(|t| t.get("pass_date_is_sold_out"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let auto_reload_coming_soon = config
        .get("tixcraft")
        .and_then(|t| t.get("auto_reload_coming_soon_page"))
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let prefetched = state.prefetched_game_list.take();
    let game_res = match prefetched {
        Some(pf) if pf.url == url && pf.ts.elapsed() < Duration::from_secs(2) => pf.result,
        _ => tixcraft_wait_and_read_game_list(tab, Duration::from_secs(2), "").await,
    };

    if !game_res.lang.is_empty() {
        state.html_lang = game_res.lang.clone();
    } else if state.html_lang.is_empty() {
        state.html_lang = tab
            .evaluate_with_timeout("document.documentElement.lang", Duration::from_millis(300))
            .await
            .ok()
            .and_then(|v| v.as_str().map(String::from))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "en-US".to_string());
    }

    let coming_soon_conds: &[&str] = match state.html_lang.as_str() {
        "zh-TW" => &["開賣", "剩餘", " 天", " 小時", " 分鐘", " 秒", "0", ":", "/", "20"],
        "ja" => &["発売開始", " 日", " 時間", " 分", " 秒", "0", ":", "/", "20"],
        _ => &[" day(s)", " hrs.", " min", " sec", " till sale starts!", "0", ":", "/"],
    };

    let mut row_href_by_index: HashMap<usize, String> = HashMap::new();
    let mut available_indices: Vec<usize> = Vec::new();
    let mut available_texts: Vec<String> = Vec::new();

    for (i, meta) in game_res.rows.iter().enumerate() {
        if !meta.data_href.is_empty() {
            row_href_by_index.insert(i, meta.data_href.clone());
        }
        let row_text = util::remove_html_tags(&meta.html);
        if row_text.is_empty() || util::reset_row_text_if_match_keyword_exclude(config, &row_text) {
            continue;
        }
        if coming_soon_conds.iter().all(|cond| row_text.contains(cond)) {
            debug.log("[DATE SELECT] Detected coming soon countdown");
            if auto_reload_coming_soon {
                break;
            } else {
                continue;
            }
        }
        let mut row_enabled = FIND_TICKET_KEYWORDS.iter().any(|k| row_text.contains(k));
        if row_enabled && pass_sold_out {
            let chars: Vec<char> = row_text.chars().collect();
            for sold in SOLD_OUT_KEYWORDS {
                let tail_len = sold.chars().count() + 5;
                let start = chars.len().saturating_sub(tail_len);
                let tail: String = chars[start..].iter().collect();
                if tail.contains(sold) {
                    row_enabled = false;
                    break;
                }
            }
        }
        if row_enabled {
            available_indices.push(i);
            available_texts.push(row_text);
        }
    }

    let ws_re = Regex::new(r"\s+").expect("valid regex");
    let mut matched_blocks: Option<Vec<usize>> = if date_keyword.is_empty() {
        debug.log(&format!(
            "[DATE KEYWORD] No keyword specified, using all {} dates",
            available_indices.len()
        ));
        Some(available_indices.clone())
    } else {
        let mut matched = Vec::new();
        let wrapped = format!("[{}]", date_keyword);
        if let Ok(Value::Array(keyword_array)) = serde_json::from_str::<Value>(&wrapped) {
            'outer: for (kw_idx, kw_item) in keyword_array.iter().enumerate() {
                for (pos, row_text) in available_texts.iter().enumerate() {
                    let norm_row = ws_re.replace_all(row_text, " ");
                    let is_match = match kw_item {
                        Value::String(s) => {
                            let norm_kw = ws_re.replace_all(s, " ");
                            norm_row.contains(norm_kw.as_ref())
                        }
                        Value::Array(parts) => parts.iter().all(|p| {
                            p.as_str()
                                .map(|s| norm_row.contains(ws_re.replace_all(s, " ").as_ref()))
                                .unwrap_or(false)
                        }),
                        _ => false,
                    };
                    if is_match {
                        matched.push(available_indices[pos]);
                        debug.log(&format!(
                            "[DATE KEYWORD] Keyword #{} matched -> row {}",
                            kw_idx + 1,
                            available_indices[pos]
                        ));
                        break 'outer;
                    }
                }
            }
        }
        Some(matched)
    };

    if matches!(&matched_blocks, Some(m) if m.is_empty())
        && !date_keyword.is_empty()
        && !available_indices.is_empty()
    {
        if date_auto_fallback {
            debug.log("[DATE FALLBACK] date_auto_fallback=true, triggering auto fallback");
            matched_blocks = Some(available_indices.clone());
        } else {
            debug.log("[DATE FALLBACK] date_auto_fallback=false, no date selected");
            matched_blocks = None;
        }
    }

    let target_row_index = matched_blocks
        .as_deref()
        .and_then(|list| util::get_target_item_from_matched_list(list, auto_select_mode))
        .copied();

    let mut is_date_clicked = false;
    if let Some(row_idx) = target_row_index {
        if let Some(data_href) = row_href_by_index.get(&row_idx) {
            debug.log(&format!("[DATE SELECT] Navigating via button[data-href]: {}", data_href));
            if tixcraft_fast_navigate(tab, data_href).await {
                state.date_nav_until = now_epoch_f64() + 1.5;
                state.date_nav_url = url.to_string();
                let next_url =
                    tixcraft_wait_url_change(tab, url, state, Duration::from_millis(1500)).await;
                if !next_url.is_empty() {
                    state.date_nav_until = 0.0;
                    state.chained_next_url = next_url;
                }
                is_date_clicked = true;
            }
        } else {
            let js = format!(
                r#"(() => {{
                    const rows = document.querySelectorAll('#gameList > table > tbody > tr');
                    const row = rows[{idx}];
                    if (!row) return false;
                    const el = row.querySelector('a[href], button');
                    if (!el) return false;
                    el.click();
                    return true;
                }})()"#,
                idx = row_idx
            );
            is_date_clicked = tab
                .evaluate(&js)
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        }
    }

    if !is_date_clicked && is_page_reload_enabled(config, &debug, "DATE SELECT") {
        let interval = util::get_reload_interval(config, 0.0);
        if interval > 0.0 {
            debug.log(&format!("[DATE SELECT] Waiting {}s before reload...", interval));
            if asyncio_sleep_with_pause_check(Duration::from_secs_f64(interval)).await {
                return false;
            }
        }
        let _ = tab.reload().await;
    }

    is_date_clicked
}

fn filter_target_areas(
    zone: &ZoneSnapshot,
    config: &Value,
    area_keyword_item: &str,
    debug: &util::DebugLogger,
) -> (bool, Option<Vec<usize>>) {
    let auto_select_mode = config
        .get("area_auto_select")
        .and_then(|a| a.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or(util::CONST_RANDOM);
    let ticket_number = config
        .get("ticket_number")
        .and_then(Value::as_u64)
        .unwrap_or(1) as usize;
    let allow_less_tickets = config
        .get("tixcraft")
        .and_then(|t| t.get("allow_less_tickets"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if zone.areas.is_empty() {
        if zone.li_count > 0 {
            debug.log(&format!(
                "[AREA KEYWORD] No clickable area: all {} listed areas are sold out",
                zone.li_count
            ));
        }
        return (true, None);
    }

    let digit_re = Regex::new(r"\d+").expect("valid regex");
    let mut matched_indices: Vec<usize> = Vec::new();

    for (idx, area) in zone.areas.iter().enumerate() {
        if area.text.is_empty()
            || util::reset_row_text_if_match_keyword_exclude(config, &area.text)
        {
            continue;
        }
        let row_text = util::format_keyword_string(&area.text);

        if !area_keyword_item.is_empty() {
            let is_match = area_keyword_item
                .split(' ')
                .filter(|kw| !kw.is_empty())
                .all(|kw| row_text.contains(&util::format_keyword_string(kw)));
            if !is_match {
                continue;
            }
        }

        if ticket_number > 1 && !allow_less_tickets && !area.font_text.is_empty() {
            if let Some(m) = digit_re.find(&area.font_text) {
                if let Ok(remaining) = m.as_str().parse::<usize>() {
                    if remaining < ticket_number {
                        continue;
                    }
                }
            }
        }

        matched_indices.push(idx);
        if auto_select_mode == util::CONST_FROM_TOP_TO_BOTTOM {
            break;
        }
    }

    if matched_indices.is_empty() {
        (true, None)
    } else {
        (false, Some(matched_indices))
    }
}

/// Stage 5: Area/price selection on `/ticket/area/...`.
pub async fn nodriver_tixcraft_area_auto_select(
    tab: &CdpTab,
    url: &str,
    config: &Value,
    state: &mut TixcraftState,
) {
    if check_and_handle_pause() {
        return;
    }
    let debug = util::create_debug_logger(Some(config));

    if !config
        .get("area_auto_select")
        .and_then(|a| a.get("enable"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        return;
    }

    if state.area_click_until > now_epoch_f64() && state.area_click_url == url {
        debug.log("[AREA SELECT] Area click navigation already in flight");
        return;
    }

    let area_keyword = config
        .get("area_auto_select")
        .and_then(|a| a.get("area_keyword"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let auto_select_mode = config
        .get("area_auto_select")
        .and_then(|a| a.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or(util::CONST_RANDOM);
    let area_auto_fallback = config
        .get("area_auto_fallback")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let zone_js = r#"
        (() => {
            const zone = document.querySelector('.zone');
            const complete = document.readyState === 'complete';
            if (!zone) {
                return { hasZone: false, complete: complete, ready: false, areas: [], liCount: 0 };
            }
            const links = Array.from(zone.querySelectorAll('a'));
            const areas = links.map((a) => {
                const id = a.id || '';
                const href = (a.getAttribute('href') || '').trim();
                let areaUrl = '';
                try {
                    if (typeof areaUrlList !== 'undefined' && areaUrlList && id && areaUrlList[id]) {
                        areaUrl = String(areaUrlList[id]);
                    }
                } catch (e) {}
                return {
                    text: (a.innerText || '').trim(),
                    fontText: (a.querySelector('font')?.textContent || '').trim(),
                    id: id,
                    href: href,
                    areaUrl: areaUrl,
                };
            });
            const hasAreaUrl = areas.some((x) => !!x.areaUrl);
            const hasDirectHref = areas.some(
                (x) => x.href && !x.href.startsWith('#') && !x.href.toLowerCase().startsWith('javascript:')
            );
            let jqReady = false;
            try {
                jqReady = (typeof jQuery !== 'undefined' && !!jQuery.isReady);
            } catch (e) {}
            const ready = hasAreaUrl || hasDirectHref || jqReady || complete;
            const liCount = links.length === 0 ? zone.querySelectorAll('li').length : 0;
            return {
                hasZone: true,
                complete: complete,
                ready: ready,
                areas: areas,
                liCount: liCount,
            };
        })()
    "#;

    let deadline = Instant::now() + Duration::from_millis(1500);
    let zone_snapshot = loop {
        if let Ok(snap) = tab
            .evaluate_with_timeout(zone_js, Duration::from_millis(500))
            .await
        {
            let has_zone = snap.get("hasZone").and_then(Value::as_bool).unwrap_or(false);
            let complete = snap
                .get("complete")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let ready = snap.get("ready").and_then(Value::as_bool).unwrap_or(false);
            if has_zone {
                let areas: Vec<AreaMeta> = snap
                    .get("areas")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|a| AreaMeta {
                                text: a
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                font_text: a
                                    .get("fontText")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                href: a
                                    .get("href")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                area_url: a
                                    .get("areaUrl")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if (!areas.is_empty() && ready) || complete {
                    break Some(ZoneSnapshot {
                        has_zone: true,
                        areas,
                        li_count: snap.get("liCount").and_then(Value::as_u64).unwrap_or(0) as usize,
                    });
                }
            } else if complete {
                return;
            }
        }
        if Instant::now() >= deadline {
            return;
        }
        if asyncio_sleep_with_pause_check(Duration::from_millis(
            CONST_TIXCRAFT_FAST_POLL_INTERVAL_MS,
        ))
        .await
        {
            return;
        }
    };

    let Some(zone) = zone_snapshot.filter(|z| z.has_zone) else {
        return;
    };

    let mut is_need_refresh = false;
    let mut matched_blocks: Option<Vec<usize>> = None;

    if !area_keyword.is_empty() {
        let mut seen = HashSet::new();
        let keywords: Vec<String> = util::parse_keyword_string_to_array(area_keyword)
            .into_iter()
            .filter(|kw| seen.insert(kw.clone()))
            .collect();
        for kw in &keywords {
            let (refresh, matched) = filter_target_areas(&zone, config, kw, &debug);
            is_need_refresh = refresh;
            matched_blocks = matched;
            if !is_need_refresh {
                break;
            }
        }
        if is_need_refresh && matched_blocks.is_none() && area_auto_fallback {
            let (refresh, matched) = filter_target_areas(&zone, config, "", &debug);
            is_need_refresh = refresh;
            matched_blocks = matched;
        }
    } else {
        let (refresh, matched) = filter_target_areas(&zone, config, "", &debug);
        is_need_refresh = refresh;
        matched_blocks = matched;
    }

    let target_idx = matched_blocks
        .as_deref()
        .and_then(|m| util::get_target_item_from_matched_list(m, auto_select_mode))
        .copied();

    if let Some(idx) = target_idx {
        let area = &zone.areas[idx];
        debug.log(&format!("[AREA SELECT] Selected area: {}", area.text));

        let direct_url = if !area.area_url.is_empty() {
            area.area_url.clone()
        } else if !area.href.is_empty()
            && !area.href.starts_with('#')
            && !area.href.to_lowercase().starts_with("javascript:")
        {
            area.href.clone()
        } else {
            String::new()
        };

        let mut clicked = false;
        if !direct_url.is_empty() {
            debug.log(&format!(
                "[AREA SELECT] Navigating directly to area URL: {}",
                direct_url
            ));
            clicked = tixcraft_fast_navigate(tab, &direct_url).await;
        }
        if !clicked {
            let js = format!(
                r#"(() => {{
                    const links = document.querySelectorAll('.zone a');
                    const target = links[{idx}];
                    if (!target) return false;
                    target.click();
                    return true;
                }})()"#,
                idx = idx
            );
            clicked = tab
                .evaluate(&js)
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        }

        if clicked {
            state.area_click_until = now_epoch_f64() + 1.0;
            state.area_click_url = url.to_string();
            let next_url =
                tixcraft_wait_url_change(tab, url, state, Duration::from_millis(1500)).await;
            state.area_click_until = 0.0;
            if !next_url.is_empty() {
                state.chained_next_url = next_url;
            }
        }
    } else {
        is_need_refresh = true;
    }

    if is_need_refresh && is_page_reload_enabled(config, &debug, "AREA SELECT") {
        let interval = util::get_reload_interval(config, 0.0);
        if interval > 0.0 {
            if asyncio_sleep_with_pause_check(Duration::from_secs_f64(interval)).await {
                return;
            }
        }
        let _ = tab.reload().await;
    }
}

#[derive(Clone)]
struct TicketChoice {
    id: Option<String>,
    index: usize,
    name_html: String,
}

async fn assign_ticket_number_select(
    tab: &CdpTab,
    config: &Value,
    debug: &util::DebugLogger,
) -> Option<(bool, TicketChoice)> {
    if check_and_handle_pause() {
        return None;
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut selects_meta: Vec<Value> = Vec::new();
    loop {
        if let Ok(Value::Array(arr)) = tab
            .evaluate_with_timeout(CONST_TIXCRAFT_TICKET_SELECTS_JS, Duration::from_millis(500))
            .await
        {
            if !arr.is_empty() {
                selects_meta = arr;
                break;
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        if asyncio_sleep_with_pause_check(Duration::from_millis(
            CONST_TIXCRAFT_FAST_POLL_INTERVAL_MS,
        ))
        .await
        {
            return None;
        }
    }

    if selects_meta.is_empty() {
        return None;
    }

    #[derive(Clone)]
    struct TicketType {
        choice: TicketChoice,
        name: String,
        value: String,
    }

    let mut valid_types: Vec<TicketType> = Vec::new();
    for item in &selects_meta {
        if item
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let has_valid_opt = item
            .get("options")
            .and_then(Value::as_array)
            .map(|opts| {
                opts.iter().any(|opt| {
                    let val = opt.get("value").and_then(Value::as_str).unwrap_or("");
                    let txt = opt.get("text").and_then(Value::as_str).unwrap_or("");
                    let dis = opt.get("disabled").and_then(Value::as_bool).unwrap_or(false);
                    val != "0"
                        && !dis
                        && !SOLD_OUT_KEYWORDS.contains(&val)
                        && !SOLD_OUT_KEYWORDS.contains(&txt)
                })
            })
            .unwrap_or(false);
        if !has_valid_opt {
            continue;
        }
        let name_html = item.get("nameHtml").and_then(Value::as_str).unwrap_or("");
        let name = if name_html.is_empty() {
            String::new()
        } else {
            util::remove_html_tags(name_html)
        };
        if !name.is_empty() && util::reset_row_text_if_match_keyword_exclude(config, &name) {
            continue;
        }
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let value = item
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("0")
            .to_string();
        let choice = TicketChoice {
            id,
            index: item.get("index")?.as_u64()? as usize,
            name_html: name_html.to_owned(),
        };
        valid_types.push(TicketType { choice, name, value });
    }

    if valid_types.is_empty() {
        debug.log("[TICKET SELECT] Warning: All ticket types are sold out or disabled");
        return None;
    }

    let area_keyword = config
        .get("area_auto_select")
        .and_then(|a| a.get("area_keyword"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let area_auto_fallback = config
        .get("area_auto_fallback")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let auto_select_mode = config
        .get("area_auto_select")
        .and_then(|a| a.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or(util::CONST_RANDOM);
    let area_keywords = util::parse_keyword_string_to_array(area_keyword);

    let mut matched: Option<TicketType> = None;
    if !area_keywords.is_empty() {
        'kw: for kw_group in &area_keywords {
            let parts: Vec<String> = kw_group
                .split(' ')
                .filter(|s| !s.is_empty())
                .map(util::format_keyword_string)
                .collect();
            for tt in &valid_types {
                let row = util::format_keyword_string(&tt.name);
                if !parts.is_empty() && parts.iter().all(|p| row.contains(p.as_str())) {
                    matched = Some(tt.clone());
                    break 'kw;
                }
            }
        }
    }

    if matched.is_none() && valid_types.len() == 1 {
        matched = Some(valid_types[0].clone());
    }

    if matched.is_none() {
        if !area_keywords.is_empty() && !area_auto_fallback {
            return None;
        }
        matched = util::get_target_item_from_matched_list(&valid_types, auto_select_mode).cloned();
    }

    let chosen = matched?;

    let target_num = config
        .get("ticket_number")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let allow_less = config
        .get("tixcraft")
        .and_then(|t| t.get("allow_less_tickets"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let already_set = chosen
        .value
        .parse::<u64>()
        .ok()
        .map(|cur| cur == target_num || (allow_less && cur > 0 && cur < target_num))
        .unwrap_or(false);

    Some((already_set, chosen.choice))
}

async fn fill_agree_and_probe_captcha(
    tab: &CdpTab,
    choice: Option<&TicketChoice>,
    ticket_number: u64,
    allow_less_tickets: bool,
    need_fill: bool,
    capture_image: bool,
) -> Option<AtomicTicketProbe> {
    let select_id_js = serde_json::to_string(choice.and_then(|c| c.id.as_deref()).unwrap_or("")).ok()?;
    let select_index = choice.map(|c| c.index).unwrap_or(0);
    let name_html = serde_json::to_string(choice.map(|c| c.name_html.as_str()).unwrap_or("")).ok()?;
    let ticket_num_js = serde_json::to_string(&ticket_number.to_string()).ok()?;
    let img_id_js = serde_json::to_string(CONST_TIXCRAFT_CAPTCHA_IMAGE_ID).ok()?;
    let input_sel_js = serde_json::to_string(CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR).ok()?;

    let js = format!(
        r#"(() => {{
            const needFill = {need_fill};
            const selectId = {select_id};
            const targetStr = {ticket_num};
            const targetNum = parseInt(targetStr, 10);
            const allowLess = {allow_less};
            const soldOutKeywords = ["選購一空", "已售完", "Sold out", "No tickets available", "空席なし", "完売した"];

            let ticketFilled = !needFill;
            if (needFill) {{
                let selects = document.querySelectorAll('.mobile-select');
                if (!selects.length) selects = document.querySelectorAll('select[id*="TicketForm_ticketPrice_"]');
                const select = selects[{select_index}];
                const row = select?.closest('tr');
                const name = row?.querySelector('h4') || row?.querySelector('td.fcBlue');
                if (!select || select.disabled || (selectId && select.id !== selectId) ||
                    (name?.outerHTML || '') !== {name_html}) return null;
                if (select) {{
                    const targetOpt = Array.from(select.options).find((opt) => (
                        opt.value === targetStr &&
                        !opt.disabled &&
                        !soldOutKeywords.includes(opt.value)
                    ));
                    if (targetOpt) {{
                        select.value = targetStr;
                        select.selectedIndex = targetOpt.index;
                        select.dispatchEvent(new Event('change', {{ bubbles: true }}));
                        ticketFilled = true;
                    }} else if (allowLess) {{
                        const validOpts = Array.from(select.options).filter((opt) => {{
                            const v = parseInt(opt.value, 10);
                            return !opt.disabled && !soldOutKeywords.includes(opt.value) && !isNaN(v) && v > 0 && v < targetNum;
                        }});
                        if (validOpts.length > 0) {{
                            const maxOpt = validOpts.reduce((best, opt) => (
                                parseInt(opt.value, 10) > parseInt(best.value, 10) ? opt : best
                            ));
                            select.value = maxOpt.value;
                            select.selectedIndex = maxOpt.index;
                            select.dispatchEvent(new Event('change', {{ bubbles: true }}));
                            ticketFilled = true;
                        }}
                    }}
                }}
            }}

            let agreeOk = false;
            let agreeReason = 'not found';
            const checkbox = document.querySelector('#TicketForm_agree');
            if (checkbox) {{
                if (checkbox.checked) {{
                    agreeOk = true;
                    agreeReason = 'already checked';
                }} else {{
                    checkbox.click();
                    if (checkbox.checked) {{
                        agreeOk = true;
                        agreeReason = 'click';
                    }} else {{
                        checkbox.checked = true;
                        checkbox.dispatchEvent(new Event('change', {{ bubbles: true }}));
                        agreeOk = !!checkbox.checked;
                        agreeReason = agreeOk ? 'forced' : 'refused';
                    }}
                }}
            }}

            const verifyInput = document.querySelector({input_sel});
            const img = document.getElementById({img_id});
            const hasCaptcha = !!(verifyInput || img);
            let yiiHash = 0;
            try {{
                if (typeof jQuery !== 'undefined') {{
                    const d = jQuery('body').data('yiiCaptcha/ticket/captcha');
                    if (d && d[0]) yiiHash = Number(d[0]) || 0;
                }}
            }} catch (e) {{}}
            let captchaStatus = 'no_img';
            let captchaDataUrl = '';
            const src = img?.getAttribute('src') || '';
            if (!{capture_image} || verifyInput && (verifyInput.value || verifyInput.readOnly || verifyInput.disabled ||
                verifyInput.offsetParent === null || verifyInput.__ticketsFilledSrc === src)) {{
                captchaStatus = 'skip';
            }} else if (img && verifyInput) {{
                if (!src || src.indexOf('data:image/gif') === 0 || !img.complete || img.naturalWidth <= 1 || img.naturalHeight <= 1) {{
                    captchaStatus = 'loading';
                }} else {{
                    try {{
                        const canvas = document.createElement('canvas');
                        canvas.width = img.naturalWidth;
                        canvas.height = img.naturalHeight;
                        const ctx = canvas.getContext('2d');
                        ctx.drawImage(img, 0, 0);
                        captchaDataUrl = canvas.toDataURL('image/png');
                        captchaStatus = 'ok';
                    }} catch (e) {{
                        captchaStatus = 'tainted';
                    }}
                }}
            }}

            return {{
                ticketFilled: ticketFilled,
                agreeOk: agreeOk,
                agreeReason: agreeReason,
                hasCaptcha: hasCaptcha,
                inputExists: !!verifyInput,
                yiiHash: yiiHash,
                captchaSrc: src,
                captchaStatus: captchaStatus,
                captchaDataUrl: captchaDataUrl
            }};
        }})()"#,
        need_fill = need_fill,
        select_id = select_id_js,
        ticket_num = ticket_num_js,
        allow_less = allow_less_tickets,
        input_sel = input_sel_js,
        img_id = img_id_js
    );

    let res = tab.evaluate(&js).await.ok()?;
    Some(AtomicTicketProbe {
        ticket_filled: res
            .get("ticketFilled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        agree_ok: res.get("agreeOk").and_then(Value::as_bool).unwrap_or(false),
        agree_reason: res
            .get("agreeReason")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        has_captcha: res
            .get("hasCaptcha")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        input_exists: res
            .get("inputExists")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        yii_hash: value_to_u64(res.get("yiiHash")),
        captcha_status: res
            .get("captchaStatus")
            .and_then(Value::as_str)
            .unwrap_or("no_img")
            .to_string(),
        captcha_src: res["captchaSrc"].as_str().unwrap_or_default().to_owned(),
        captcha_data_url: res
            .get("captchaDataUrl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

fn value_to_u64(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| if f > 0.0 { f as u64 } else { 0 }))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

#[derive(Debug, Clone)]
struct CaptchaCanvasCapture {
    data_url: String,
    src: String,
    yii_hash: Option<u64>,
}

async fn tixcraft_probe_captcha_canvas(tab: &CdpTab) -> Value {
    let img_id_js = serde_json::to_string(CONST_TIXCRAFT_CAPTCHA_IMAGE_ID)
        .unwrap_or_else(|_| "\"\"".to_string());
    let js = r#"(() => {
        const img = document.getElementById(__IMG_ID__);
        if (!img) return { status: 'no_img' };
        const src = img.getAttribute('src') || '';
        if (!src || src.indexOf('data:image/gif') === 0) {
            return { status: 'loading', src: src };
        }
        if (!img.complete || img.naturalWidth <= 1 || img.naturalHeight <= 1) {
            return { status: 'loading', src: src };
        }
        try {
            const canvas = document.createElement('canvas');
            canvas.width = img.naturalWidth;
            canvas.height = img.naturalHeight;
            const ctx = canvas.getContext('2d');
            ctx.drawImage(img, 0, 0);
            let yiiHash = 0;
            try {
                if (typeof jQuery !== 'undefined') {
                    const d = jQuery('body').data('yiiCaptcha/ticket/captcha');
                    if (d && d[0]) yiiHash = Number(d[0]) || 0;
                }
            } catch (e) {}
            return { status: 'ok', dataUrl: canvas.toDataURL('image/png'), src: src, yiiHash: yiiHash };
        } catch (e) {
            return { status: 'tainted', error: String(e) };
        }
    })()"#
        .replace("__IMG_ID__", &img_id_js);
    tab.evaluate_with_timeout(&js, Duration::from_millis(1000))
        .await
        .unwrap_or_else(|_| json!({ "status": "no_img" }))
}

async fn tixcraft_read_captcha_canvas(
    tab: &CdpTab,
    config: &Value,
    timeout: Duration,
    prev_src: &str,
) -> Option<CaptchaCanvasCapture> {
    let debug = util::create_debug_logger(Some(config));
    let deadline = Instant::now() + timeout;
    let img_id_js = serde_json::to_string(CONST_TIXCRAFT_CAPTCHA_IMAGE_ID).ok()?;
    let prev_src_js = serde_json::to_string(prev_src).ok()?;

    loop {
        if check_and_handle_pause() {
            return None;
        }
        let now = Instant::now();
        if now >= deadline {
            debug.log("[TIXCRAFT OCR] Timed out waiting for captcha image to load");
            return None;
        }
        let remaining = deadline.saturating_duration_since(now);
        let slice = remaining.min(Duration::from_millis(500));
        let slice_ms = (slice.as_millis() as u64).max(50);
        let js = r#"(() => new Promise((resolve) => {
            const imgId = __IMG_ID__;
            const prevSrc = __PREV_SRC__;
            const sliceMs = __SLICE_MS__;
            const readHash = () => {
                try {
                    if (typeof jQuery !== 'undefined') {
                        const d = jQuery('body').data('yiiCaptcha/ticket/captcha');
                        if (d && d[0]) return Number(d[0]) || 0;
                    }
                } catch (e) {}
                return 0;
            };
            const tryCapture = () => {
                const img = document.getElementById(imgId);
                if (!img) return { status: 'no_img' };
                const src = img.getAttribute('src') || '';
                if (!src || src.indexOf('data:image/gif') === 0) return null;
                if (prevSrc && src === prevSrc) return null;
                if (!img.complete || img.naturalWidth <= 1 || img.naturalHeight <= 1) return null;
                try {
                    const canvas = document.createElement('canvas');
                    canvas.width = img.naturalWidth;
                    canvas.height = img.naturalHeight;
                    const ctx = canvas.getContext('2d');
                    ctx.drawImage(img, 0, 0);
                    return { status: 'ok', dataUrl: canvas.toDataURL('image/png'), src: src, yiiHash: readHash() };
                } catch (e) {
                    return { status: 'tainted', error: String(e) };
                }
            };
            const immediate = tryCapture();
            if (immediate) {
                resolve(immediate);
                return;
            }
            const img = document.getElementById(imgId);
            if (!img) {
                resolve({ status: 'no_img' });
                return;
            }
            let done = false;
            let obs = null;
            let timer = null;
            const finish = (val) => {
                if (done) return;
                done = true;
                img.removeEventListener('load', onReady);
                if (obs) {
                    try { obs.disconnect(); } catch (e) {}
                }
                if (timer) clearTimeout(timer);
                resolve(val);
            };
            const onReady = () => {
                const r = tryCapture();
                if (r) finish(r);
            };
            img.addEventListener('load', onReady);
            try {
                obs = new MutationObserver(onReady);
                obs.observe(img, { attributes: true, attributeFilter: ['src'] });
            } catch (e) {}
            timer = setTimeout(() => finish({ status: 'loading' }), sliceMs);
        }))()"#
            .replace("__IMG_ID__", &img_id_js)
            .replace("__PREV_SRC__", &prev_src_js)
            .replace("__SLICE_MS__", &slice_ms.to_string());

        let res = match tab
            .evaluate_with_timeout(&js, slice + Duration::from_millis(500))
            .await
        {
            Ok(v) => v,
            Err(_) => tixcraft_probe_captcha_canvas(tab).await,
        };

        let status = res
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if status == "ok" {
            let src = res.get("src").and_then(Value::as_str).unwrap_or("");
            if prev_src.is_empty() || src != prev_src {
                let data_url = res.get("dataUrl").and_then(Value::as_str).unwrap_or("");
                let yii_hash = res
                    .get("yiiHash")
                    .map(|v| value_to_u64(Some(v)));
                if data_url.starts_with("data:image/png;base64,") {
                    return Some(CaptchaCanvasCapture {
                        data_url: data_url.to_owned(),
                        src: src.to_owned(),
                        yii_hash,
                    });
                }
                return None;
            }
        } else if status == "no_img" || status == "tainted" {
            return None;
        }

        if Instant::now() >= deadline {
            debug.log("[TIXCRAFT OCR] Timed out waiting for captcha image to load");
            return None;
        }
    }
}

async fn tixcraft_get_yii_captcha_hash(tab: &CdpTab) -> u64 {
    let js = r#"(() => {
        if (typeof jQuery === "undefined") return 0;
        const data = jQuery("body").data("yiiCaptcha/ticket/captcha");
        return (data && data[0]) ? data[0] : 0;
    })()"#;
    tab.evaluate_with_timeout(js, Duration::from_millis(1000))
        .await
        .ok()
        .map(|v| value_to_u64(Some(&v)))
        .unwrap_or(0)
}

async fn tixcraft_reload_captcha(tab: &CdpTab, config: &Value, debug: &util::DebugLogger) -> bool {
    let img_id_js = serde_json::to_string(CONST_TIXCRAFT_CAPTCHA_IMAGE_ID)
        .unwrap_or_else(|_| "\"\"".to_string());
    let js = r##"(() => {
        if (typeof jQuery === "undefined") return { ok: false, prevSrc: "" };
        const $img = jQuery("#" + __IMG_ID__);
        if (!$img.length || typeof $img.yiiCaptcha !== "function") {
            return { ok: false, prevSrc: "" };
        }
        const prevSrc = $img.attr("src") || "";
        $img.yiiCaptcha("refresh");
        return { ok: true, prevSrc: prevSrc };
    })()"##
        .replace("__IMG_ID__", &img_id_js);
    let res = match tab.evaluate_with_timeout(&js, Duration::from_secs(2)).await {
        Ok(v) => v,
        Err(exc) => {
            debug.log(&format!("[TIXCRAFT OCR] reload_captcha failed: {}", exc));
            return false;
        }
    };
    if res.get("ok").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let prev_src = res
        .get("prevSrc")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let _ = tixcraft_read_captcha_canvas(
        tab,
        config,
        CONST_TIXCRAFT_OCR_RELOAD_WAIT,
        &prev_src,
    )
    .await;
    true
}

async fn tixcraft_has_captcha(tab: &CdpTab) -> bool {
    let js = r#"(function() {
        return !!(document.querySelector('#TicketForm_verifyCode') ||
                  document.querySelector('#TicketForm_verifyCode-image'));
    })()"#;
    match tab
        .evaluate_with_timeout(js, Duration::from_millis(1000))
        .await
    {
        Ok(Value::Bool(v)) => v,
        Ok(_) => true,
        Err(_) => true,
    }
}

async fn tixcraft_captcha_input_exists(tab: &CdpTab) -> bool {
    let input_sel_js = serde_json::to_string(CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR)
        .unwrap_or_else(|_| "\"\"".to_string());
    let js = format!(
        "document.querySelector({}) !== null",
        input_sel_js
    );
    tab.evaluate_with_timeout(&js, Duration::from_millis(1000))
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

async fn dispatch_enter_key(tab: &CdpTab) -> anyhow::Result<()> {
    for event_type in ["keyDown", "keyUp"] {
        tab.send(
            "Input.dispatchKeyEvent",
            json!({
                "type": event_type,
                "code": "Enter",
                "key": "Enter",
                "text": "\r",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13,
            }),
            Duration::from_secs(2),
        )
        .await?;
    }
    Ok(())
}

fn set_captcha_submit_guard(state: &TixcraftState, url: &str) {
    if let Ok(mut g) = state.shared_alerts.lock() {
        g.captcha_submit_until = now_epoch_f64() + CONST_TIXCRAFT_CAPTCHA_SUBMIT_GUARD_SEC;
        g.captcha_submit_url = url.to_string();
    }
}

/// Stage 7/9/10: fill the captcha input via native setter and submit with Enter
/// when `auto_submit` is set, or select + toast the answer for manual Enter.
async fn nodriver_tixcraft_keyin_captcha_code(
    tab: &CdpTab,
    url: &str,
    answer: &str,
    image_src: &str,
    auto_submit: bool,
    config: &Value,
    state: &mut TixcraftState,
    debug: &util::DebugLogger,
) -> bool {
    if answer.is_empty() || check_and_handle_pause() {
        return false;
    }
    let ticket_number = config
        .get("ticket_number")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => "2".to_string(),
        })
        .unwrap_or_else(|| "2".to_string());
    let allow_less = config
        .get("tixcraft")
        .and_then(|t| t.get("allow_less_tickets"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let answer_js = serde_json::to_string(answer).unwrap_or_else(|_| "\"\"".to_string());
    let input_sel_js = serde_json::to_string(CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR)
        .unwrap_or_else(|_| "\"\"".to_string());
    let ticket_num_js = serde_json::to_string(&ticket_number)
        .unwrap_or_else(|_| "\"2\"".to_string());

    let form_js = r#"(() => {
        __NATIVE_SETTER__
        const answer = __ANSWER__;
        const verify = document.querySelector(__INPUT_SEL__);
        const image = document.getElementById('TicketForm_verifyCode-image');
        const src = __IMAGE_SRC__;
        if (!verify || verify.disabled || verify.readOnly || verify.offsetParent === null ||
            verify.value || !image?.complete || !src || image.getAttribute('src') !== src ||
            verify.__ticketsFilledSrc === src || !setNativeInputValue(verify, answer) ||
            !verify.isConnected || !image.isConnected || image.getAttribute('src') !== src) {
            return { visible: false, ready: false };
        }
        verify.__ticketsFilledSrc = src;
        if (!__AUTO_SUBMIT__) {
            verify.select();
            const toast = document.querySelector('p.remark-word');
            if (toast) toast.textContent = '請確認驗證碼，正確後按 Enter 送出。';
            return { visible: true, ready: false };
        }

        const isTicketmaster = window.location.href.includes('ticketmaster');
        const targetStr = __TICKET_NUM__;
        const target = parseInt(targetStr, 10);
        const allowLess = __ALLOW_LESS__;
        const selects = Array.from(document.querySelectorAll(
            '.mobile-select, select[id*="TicketForm_ticketPrice_"]'
        )).filter((s) => s && !s.disabled);

        const findMatched = () => selects.find((s) => {
            if (s.value === '0' || s.value === '') return false;
            const current = parseInt(s.value, 10);
            if (isNaN(current) || isNaN(target)) return false;
            return allowLess ? (current > 0 && current <= target) : (current === target);
        });

        let matched = isTicketmaster ? true : findMatched();
        if (!matched && !isTicketmaster) {
            for (const s of selects) {
                let opt = Array.from(s.options).find(
                    (o) => o.value === targetStr && !o.disabled
                );
                if (!opt && allowLess) {
                    const cands = Array.from(s.options).filter((o) => {
                        const v = parseInt(o.value, 10);
                        return !o.disabled && !isNaN(v) && v > 0 && v <= target;
                    });
                    opt = cands.sort((a, b) => parseInt(b.value, 10) - parseInt(a.value, 10))[0];
                }
                if (opt) {
                    s.value = opt.value;
                    s.dispatchEvent(new Event('change', { bubbles: true }));
                    break;
                }
            }
            matched = findMatched();
        }

        const agree = document.querySelector('#TicketForm_agree');
        if (agree && !agree.checked) {
            agree.click();
            if (!agree.checked) {
                agree.checked = true;
                agree.dispatchEvent(new Event('change', { bubbles: true }));
            }
        }

        const ticketOk = isTicketmaster ? true : !!matched;
        const verifyOk = !!(verify && verify.value === answer);
        const agreeOk = !!(agree && agree.checked);
        const ready = ticketOk && verifyOk && agreeOk;
        if (ready && document.activeElement !== verify) {
            verify.focus();
        }
        return {
            visible: true,
            ticket: ticketOk,
            ticket_select: (!isTicketmaster && matched) ? (matched.id || matched.name || matched.className || '') : '',
            verify: verifyOk,
            agree: agreeOk,
            ready: ready,
        };
    })()"#
        .replace("__NATIVE_SETTER__", CONST_NATIVE_INPUT_SETTER_JS)
        .replace("__AUTO_SUBMIT__", if auto_submit { "true" } else { "false" })
        .replace("__ANSWER__", &answer_js)
        .replace("__INPUT_SEL__", &input_sel_js)
        .replace("__TICKET_NUM__", &ticket_num_js)
        .replace("__ALLOW_LESS__", if allow_less { "true" } else { "false" })
        .replace("__IMAGE_SRC__", &json!(image_src).to_string());

    let form_ready = match tab.evaluate_with_timeout(&form_js, Duration::from_secs(2)).await {
        Ok(v) => v,
        Err(exc) => {
            debug.log(&format!("[TIXCRAFT CAPTCHA] Failed to input captcha: {}", exc));
            return false;
        }
    };
    if !auto_submit || check_and_handle_pause() || form_ready.get("visible").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    if form_ready.get("ready").and_then(Value::as_bool) == Some(true) {
        match dispatch_enter_key(tab).await {
            Ok(()) => {
                set_captcha_submit_guard(state, url);
                return true;
            }
            Err(exc) => {
                debug.log(&format!(
                    "[TIXCRAFT CAPTCHA] Failed to press Enter: {}",
                    exc
                ));
            }
        }
    } else {
        debug.log(&format!(
            "[TIXCRAFT CAPTCHA] Form not ready - Ticket:{} Select:{} Captcha:{} Agreement:{}",
            form_ready.get("ticket").and_then(Value::as_bool).unwrap_or(false),
            form_ready.get("ticket_select").and_then(Value::as_str).unwrap_or(""),
            form_ready.get("verify").and_then(Value::as_bool).unwrap_or(false),
            form_ready.get("agree").and_then(Value::as_bool).unwrap_or(false),
        ));
    }
    false
}

/// Core OCR pass mirroring `nodriver_tixcraft_auto_ocr`.
/// Returns `(is_need_redo_ocr, previous_answer, is_form_submitted)`.
#[allow(clippy::too_many_arguments)]
async fn nodriver_tixcraft_auto_ocr(
    tab: &CdpTab,
    url: &str,
    config: &Value,
    state: &mut TixcraftState,
    away_from_keyboard_enable: bool,
    previous_answer: Option<String>,
    prefetched_captcha: Option<&AtomicTicketProbe>,
    debug: &util::DebugLogger,
) -> (bool, Option<String>, bool) {
    if let Some(probe) = prefetched_captcha {
        if !probe.input_exists || probe.captcha_status == "skip" {
            return (false, previous_answer, false);
        }
    } else if !tixcraft_captcha_input_exists(tab).await {
        return (false, previous_answer, false);
    }

    let capture;
    let (data_url, image_src, cached_hash) = match prefetched_captcha {
        Some(p) if p.captcha_status == "ok" => {
            (p.captcha_data_url.as_str(), p.captcha_src.as_str(), Some(p.yii_hash))
        }
        _ => {
            capture = tixcraft_read_captcha_canvas(tab, config, CONST_TIXCRAFT_OCR_CANVAS_WAIT, "").await;
            match &capture {
                Some(c) => (c.data_url.as_str(), c.src.as_str(), c.yii_hash),
                None => ("", "", None),
            }
        }
    };
    let ocr_started = Instant::now();
    let ocr_answer = if let Some(b64) = data_url.strip_prefix("data:image/png;base64,") {
        let result = state.ocr.recognize(config, "tixcraft", b64, false).await;
        match result {
            Ok(text) => Some(text),
            Err(exc) => {
                debug.log(&format!(
                    "[TIXCRAFT OCR] OCR worker unavailable: {}; falling back to manual entry",
                    exc
                ));
                state.ocr_manual_fallback_url = url.to_string();
                focus_captcha_for_manual_entry(tab, url, state).await;
                return (false, previous_answer, false);
            }
        }
    } else {
        None
    };
    debug.log(&format!(
        "[TIXCRAFT OCR] Processing time: {:.3}",
        ocr_started.elapsed().as_secs_f64()
    ));

    let Some(raw_answer) = ocr_answer else {
        if away_from_keyboard_enable {
            let _ = asyncio_sleep_with_pause_check(Duration::from_millis(50)).await;
            return (true, previous_answer, false);
        }
        focus_captcha_for_manual_entry(tab, url, state).await;
        return (false, previous_answer, false);
    };

    let ocr_answer_trimmed = raw_answer.trim().to_string();
    let char_count = ocr_answer_trimmed.chars().count();
    let is_alnum = !ocr_answer_trimmed.is_empty()
        && ocr_answer_trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric());

    if char_count == 4 && is_alnum {
        let mut answer = ocr_answer_trimmed;
        if away_from_keyboard_enable {
            let hash1 = if let Some(h) = cached_hash {
                h
            } else {
                tixcraft_get_yii_captcha_hash(tab).await
            };
            if hash1 > 0 {
                if !util::yii_captcha_verify(&answer, hash1) {
                    let candidates = util::yii_captcha_edit1(&answer, hash1);
                    if let Some(first) = candidates.into_iter().next() {
                        debug.log("[TIXCRAFT OCR] Applied correction");
                        answer = first;
                    } else {
                        debug.log("[TIXCRAFT OCR] Hash mismatch, no edit1 solution, reloading");
                        tixcraft_reload_captcha(tab, config, debug).await;
                        return (true, previous_answer, false);
                    }
                } else {
                    debug.log("[TIXCRAFT OCR] Hash verified");
                }
            }
        }
        let submitted = nodriver_tixcraft_keyin_captcha_code(
            tab,
            url,
            &answer,
            image_src,
            away_from_keyboard_enable,
            config,
            state,
            debug,
        )
        .await;
        return (false, previous_answer, submitted);
    }

    if !away_from_keyboard_enable {
        state.ocr_manual_fallback_url = url.to_string();
        focus_captcha_for_manual_entry(tab, url, state).await;
        return (false, previous_answer, false);
    }

    debug.log("[TIXCRAFT OCR] Invalid answer length/chars, reloading captcha");
    tixcraft_reload_captcha(tab, config, debug).await;
    (true, Some(ocr_answer_trimmed), false)
}

/// Stage 7/9/10: automatic OCR loop with hash verification, reloads, and
/// manual-entry fallback (mirrors `nodriver_tixcraft_ticket_main_ocr`).
async fn nodriver_tixcraft_ticket_main_ocr(
    tab: &CdpTab,
    url: &str,
    config: &Value,
    state: &mut TixcraftState,
    prefetched_captcha: Option<&AtomicTicketProbe>,
    debug: &util::DebugLogger,
) {
    if check_and_handle_pause() {
        return;
    }

    let has_captcha = if let Some(p) = prefetched_captcha {
        p.has_captcha
    } else {
        tixcraft_has_captcha(tab).await
    };
    if !has_captcha {
        submit_without_captcha(tab, url, config, state, debug).await;
        return;
    }

    let ocr_cfg = config.get("ocr_captcha");
    let enable = ocr_cfg
        .and_then(|o| o.get("enable"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let force_submit = ocr_cfg
        .and_then(|o| o.get("force_submit"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut away_from_keyboard_enable = force_submit;
    if !enable {
        away_from_keyboard_enable = false;
    }

    if !enable {
        focus_captcha_for_manual_entry(tab, url, state).await;
        return;
    }

    let mut previous_answer: Option<String> = None;
    let mut fail_count: usize = 0;
    let mut total_fail_count: usize = 0;
    let mut is_form_submitted = false;

    for redo_ocr in 0..CONST_TIXCRAFT_OCR_MAX_ATTEMPTS {
        let pass_prefetch = if redo_ocr == 0 {
            prefetched_captcha
        } else {
            None
        };
        let (is_need_redo_ocr, next_previous_answer, submitted) = nodriver_tixcraft_auto_ocr(
            tab,
            url,
            config,
            state,
            away_from_keyboard_enable,
            previous_answer.clone(),
            pass_prefetch,
            debug,
        )
        .await;
        previous_answer = next_previous_answer;
        if submitted {
            debug.log("[TIXCRAFT OCR] Form submitted");
            is_form_submitted = true;
            break;
        }
        if !away_from_keyboard_enable {
            break;
        }
        if !is_need_redo_ocr {
            break;
        }

        fail_count += 1;
        total_fail_count += 1;
        debug.log(&format!(
            "[TIXCRAFT OCR] Fail count: {}, Total fails: {}",
            fail_count, total_fail_count
        ));

        if total_fail_count >= CONST_TIXCRAFT_OCR_MAX_ATTEMPTS {
            util::log_line(
                "[TIXCRAFT OCR] 連續 5 次辨識失敗，請手動輸入驗證碼。",
            );
            state.ocr_manual_fallback_url = url.to_string();
            focus_captcha_for_manual_entry(tab, url, state).await;
            break;
        }

        if fail_count >= CONST_TIXCRAFT_OCR_RELOAD_AFTER_FAILS {
            debug.log(
                "[TIXCRAFT OCR] 3 consecutive failures reached, dismissing alert and reloading captcha",
            );
            match tab.handle_javascript_dialog(true).await {
                Ok(()) => debug.log("[TIXCRAFT OCR] Dismissed existing alert"),
                Err(_) => {}
            }
            tixcraft_reload_captcha(tab, config, debug).await;
            fail_count = 0;
        }

        let (new_url, _) = nodriver_current_url(tab).await;
        if new_url != url {
            break;
        }
        debug.log(&format!(
            "[TIXCRAFT OCR] Retry {}/{}",
            redo_ocr + 1,
            CONST_TIXCRAFT_OCR_MAX_ATTEMPTS
        ));
    }

    if is_form_submitted {
        state.ocr_completed_url = url.to_string();
    }
}

async fn submit_without_captcha(
    tab: &CdpTab,
    url: &str,
    config: &Value,
    state: &mut TixcraftState,
    debug: &util::DebugLogger,
) -> bool {
    let ticket_number = config
        .get("ticket_number")
        .and_then(Value::as_u64)
        .unwrap_or(2);
    let allow_less = config
        .get("tixcraft")
        .and_then(|t| t.get("allow_less_tickets"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let force_submit = config
        .get("ocr_captcha")
        .and_then(|o| o.get("force_submit"))
        .and_then(Value::as_bool)
        .unwrap_or(true);

    nodriver_check_checkbox_enhanced(tab, "#TicketForm_agree", Some(config)).await;

    let ready_js = format!(
        r#"(() => {{
            const target = {target};
            const allowLess = {allow_less};
            const agree = document.querySelector('#TicketForm_agree');
            const selects = Array.from(document.querySelectorAll(
                '.mobile-select, select[id*="TicketForm_ticketPrice_"]'
            )).filter(s => s && !s.disabled);
            const matched = selects.find(s => {{
                if (s.value === "0" || s.value === "") return false;
                const current = parseInt(s.value, 10);
                if (isNaN(current)) return false;
                return allowLess ? (current > 0 && current <= target) : (current === target);
            }});
            return {{
                ticket: !!matched,
                agree: !!(agree && agree.checked),
                ready: !!matched && !!(agree && agree.checked)
            }};
        }})()"#,
        target = ticket_number,
        allow_less = allow_less
    );

    let ready = tab.evaluate(&ready_js).await.ok();
    let is_ready = ready
        .as_ref()
        .and_then(|r| r.get("ready"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !is_ready {
        let ticket_ok = ready
            .as_ref()
            .and_then(|r| r.get("ticket"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !ticket_ok {
            let prefix = format!("ticket_assigned_{}_", url);
            state.ticket_assigned_keys.retain(|k| !k.starts_with(&prefix));
        }
        return false;
    }

    if !force_submit {
        debug.log("[TIXCRAFT] No captcha; auto-submit is off, waiting for manual submission.");
        return false;
    }

    let clicked = tab
        .evaluate(
            r#"(() => {
                const form = document.querySelector('#form-ticket-ticket');
                if (!form) return false;
                const btn = form.querySelector('button[type="submit"], input[type="submit"]');
                if (!btn || btn.disabled) return false;
                btn.click();
                return true;
            })()"#,
        )
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if clicked {
        debug.log("[TIXCRAFT] Submitted a page with no captcha");
        if let Ok(mut g) = state.shared_alerts.lock() {
            g.captcha_submit_until = now_epoch_f64() + 1.5;
            g.captcha_submit_url = url.to_string();
        }
    }
    clicked
}

async fn focus_captcha_for_manual_entry(tab: &CdpTab, url: &str, state: &mut TixcraftState) {
    if state.manual_captcha_prompted_url == url {
        return;
    }
    state.manual_captcha_prompted_url = url.to_string();
    let focused = tab
        .evaluate(
            r#"(() => {
                const inp = document.querySelector('#TicketForm_verifyCode');
                if (!inp || inp.disabled || inp.offsetParent === null) return false;
                try {
                    inp.focus();
                    inp.select();
                    inp.scrollIntoView({ block: 'center' });
                } catch (e) {}
                return true;
            })()"#,
        )
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if focused {
        util::log_line("[TIXCRAFT] 請在 Chrome 手動輸入驗證碼。");
    } else {
        util::log_line("[TIXCRAFT] 請在 Chrome 手動完成驗證。");
    }
}

/// Stage 6/7/9/10 handler for `/ticket/ticket/...`.
pub async fn nodriver_tixcraft_ticket_main(
    tab: &CdpTab,
    url: &str,
    config: &Value,
    state: &mut TixcraftState,
) {
    if check_and_handle_pause() {
        return;
    }
    let debug = util::create_debug_logger(Some(config));

    let current_url = if url.is_empty() {
        nodriver_current_url(tab).await.0
    } else {
        url.to_string()
    };

    let (submit_until, submit_url) = state
        .shared_alerts
        .lock()
        .map(|g| (g.captcha_submit_until, g.captcha_submit_url.clone()))
        .unwrap_or((0.0, String::new()));
    if submit_until > now_epoch_f64() && submit_url == current_url {
        debug.log("[TIXCRAFT] Submit in progress, waiting for navigation");
        return;
    }

    let ticket_number = config
        .get("ticket_number")
        .and_then(Value::as_u64)
        .unwrap_or(2);
    let allow_less = config
        .get("tixcraft")
        .and_then(|t| t.get("allow_less_tickets"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let state_key = format!(
        "ticket_assigned_{}_{}_{}",
        current_url, ticket_number, allow_less as u8
    );

    let capture_image = state.ocr_manual_fallback_url != current_url
        && config["ocr_captcha"]["enable"].as_bool().unwrap_or(true);
    if state.ticket_assigned_keys.contains(&state_key) {
        let probe = fill_agree_and_probe_captcha(tab, None, ticket_number, allow_less, false, capture_image).await;
        if let Some(ref p) = probe {
            if !p.agree_ok {
                nodriver_check_checkbox_enhanced(tab, "#TicketForm_agree", Some(config)).await;
            }
        }

        let alert_detected = state
            .shared_alerts
            .lock()
            .map(|mut g| {
                let flagged = g.captcha_alert_detected;
                g.captcha_alert_detected = false;
                flagged
            })
            .unwrap_or(false);
        if alert_detected {
            state.ocr_completed_url.clear();
            state.manual_captcha_prompted_url.clear();
        }

        if state.ocr_manual_fallback_url == current_url {
            if alert_detected {
                focus_captcha_for_manual_entry(tab, &current_url, state).await;
            }
            return;
        }

        let is_force_submit = config
            .get("ocr_captcha")
            .and_then(|o| o.get("force_submit"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if is_force_submit || state.ocr_completed_url != current_url {
            nodriver_tixcraft_ticket_main_ocr(
                tab,
                &current_url,
                config,
                state,
                probe.as_ref(),
                &debug,
            )
            .await;
        }
        return;
    }

    // 無相符票種時不能改填第一列，亦不得進入後續表單流程。
    let Some((mut assigned, choice)) = assign_ticket_number_select(tab, config, &debug).await else {
        return;
    };
    let need_fill = !assigned;
    let probe = fill_agree_and_probe_captcha(
        tab,
        Some(&choice),
        ticket_number,
        allow_less,
        need_fill,
        capture_image,
    )
    .await;

    if let Some(ref p) = probe {
        if need_fill {
            assigned = p.ticket_filled;
        }
        if p.agree_ok {
            debug.log(&format!("Checkbox result: true ({})", p.agree_reason));
        } else {
            nodriver_check_checkbox_enhanced(tab, "#TicketForm_agree", Some(config)).await;
        }
    } else {
        nodriver_check_checkbox_enhanced(tab, "#TicketForm_agree", Some(config)).await;
    }

    if assigned {
        state.ticket_assigned_keys.insert(state_key);
        nodriver_tixcraft_ticket_main_ocr(
            tab,
            &current_url,
            config,
            state,
            probe.as_ref(),
            &debug,
        )
        .await;
    } else if is_page_reload_enabled(config, &debug, "TICKET SELECT") {
        let interval = util::get_reload_interval(config, 0.0);
        if interval > 0.0 {
            if asyncio_sleep_with_pause_check(Duration::from_secs_f64(interval)).await {
                return;
            }
        }
        let _ = tab.reload().await;
    }
}

fn spawn_global_alert_handler(tab: CdpTab, config: Value, shared: Arc<Mutex<AlertSharedState>>) {
    let mut rx = tab.subscribe_dialogs();
    tokio::spawn(async move {
        let debug = util::create_debug_logger(Some(&config));
        while let Ok(ev) = rx.recv().await {
            if check_and_handle_pause() {
                continue;
            }
            let cur_url = tab.cached_url();
            if should_leave_dialog_to_user(&cur_url) {
                debug.log(&format!(
                    "[GLOBAL ALERT] Alert on checkout page, NOT auto-dismissing: '{}'",
                    ev.message
                ));
                continue;
            }
            debug.log(&format!("[GLOBAL ALERT] Alert detected: '{}'", ev.message));
            let lower = ev.message.to_lowercase();
            let is_captcha_error = CONST_TIXCRAFT_CAPTCHA_ERROR_KEYWORDS
                .iter()
                .any(|kw| lower.contains(kw));
            if is_captcha_error {
                if let Ok(mut g) = shared.lock() {
                    g.captcha_alert_detected = true;
                    // Wrong answer submitted: clear the submit guard so retry is immediate.
                    g.captcha_submit_until = 0.0;
                    g.captcha_submit_url.clear();
                }
                debug.log(
                    "[GLOBAL ALERT] Captcha error detected, flagging for immediate retry",
                );
            }
            let is_sold_out = ["售完", "已售完", "選購一空", "sold out", "no tickets"]
                .iter()
                .any(|kw| lower.contains(kw));

            let mut dismissed = false;
            for attempt in 0..3 {
                match tab.handle_javascript_dialog(true).await {
                    Ok(()) => {
                        dismissed = true;
                        break;
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if msg.contains("No dialog is showing") || msg.contains("-32602") {
                            dismissed = true;
                            break;
                        }
                        if attempt < 2 {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }

            if is_sold_out && dismissed {
                let interval = util::get_reload_interval(&config, 0.0);
                if interval > 0.0 {
                    if let Ok(mut g) = shared.lock() {
                        g.sold_out_cooldown_until = now_epoch_f64() + interval;
                    }
                }
            }
        }
    });
}

fn is_ticketmaster_url(url: &str) -> bool {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| h.contains("ticketmaster"))
}

/// Stage 4: Ticketmaster SG/PH date selection (`#gameList tbody tr`).
pub async fn nodriver_ticketmaster_date_auto_select(
    tab: &CdpTab,
    url: &str,
    config: &Value,
    state: &mut TixcraftState,
) -> bool {
    if check_and_handle_pause() {
        return false;
    }
    if state.tm_date_clicked_url == url {
        return false;
    }
    let debug = util::create_debug_logger(Some(config));
    let js = r#"(() => {
        const rows = Array.from(document.querySelectorAll('#gameList tbody tr'));
        return {
            ready: document.readyState === 'complete' && !!document.querySelector('#gameList'),
            rows: rows.map((r, i) => ({
                index: i,
                text: (r.innerText || r.textContent || '').replace(/\s+/g, ' ').trim(),
                hasAction: !!(r.querySelector('a,button') || r.querySelector('[data-href]')),
            })),
        };
    })()"#;
    let Ok(snap) = tab.evaluate_with_timeout(js, Duration::from_secs(2)).await else {
        return false;
    };
    let rows = snap["rows"].as_array().cloned().unwrap_or_default();
    let list_ready = snap["ready"] == true;
    if rows.is_empty() && !list_ready {
        return false;
    }
    let pass_sold_out = config["tixcraft"]["pass_date_is_sold_out"]
        .as_bool()
        .unwrap_or(false);
    let mut eligible: Vec<(usize, String)> = Vec::new();
    for item in &rows {
        let Some(index) = item["index"].as_u64().map(|v| v as usize) else {
            continue;
        };
        let text = item["text"].as_str().unwrap_or("").trim().to_string();
        if text.is_empty() || item["hasAction"] != true {
            continue;
        }
        let lower = text.to_lowercase();
        let has_find = lower.contains("find tickets") || lower.contains("see tickets");
        if !has_find {
            continue;
        }
        if pass_sold_out && (lower.contains("sold out") || lower.contains("no tickets available")) {
            continue;
        }
        if util::reset_row_text_if_match_keyword_exclude(config, &text) {
            continue;
        }
        eligible.push((index, text));
    }

    if eligible.is_empty() {
        let auto_reload = config["tixcraft"]["auto_reload_coming_soon_page"]
            .as_bool()
            .unwrap_or(false);
        if auto_reload && is_page_reload_enabled(config, &debug, "TICKETMASTER DATE") {
            let interval = util::get_reload_interval(config, 1.0);
            if interval.is_finite() && interval > 0.0 {
                let due = state
                    .tm_last_reload_at
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs_f64(interval.clamp(0.2, 86400.0)));
                if due && !check_and_handle_pause() {
                    state.tm_last_reload_at = Some(Instant::now());
                    let _ = tab.reload().await;
                }
            }
        }
        return false;
    }

    let date_keyword = config["date_auto_select"]["date_keyword"]
        .as_str()
        .unwrap_or("")
        .trim();
    let date_auto_fallback = config["date_auto_fallback"].as_bool().unwrap_or(false);
    let mode = config["date_auto_select"]["mode"]
        .as_str()
        .unwrap_or("from top to bottom");

    let mut matched: Vec<(usize, String)> = Vec::new();
    if date_keyword.is_empty() {
        matched = eligible;
    } else {
        let mut groups = util::parse_keyword_string_to_array(date_keyword);
        if groups.is_empty() {
            groups.push(date_keyword.to_string());
        }
        for term in &groups {
            matched = eligible
                .iter()
                .filter(|(_, text)| util::is_text_match_keyword(term, text))
                .cloned()
                .collect();
            if !matched.is_empty() {
                break;
            }
        }
        if matched.is_empty() && date_auto_fallback {
            matched = eligible;
        }
    }

    let Some(pick) = util::get_target_item_from_matched_list(&matched, mode) else {
        return false;
    };
    let click_js = format!(
        r#"(() => {{
        const row = document.querySelectorAll('#gameList tbody tr')[{idx}];
        if (!row) return false;
        const target = row.querySelector('a, button');
        if (target && !target.disabled) {{
            target.click();
            return true;
        }}
        const dh = row.querySelector('[data-href]')?.getAttribute('data-href');
        if (dh) {{
            location.href = dh;
            return true;
        }}
        return false;
    }})()"#,
        idx = pick.0
    );
    if tab
        .evaluate_with_timeout(&click_js, Duration::from_secs(2))
        .await
        .ok()
        == Some(Value::Bool(true))
    {
        state.tm_date_clicked_url = url.to_string();
        debug.log(&format!("[TICKETMASTER DATE] Clicked date row {}", pick.0));
        return true;
    }
    false
}

/// Extract Ticketmaster SG/PH `zone_info` items `(zone_id, display_text)` from JSON.
fn collect_ticketmaster_zones(zone_val: &Value, config: &Value) -> Vec<(String, String)> {
    let mut raw_entries: Vec<(Option<String>, &Value)> = Vec::new();
    if let Some(obj) = zone_val.as_object() {
        for (k, v) in obj {
            raw_entries.push((Some(k.clone()), v));
        }
    } else if let Some(arr) = zone_val.as_array() {
        for item in arr {
            if let Some(pair) = item.as_array() {
                if pair.len() >= 2 {
                    raw_entries.push((pair[0].as_str().map(String::from), &pair[1]));
                }
            } else if item.is_object() {
                let zid = ["sectionCode", "id", "zoneId", "areaNo"]
                    .iter()
                    .find_map(|k| item.get(*k).and_then(Value::as_str))
                    .map(String::from);
                raw_entries.push((zid, item));
            }
        }
    }

    let mut out = Vec::new();
    for (maybe_id, data) in raw_entries {
        let Some(obj) = data.as_object() else {
            continue;
        };
        let zone_id = maybe_id.or_else(|| {
            ["sectionCode", "id", "zoneId", "areaNo"]
                .iter()
                .find_map(|k| obj.get(*k).and_then(Value::as_str))
                .map(String::from)
        });
        let Some(zone_id) = zone_id.filter(|s| !s.is_empty()) else {
            continue;
        };
        if obj.get("areaStatus").and_then(Value::as_str) == Some("UNAVAILABLE") {
            continue;
        }
        let group_name = obj.get("groupName").and_then(Value::as_str).unwrap_or("");
        let description = obj.get("description").and_then(Value::as_str).unwrap_or("");
        let ticket_price = obj
            .get("price")
            .and_then(Value::as_array)
            .and_then(|p| p.first())
            .and_then(|p| p.get("ticketPrice"))
            .and_then(|v| {
                v.as_str()
                    .map(String::from)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
            })
            .unwrap_or_default();
        let row_text = format!("{group_name} {description} {ticket_price}")
            .trim()
            .to_string();
        if row_text.is_empty() {
            continue;
        }
        if util::reset_row_text_if_match_keyword_exclude(config, &row_text) {
            continue;
        }
        out.push((zone_id, row_text));
    }
    out
}

/// Stage 5 & 6: Ticketmaster SG/PH AJAX area selection + same-page ticket number assignment.
pub async fn nodriver_ticketmaster_area_and_ticket(
    tab: &CdpTab,
    url: &str,
    config: &Value,
    state: &mut TixcraftState,
) -> bool {
    if check_and_handle_pause() {
        return false;
    }
    let debug = util::create_debug_logger(Some(config));
    if state.tm_area_url != url {
        state.tm_area_url = url.to_string();
        state.tm_phase = "area_select".to_string();
        state.tm_retry_count = 0;
    }

    if state.tm_phase == "area_select" {
        let parse_js = r#"(() => {
            if (typeof zone !== 'undefined' && zone) {
                try { return JSON.parse(JSON.stringify(zone)); } catch (_) {}
            }
            const el = document.getElementById('mapSelectArea');
            if (!el) return null;
            const html = el.innerHTML || '';
            const tagStart = 'var zone =';
            const tagEnd = 'fieldImageType';
            if (html.includes(tagStart) && html.includes(tagEnd)) {
                const raw = html.split(tagStart)[1].split(tagEnd)[0].trim().replace(/[,;\n]+$/, '');
                try { return JSON.parse(raw); } catch (_) {}
            }
            const m = html.match(/var\s+zone\s*=\s*(\{[\s\S]*?\})\s*;/);
            if (m) {
                try { return JSON.parse(m[1]); } catch (_) {}
            }
            return null;
        })()"#;
        let Ok(zone_val) = tab.evaluate_with_timeout(parse_js, Duration::from_secs(2)).await else {
            state.tm_retry_count += 1;
            return false;
        };
        if zone_val.is_null() {
            state.tm_retry_count += 1;
            return false;
        }

        let eligible = collect_ticketmaster_zones(&zone_val, config);
        let area_keyword = config["area_auto_select"]["area_keyword"]
            .as_str()
            .unwrap_or("")
            .trim();
        let area_auto_fallback = config["area_auto_fallback"].as_bool().unwrap_or(false);
        let mode = config["area_auto_select"]["mode"]
            .as_str()
            .unwrap_or("from top to bottom");

        let mut matched: Vec<(String, String)> = Vec::new();
        if area_keyword.is_empty() {
            matched = eligible;
        } else {
            let mut groups = util::parse_keyword_string_to_array(area_keyword);
            if groups.is_empty() {
                groups.push(area_keyword.to_string());
            }
            for term in &groups {
                matched = eligible
                    .iter()
                    .filter(|(_, text)| util::is_text_match_keyword(term, text))
                    .cloned()
                    .collect();
                if !matched.is_empty() {
                    break;
                }
            }
            if matched.is_empty() && area_auto_fallback {
                matched = eligible;
            }
        }

        let Some((target_area, _)) = util::get_target_item_from_matched_list(&matched, mode) else {
            if !area_keyword.is_empty() && is_page_reload_enabled(config, &debug, "TICKETMASTER AREA") {
                let interval = util::get_reload_interval(config, 1.0);
                if interval.is_finite() && interval > 0.0 {
                    let due = state
                        .tm_last_reload_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs_f64(interval.clamp(0.2, 86400.0)));
                    if due && !check_and_handle_pause() {
                        state.tm_last_reload_at = Some(Instant::now());
                        let _ = tab.reload().await;
                    }
                }
            }
            return false;
        };

        let call_js = format!(
            r#"(() => {{
            if (typeof areaTicket === 'function') {{
                areaTicket({target}, 'map');
                return true;
            }}
            return false;
        }})()"#,
            target = json!(target_area)
        );
        if tab
            .evaluate_with_timeout(&call_js, Duration::from_secs(2))
            .await
            .ok()
            == Some(Value::Bool(true))
        {
            debug.log(&format!("[TICKETMASTER AREA] Selected zone: {target_area}"));
            state.tm_phase = "wait_ticket".to_string();
            state.tm_retry_count = 0;
        } else {
            return false;
        }
    }

    if state.tm_phase == "wait_ticket" {
        let ticket_number = config["ticket_number"].as_u64().unwrap_or(1);
        let allow_less = config["tixcraft"]["allow_less_tickets"]
            .as_bool()
            .unwrap_or(false);
        let qty_js = format!(
            r#"(() => {{
            const table = document.getElementById('ticketPriceList');
            if (!table) return {{ success: false, reason: 'no_list' }};
            const selectEl = table.querySelector('select');
            if (!selectEl || selectEl.disabled) return {{ success: false, reason: 'no_select' }};
            const targetStr = String({target});
            const targetNum = {target};
            const allowLess = {allow_less};
            let pickedIdx = -1;
            for (let i = 0; i < selectEl.options.length; i++) {{
                const opt = selectEl.options[i];
                if (!opt.disabled && (opt.text.trim() === targetStr || opt.value.trim() === targetStr)) {{
                    pickedIdx = i;
                    break;
                }}
            }}
            if (pickedIdx < 0 && allowLess) {{
                let maxVal = 0;
                for (let i = 0; i < selectEl.options.length; i++) {{
                    const opt = selectEl.options[i];
                    const v = parseInt(opt.value || opt.text, 10);
                    if (!opt.disabled && !isNaN(v) && v > 0 && v < targetNum && v > maxVal) {{
                        maxVal = v;
                        pickedIdx = i;
                    }}
                }}
            }}
            if (pickedIdx < 0) return {{ success: false, reason: 'no_option' }};
            selectEl.selectedIndex = pickedIdx;
            selectEl.dispatchEvent(new Event('change', {{ bubbles: true }}));
            const autoBtn = document.getElementById('autoMode');
            let autoClicked = false;
            if (autoBtn && !autoBtn.disabled) {{
                autoBtn.click();
                autoClicked = true;
            }}
            return {{ success: true, autoClicked }};
        }})()"#,
            target = ticket_number,
            allow_less = allow_less
        );
        if let Ok(res) = tab.evaluate_with_timeout(&qty_js, Duration::from_secs(2)).await {
            if res["success"] == true {
                debug.log(&format!(
                    "[TICKETMASTER TICKET] Quantity set (autoMode clicked: {})",
                    res["autoClicked"] == true
                ));
                state.tm_phase = "done".to_string();
                state.tm_retry_count = 0;
                return true;
            }
        }
        state.tm_retry_count += 1;
        if state.tm_retry_count >= 30 {
            state.tm_phase = "area_select".to_string();
            state.tm_retry_count = 0;
            if is_page_reload_enabled(config, &debug, "TICKETMASTER TICKET") {
                let interval = util::get_reload_interval(config, 1.0);
                if interval.is_finite() && interval > 0.0 {
                    let due = state
                        .tm_last_reload_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs_f64(interval.clamp(0.2, 86400.0)));
                    if due && !check_and_handle_pause() {
                        state.tm_last_reload_at = Some(Instant::now());
                        let _ = tab.reload().await;
                    }
                }
            }
        }
    }
    false
}

/// Top-level TixCraft dispatcher (called by the main loop on every tick).
/// Returns `true` when checkout is detected (first time on checkout page).
pub async fn nodriver_tixcraft_main(
    tab: &CdpTab,
    initial_url: &str,
    config: &Value,
    state: &mut TixcraftState,
) -> bool {
    if check_and_handle_pause() {
        return false;
    }
    let debug = util::create_debug_logger(Some(config));

    if !state.alert_handler_registered {
        spawn_global_alert_handler(tab.clone(), config.clone(), state.shared_alerts.clone());
        state.alert_handler_registered = true;
        debug.log("[GLOBAL ALERT] Global alert handler registered");
    }

    let mut url = initial_url.to_string();

    // Queue-it waiting room detection
    if url.to_lowercase().contains("queue-it.net") {
        if state.queue_it_enter_time.is_none() {
            state.queue_it_enter_time = Some(Instant::now());
            debug.log("[TIXCRAFT] Queue-IT entered, waiting...");
        }
        return false;
    } else if let Some(entered) = state.queue_it_enter_time.take() {
        debug.log(&format!(
            "[TIXCRAFT] Queue-IT passed (waited {:.1}s)",
            entered.elapsed().as_secs_f64()
        ));
    }

    // Home redirect guard
    let is_tixcraft_home = matches!(
        url.as_str(),
        "https://tixcraft.com" | "https://tixcraft.com/" | "https://tixcraft.com/activity"
    );
    if is_tixcraft_home {
        let homepage = config
            .get("homepage")
            .and_then(Value::as_str)
            .unwrap_or("");
        let trimmed = homepage.trim_end_matches('/');
        if trimmed != "https://tixcraft.com" && trimmed != "https://tixcraft.com/activity" && !homepage.is_empty() {
            let mut interval = config
                .get("advanced")
                .and_then(|a| a.get("auto_reload_page_interval"))
                .and_then(Value::as_f64)
                .unwrap_or(3.0);
            if interval <= 0.0 {
                interval = 3.0;
            }
            let now = now_epoch_f64();
            if now - state.last_homepage_redirect_time > interval {
                state.last_homepage_redirect_time = now;
                let _ = tab.navigate(homepage).await;
            }
        }
    }

    // Stage 3 -> Stage 4 chain
    let is_ticketmaster = is_ticketmaster_url(&url);
    let mut is_redirected = false;
    if url.contains("/activity/detail/") && !is_ticketmaster {
        state.start_time = Some(Instant::now());
        is_redirected = nodriver_tixcraft_redirect(tab, &url, state).await;
        if is_redirected && !check_and_handle_pause() {
            url = url
                .replace("/activity/detail/", "/activity/game/")
                .split('#')
                .next()
                .unwrap_or("")
                .to_string();
        }
    }

    // Stage 4: Ticketmaster SG/PH date page
    if is_ticketmaster
        && (url.contains("/artist/")
            || url.contains("/activity/game/")
            || url.contains("/activity/detail/"))
    {
        if state.start_time.is_none() {
            state.start_time = Some(Instant::now());
        }
        let date_enabled = config
            .get("date_auto_select")
            .and_then(|d| d.get("enable"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if date_enabled {
            nodriver_ticketmaster_date_auto_select(tab, &url, config, state).await;
        }
    } else if !is_ticketmaster || (!url.contains("/artist/") && !url.contains("/activity/")) {
        state.tm_date_clicked_url.clear();
    }

    // Stage 4 -> Stage 5 chain
    if url.contains("/activity/game/") && !is_ticketmaster {
        if !is_redirected && state.start_time.is_none() {
            state.start_time = Some(Instant::now());
        }
        let date_enabled = config
            .get("date_auto_select")
            .and_then(|d| d.get("enable"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if date_enabled {
            let selected = nodriver_tixcraft_date_auto_select(tab, &url, config, state).await;
            let chained = std::mem::take(&mut state.chained_next_url);
            if selected && !chained.is_empty() && !check_and_handle_pause() {
                url = chained;
            }
        }
    }

    // Stage 5 -> Stage 6 chain
    if url.contains("/ticket/area/") {
        let area_enabled = config
            .get("area_auto_select")
            .and_then(|a| a.get("enable"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if area_enabled && !is_ticketmaster {
            nodriver_tixcraft_area_auto_select(tab, &url, config, state).await;
            let chained = std::mem::take(&mut state.chained_next_url);
            if !chained.is_empty() && !check_and_handle_pause() {
                url = chained;
            }
            state.area_retry_count += 1;
            if state.area_retry_count >= 900 {
                state.area_retry_count = 0;
                let _ = asyncio_sleep_with_pause_check(Duration::from_secs(5)).await;
            }
        } else if area_enabled && is_ticketmaster {
            nodriver_ticketmaster_area_and_ticket(tab, &url, config, state).await;
        }
    } else {
        state.area_retry_count = 0;
        if !state.tm_area_url.is_empty() {
            state.tm_area_url.clear();
            state.tm_phase = "area_select".to_string();
            state.tm_retry_count = 0;
        }
    }

    // Stage 7/9: Ticketmaster check-captcha page
    if is_ticketmaster && url.contains("/ticket/check-captcha/") {
        nodriver_check_checkbox_enhanced(tab, "#TicketForm_agree", Some(config)).await;
        nodriver_tixcraft_ticket_main_ocr(tab, &url, config, state, None, &debug).await;
    }

    // Stage 7/8: Question / member serial code verification page (/ticket/verify/)
    if url.contains("/ticket/verify/") {
        nodriver_tixcraft_verify(tab, config, state).await;
        let chained = std::mem::take(&mut state.chained_next_url);
        if !chained.is_empty() && !check_and_handle_pause() {
            url = chained;
        }
    } else {
        state.verify_fail_list.clear();
        state.verify_ready_wait = None;
        state.verify_last_question.clear();
    }

    // Stage 6/7/9/10: Ticket page
    if url.contains("/ticket/ticket/") {
        nodriver_tixcraft_ticket_main(tab, &url, config, state).await;
        state.done_time = Some(Instant::now());
        state.played_sound_ticket = true;
    } else {
        state.played_sound_ticket = false;
    }

    if url.contains("/ticket/order") {
        state.done_time = Some(Instant::now());
    }

    // Stage 11: Checkout detection (NEVER auto-pay; notify user only)
    let mut is_checkout_done = false;
    if url.contains("/ticket/checkout") {
        if let (Some(start), Some(done)) = (state.start_time, state.done_time) {
            let elapsed = done.saturating_duration_since(start).as_secs_f64();
            if state.elapsed_printed != Some(elapsed) {
                util::log_line(&format!("bot elapsed time: {:.3}", elapsed));
                state.elapsed_printed = Some(elapsed);
            }
        }
        if !state.is_popup_checkout {
            is_checkout_done = true;
            state.is_popup_checkout = true;
        }
        if !state.played_sound_order {
            send_discord_notification(config, "order", "TixCraft");
            send_telegram_notification(config, "order", "TixCraft");
            state.played_sound_order = true;
        }
    } else {
        state.is_popup_checkout = false;
        state.played_sound_order = false;
        state.printed_completed = false;
    }

    if is_checkout_done && !state.printed_completed {
        util::log_line("TixCraft 已進入結帳頁，請確認訂單並手動完成付款。");
        state.printed_completed = true;
    }

    is_checkout_done
}

#[cfg(test)]
mod captcha_tests {
    use super::*;
    use crate::cdp_common::CdpBrowser;

    #[tokio::test]
    #[ignore = "requires local Chrome, ddddocr and bundled models"]
    async fn offline_captcha() -> anyhow::Result<()> {
        assert!(crate::chrome_downloader::find_system_chrome().is_some());
        let config = json!({
            "homepage": "about:blank",
            "advanced": {"headless": true},
            "ocr_captcha": {"enable": true, "force_submit": false}
        });
        assert!(util::set_instance_id("offline_ocr_test"));
        let mut state = TixcraftState::default();
        state.prewarm_ocr(&config);
        let mut browser = CdpBrowser::start(&config, None).await?;
        let tab = &browser.main_tab;
        let debug = util::create_debug_logger(Some(&config));
        let result = async {
            let mut times = vec![];
            for _ in 0..11 {
                tab.evaluate(r#"(() => {
                    document.body.innerHTML = '<input id="TicketForm_verifyCode"><img id="TicketForm_verifyCode-image"><input type="checkbox" id="TicketForm_agree">';
                    const c = document.createElement('canvas');
                    c.width = 200; c.height = 64;
                    const ctx = c.getContext('2d');
                    ctx.fillStyle = 'white'; ctx.fillRect(0, 0, 200, 64);
                    ctx.fillStyle = 'black'; ctx.font = 'bold 40px Arial';
                    [...'RUST'].forEach((ch, i) => ctx.fillText(ch, 16 + i * 45, 50));
                    window.field = document.querySelector('input');
                    window.events = 0;
                    field.oninput = () => window.events++;
                    const img = document.querySelector('img');
                    img.src = c.toDataURL();
                    return img.decode().then(() => true);
                })()"#).await?;
                let start = Instant::now();
                let probe = fill_agree_and_probe_captcha(tab, None, 2, false, false, true).await;
                nodriver_tixcraft_ticket_main_ocr(tab, "about:blank", &config, &mut state, probe.as_ref(), &debug).await;
                times.push(start.elapsed());
                let observed = tab.evaluate("[field.value, window.events]").await?;
                anyhow::ensure!(observed == json!(["RUST", 1]), "unexpected input: {observed}");
            }
            times.remove(0);
            times.sort();
            eprintln!("Warm canvas-to-input (10 runs): median {:?}, max {:?}", (times[4]+times[5])/2, times[9]);
            for value in ["manual", ""] {
                tab.evaluate(&format!("field.value = '{}'", value)).await?;
                let probe = fill_agree_and_probe_captcha(tab, None, 2, false, false, true).await.unwrap();
                anyhow::ensure!(probe.captcha_status == "skip" && probe.captcha_data_url.is_empty());
            }
            // A refresh or manual edit during inference must invalidate the pending write.
            let old_src = tab.evaluate("document.querySelector('img').getAttribute('src')").await?;
            tab.evaluate("field.value = 'user'; delete field.__ticketsFilledSrc").await?;
            for src in [old_src.as_str().unwrap(), "stale.png"] {
                let sent = nodriver_tixcraft_keyin_captcha_code(
                    tab, "about:blank", "RUST", src, false, &config, &mut state, &debug,
                ).await;
                anyhow::ensure!(!sent && tab.evaluate("window.events").await? == json!(1));
                tab.evaluate("field.value = ''").await?;
            }
            Ok::<_, anyhow::Error>(())
        }.await;
        browser.stop().await;
        util::reset_instance_id();
        result
    }
}
