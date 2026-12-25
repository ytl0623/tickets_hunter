use super::native::{login, rule, steps, Kind::*, Plan, Row};
use crate::cdp_common::{write_question_to_file, CdpTab, CONST_NATIVE_INPUT_SETTER_JS};
use crate::settings::CONST_MAXBOT_ANSWER_ONLINE_FILE;
use crate::util;
use chrono::Datelike;
use serde_json::Value;
use std::time::{Duration, Instant};
use url::Url;

pub(super) const CONST_KKTIX_CAPTCHA_RESUBMIT_COOLDOWN_SEC: f64 = 2.0;
pub(super) const CONST_KKTIX_CAPTCHA_MAX_UNJUDGED_SENDS: usize = 3;

#[derive(Debug, Clone)]
pub(super) struct KktixPendingAnswer {
    pub answer: String,
    pub sent_at: Instant,
    pub sends: usize,
    pub had_error_before: bool,
}

#[derive(Debug, Default)]
pub(super) struct KktixCaptchaState {
    pub fail_list: Vec<String>,
    pub pending: Option<KktixPendingAnswer>,
    pub last_question: String,
}

impl KktixCaptchaState {
    pub(super) fn record_sent(&mut self, answer: String, had_error_before: bool) {
        let sends = match &self.pending {
            Some(prev) if prev.answer == answer => prev.sends + 1,
            _ => 1,
        };
        self.pending = Some(KktixPendingAnswer {
            answer,
            sent_at: Instant::now(),
            sends,
            had_error_before,
        });
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum KktixCaptchaOutcome {
    NoQuestion,
    Waiting,
    FilledReadyToSubmit {
        answer: String,
        had_error_before: bool,
    },
    FilledNoSubmit,
    ManualRequired,
}

/// Decide which candidate answer to send on this tick.
/// Mirrors `src/platforms/kktix.py::kktix_pick_captcha_answer`, with a fast path when
/// `.custom-captcha.error` newly appears after our submission (`!had_error_before && has_error`).
pub(super) fn pick_captcha_answer(
    answer_list: &[String],
    state: &mut KktixCaptchaState,
    has_error: bool,
    now: Instant,
    is_processing: bool,
) -> (String, bool) {
    if let Some(ref mut pending) = state.pending {
        if is_processing {
            pending.sent_at = now;
            return (pending.answer.clone(), true);
        }
    }

    if let Some(pending) = state.pending.clone() {
        let sent = pending.answer.clone();
        let fresh_error = !pending.had_error_before && has_error;
        let elapsed = now.saturating_duration_since(pending.sent_at).as_secs_f64();
        if !fresh_error && elapsed < CONST_KKTIX_CAPTCHA_RESUBMIT_COOLDOWN_SEC {
            return (sent, true);
        }
        let has_others = answer_list
            .iter()
            .any(|a| a != &sent && !state.fail_list.iter().any(|f| f == a));
        if has_error {
            if !state.fail_list.iter().any(|f| f == &sent) {
                state.fail_list.push(sent);
            }
            state.pending = None;
        } else if pending.sends >= CONST_KKTIX_CAPTCHA_MAX_UNJUDGED_SENDS && has_others {
            if !state.fail_list.iter().any(|f| f == &sent) {
                state.fail_list.push(sent);
            }
            state.pending = None;
        }
    }

    for answer in answer_list {
        if !state.fail_list.iter().any(|f| f == answer) {
            return (answer.clone(), false);
        }
    }
    (String::new(), false)
}

/// Stage 7/8: Probe KKTIX custom question block (`.custom-captcha-inner`), resolve candidate
/// answer (from `user_guess_string`, `MAXBOT_ONLINE_ANSWER.txt`, or `auto_guess_options`),
/// and fill the input field.
pub(super) async fn handle_custom_captcha(
    tab: &CdpTab,
    cfg: &Value,
    state: &mut KktixCaptchaState,
    auto_next: bool,
) -> KktixCaptchaOutcome {
    let debug = util::create_debug_logger(Some(cfg));
    let cur_year = chrono::Local::now().year();
    let probe_js = format!(
        r#"(() => {{
            const visible = e => !!(e && e.getClientRects().length && getComputedStyle(e).visibility !== 'hidden');
            const inputs = Array.from(document.querySelectorAll('.custom-captcha-inner input, .custom-captcha input, input[name="captcha_answer"]'));
            const input = inputs.find(e => visible(e));
            if (!input) return {{ hasInput: false }};
            const box = input.closest('.custom-captcha-inner') || input.closest('.custom-captcha') || input.parentElement;
            const p = box ? box.querySelector('p') : null;
            let questionText = '';
            if (p) {{
                questionText = (p.innerText || p.textContent || '').trim();
            }} else if (box) {{
                questionText = (box.innerText || box.textContent || '').trim();
            }}
            const hasError = !!document.querySelector('div.custom-captcha.error, .custom-captcha.error, .custom-captcha-inner.error');
            const nextBtns = document.querySelectorAll('div.register-new-next-button-area > button:not(.vip-button)');
            const lastBtn = nextBtns.length ? nextBtns[nextBtns.length - 1] : null;
            const btnText = lastBtn ? (lastBtn.innerText || lastBtn.textContent || '') : '';
            const isProcessing = ['查詢空位中', '處理中', '請稍候', '請勿重新整理'].some(k => btnText.includes(k));

            let webDatetime = '';
            const years = [{y0}, {y1}, {y2}, {y3}].map(String);
            const tds = document.querySelectorAll('#registrationsNewApp td, table td');
            for (const td of tds) {{
                const t = (td.innerText || td.textContent || '').trim();
                if (t && t.includes('/') && years.some(y => t.includes(y))) {{
                    webDatetime = t;
                    break;
                }}
            }}
            return {{
                hasInput: true,
                disabled: !!(input.disabled || input.readOnly),
                inputValue: input.value || '',
                questionText,
                hasError,
                isProcessing,
                webDatetime
            }};
        }})()"#,
        y0 = cur_year,
        y1 = cur_year + 1,
        y2 = cur_year + 2,
        y3 = cur_year + 3,
    );

    let Ok(info) = tab
        .evaluate_with_timeout(&probe_js, Duration::from_secs(2))
        .await
    else {
        return KktixCaptchaOutcome::Waiting;
    };

    if !info
        .get("hasInput")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return KktixCaptchaOutcome::NoQuestion;
    }

    if info
        .get("disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return KktixCaptchaOutcome::Waiting;
    }

    let question_text = info
        .get("questionText")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let input_value = info
        .get("inputValue")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let has_error = info
        .get("hasError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_processing = info
        .get("isProcessing")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let web_datetime = info
        .get("webDatetime")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    if !question_text.is_empty() && state.last_question != question_text {
        write_question_to_file(&question_text);
        state.last_question = question_text.clone();
    }

    // Priority 1: user_guess_string + MAXBOT_ONLINE_ANSWER.txt
    let mut raw_answers =
        util::get_answer_list_from_user_guess_string(cfg, CONST_MAXBOT_ANSWER_ONLINE_FILE);
    if !raw_answers.is_empty() && !question_text.is_empty() {
        if let Some(extracted) =
            util::extract_answer_by_question_pattern(&raw_answers, &question_text)
        {
            if !extracted.is_empty() && !raw_answers.iter().any(|a| a == &extracted) {
                raw_answers.insert(0, extracted);
            }
        }
    }

    // Priority 2: auto_guess_options (rule-based question / date / time / option guessing)
    if raw_answers.is_empty()
        && cfg["advanced"]["auto_guess_options"] == true
        && !question_text.is_empty()
    {
        let formatted = util::format_quota_string(&question_text);
        if formatted.contains("輸入\"YES\"")
            && (formatted.contains("已詳閱") || formatted.contains("請詳閱"))
            && formatted.contains("同意")
        {
            raw_answers.push("YES".to_string());
        } else if (formatted.contains("驗證碼") || formatted.contains("驗證欄位"))
            && (formatted.contains("已詳閱") || formatted.contains("請詳閱"))
            && formatted.contains("輸入【同意】")
        {
            raw_answers.push("同意".to_string());
        } else {
            raw_answers = util::get_answer_list_from_question_string_with_web_datetime(
                &question_text,
                web_datetime.as_deref(),
                Some(cfg),
            );
        }
    }

    let mut answer_list = Vec::new();
    for ans in raw_answers {
        let trimmed = ans.trim().to_string();
        if !trimmed.is_empty() && !answer_list.contains(&trimmed) {
            answer_list.push(trimmed);
        }
    }

    let (inferred, is_waiting) = pick_captcha_answer(
        &answer_list,
        state,
        has_error,
        Instant::now(),
        is_processing,
    );

    debug.log(&format!(
        "[KKTIX CAPTCHA] inferred='{}', waiting={}, processing={}, error={}, candidates={:?}, fail_list={:?}",
        inferred, is_waiting, is_processing, has_error, answer_list, state.fail_list
    ));

    if is_processing || is_waiting {
        return KktixCaptchaOutcome::Waiting;
    }

    if inferred.is_empty() {
        if input_value.trim().is_empty() {
            let focus_js = r#"(() => {
                const visible = e => !!(e && e.getClientRects().length && getComputedStyle(e).visibility !== 'hidden');
                const inputs = Array.from(document.querySelectorAll('.custom-captcha-inner input, .custom-captcha input, input[name="captcha_answer"]'));
                const input = inputs.find(e => visible(e));
                if (input && document.activeElement !== input) { input.focus(); }
            })()"#;
            let _ = tab
                .evaluate_with_timeout(focus_js, Duration::from_secs(1))
                .await;
        }
        return KktixCaptchaOutcome::ManualRequired;
    }

    if input_value != inferred {
        let answer_js = serde_json::to_string(&inferred).unwrap_or_else(|_| "\"\"".to_string());
        let fill_js = format!(
            r#"(() => {{
                {setter}
                const visible = e => !!(e && e.getClientRects().length && getComputedStyle(e).visibility !== 'hidden');
                const inputs = Array.from(document.querySelectorAll('.custom-captcha-inner input, .custom-captcha input, input[name="captcha_answer"]'));
                const input = inputs.find(e => visible(e));
                if (!input || input.disabled || input.readOnly) return false;
                input.focus();
                const ok = setNativeInputValue(input, {answer});
                input.blur();
                return ok;
            }})()"#,
            setter = CONST_NATIVE_INPUT_SETTER_JS,
            answer = answer_js
        );
        let filled = tab
            .evaluate_with_timeout(&fill_js, Duration::from_secs(2))
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !filled {
            debug.log("[KKTIX CAPTCHA] Failed to fill custom captcha input");
            return KktixCaptchaOutcome::Waiting;
        }
        debug.log(&format!("[KKTIX CAPTCHA] Filled answer: {}", inferred));
    }

    if auto_next {
        KktixCaptchaOutcome::FilledReadyToSubmit {
            answer: inferred,
            had_error_before: has_error,
        }
    } else {
        state.record_sent(inferred, has_error);
        KktixCaptchaOutcome::FilledNoSubmit
    }
}

fn normalized(label: &str) -> String {
    label
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_lowercase()
}

fn auto_seat(text: &str) -> bool {
    [
        "電腦選位",
        "電腦配位",
        "自動選位",
        "自動配位",
        "系統配位",
        "系統選位",
        "bestavailable",
        "autoassign",
        "automaticseat",
        "computerassigned",
    ]
    .iter()
    .any(|s| text.contains(s))
}

fn manual_seat(text: &str) -> bool {
    [
        "自行選位",
        "手動選位",
        "自選座位",
        "自己選位",
        "chooseyourown",
        "manualseat",
        "selectyourown",
    ]
    .iter()
    .any(|s| text.contains(s))
}

// 先決定要按哪顆，再檢查狀態。電腦選位尚未開放時，不能改按旁邊的自行選位。
pub(super) fn next_button(rows: &[Row]) -> Option<&Row> {
    let target = rows
        .iter()
        .rev()
        .find(|r| auto_seat(&normalized(&r.button)))
        .or_else(|| {
            rows.iter().rev().find(|r| {
                matches!(
                    normalized(&r.button).as_str(),
                    "下一步" | "next" | "nextstep" | "繼續" | "continue"
                )
            })
        })
        .or_else(|| rows.last())?;
    let text = normalized(&target.button);
    if target.disabled
        || manual_seat(&text)
        || [
            "查詢空位中",
            "處理中",
            "請稍候",
            "請勿重新整理",
            "取消",
            "返回",
            "上一步",
            "cancel",
            "back",
            "processing",
        ]
        .iter()
        .any(|s| text.contains(s))
    {
        return None;
    }
    Some(target)
}

// 部分場次在下一步之前以單選欄位呈現選位方式。其他單選欄位不介入。
pub(super) fn seat_radio(rows: &[Row]) -> Option<&Row> {
    rows.iter().find(|r| {
        let text = normalized(&r.button);
        auto_seat(&text) && !manual_seat(&text)
    })
}

pub(super) fn has_manual_seat(rows: &[Row]) -> bool {
    rows.iter().any(|r| manual_seat(&normalized(&r.button)))
}

fn kktix_booking() -> Plan {
    const CLOSED: &str =
        ".btn-group-for-seat:not(.open,.show) button.dropdown-toggle:not([aria-expanded=true])";
    const CONFIRM: &str = ".btn-group-for-seat:is(.open,.show,:has(button.dropdown-toggle[aria-expanded=true])) a[ng-click='done()']";
    // 每輪檢查上一步的結果，避免提示還在或選單尚未展開就確認。
    steps([
        rule(Click, "#infoModal:is(.in,.show) .modal-footer button"),
        rule(Wait, "#infoModal:is(.in,.show),.modal.in,.modal.show"),
        rule(Click, CLOSED),
        rule(Wait, CLOSED),
        rule(Click, CONFIRM),
    ])
}

pub(super) fn kktix_main(url: &Url, cfg: &Value) -> Plan {
    let path = url.path().trim_end_matches('/');
    if path == "/users/sign_in"
        && matches!(
            url.host_str(),
            Some("kktix.com" | "kktix.cc" | "www.kktix.com")
        )
    {
        return login("kktix", "#user_login", "#user_password");
    }
    let auto_next = cfg["kktix"]["auto_press_next_step_button"]
        .as_bool()
        .unwrap_or(true);
    if path.contains("/registrations/")
        && url
            .fragment()
            .is_some_and(|s| s.split('?').next().unwrap_or("").trim_end_matches('/') == "/booking")
    {
        return if auto_next {
            kktix_booking()
        } else {
            Plan::Idle
        };
    }
    if path.ends_with("/registrations/new") {
        if cfg["kktix"]["auto_fill_ticket_number"] == false {
            return Plan::Idle;
        }
        let has_member_code = cfg["advanced"]["discount_code"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty());
        let manual_sel = if has_member_code {
            "#guestModal,.modal.in,.modal.show"
        } else {
            "#guestModal,.modal.in,.modal.show,.code-input input.member-code"
        };
        let mut rules = vec![
            rule(Wait, "#cf-time,.queue-page,.loading:empty"),
            rule(Manual, manual_sel),
            rule(ComingSoon, "body").inspect("cs:kktix-new"),
            rule(Quantity,"div.display-table-row:not(.ticket-list-header),div.ticket-item:not(.display-table-row .ticket-item)")
                .inside("input.number-step-input-core,input[ng-model='ticketModel.quantity'],input[type=number],.ticket-quantity input[type=text],input[type=text]:not(.member-code,[name*=code])").required(),
        ];
        if has_member_code {
            rules.push(
                rule(Field, ".code-input input.member-code,input.member-code")
                    .value("/advanced/discount_code"),
            );
        }
        // 部分場次沒有條款欄位。有欄位時須確認已勾選才可繼續。
        rules.push(rule(Agree, "*:has(> input#person_agree_terms)").inside("input#person_agree_terms"));
        if auto_next {
            rules.push(rule(SeatMode, "input[type=radio]"));
        }
        // KKTIX 驗證問答欄位：開啟自動猜測或提供答案字典時自動填答，否則聚焦交由手動輸入。
        rules.push(rule(
            KktixCaptcha,
            ".custom-captcha-inner input, .custom-captcha input, input[name='captcha_answer']",
        ));
        if auto_next {
            // 同一區塊還有透明的 VIP 按鈕，不屬於下一步或選位。
            rules.push(rule(
                Next,
                "div.register-new-next-button-area > button:not(.vip-button)",
            ));
        }
        return steps(rules);
    }
    if path.contains("/events/")
        && path.contains("/registrations/")
        && path.rsplit('/').next().is_some_and(|s| s.contains('-'))
    {
        return Plan::Checkout;
    }
    if path.contains("/events/") || path.is_empty() {
        let mut rules = vec![rule(Date, "div.event-list ul.clearfix > li")
            .inside(".event-info > a, .tickets > a.btn-point, div.content > a.btn-point")];
        if auto_next {
            rules.push(rule(Click, ".tickets > a.btn-point:not(.event-list a), div.content > a.btn-point:not(.event-list a)"));
        }
        if path.contains("/events/") {
            rules.push(rule(ComingSoon, "body").inspect("cs:kktix-event"));
        }
        return steps(rules);
    }
    Plan::Idle
}

#[cfg(test)]
mod tests {
    use super::*;

    fn button(text: &str) -> Row {
        Row {
            button: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn prefer_computer_in_either_order() {
        for labels in [["電腦選位", "自行選位"], ["自行選位", "電腦選位"]] {
            let rows = labels.map(button);
            assert_eq!(next_button(&rows).unwrap().button, "電腦選位");
        }
        let rows = [button("下 一 步"), button("電腦配位")];
        assert_eq!(next_button(&rows).unwrap().button, "電腦配位");
    }

    #[test]
    fn wait_when_computer_choice_unavailable() {
        for label in ["自行選位", "查詢空位中", "請稍候", "取消", "處理中"] {
            assert!(next_button(&[button(label)]).is_none());
        }
        let mut rows = [button("自行選位"), button("電腦選位")];
        rows[1].disabled = true;
        assert!(next_button(&rows).is_none());
    }

    #[test]
    fn pick_captcha_answer_advances_on_fresh_error_and_cooldown() {
        let answers = vec!["A".to_string(), "B".to_string(), "C".to_string()];
        let mut state = KktixCaptchaState::default();
        let t0 = Instant::now();
        assert_eq!(
            pick_captcha_answer(&answers, &mut state, false, t0, false),
            ("A".to_string(), false)
        );
        state.pending = Some(KktixPendingAnswer {
            answer: "A".to_string(),
            sent_at: t0,
            sends: 1,
            had_error_before: false,
        });
        // No error yet within cooldown -> wait
        assert_eq!(
            pick_captcha_answer(&answers, &mut state, false, t0 + Duration::from_millis(500), false),
            ("A".to_string(), true)
        );
        // Fresh error appears -> advance immediately to B
        assert_eq!(
            pick_captcha_answer(&answers, &mut state, true, t0 + Duration::from_millis(600), false),
            ("B".to_string(), false)
        );
        assert_eq!(state.fail_list, vec!["A".to_string()]);
        // Simulate B sent while error class was still present from A
        let t1 = t0 + Duration::from_millis(700);
        state.pending = Some(KktixPendingAnswer {
            answer: "B".to_string(),
            sent_at: t1,
            sends: 1,
            had_error_before: true,
        });
        // Within cooldown when error was already present -> wait so stale error does not reject B
        assert_eq!(
            pick_captcha_answer(&answers, &mut state, true, t1 + Duration::from_millis(500), false),
            ("B".to_string(), true)
        );
        // After cooldown with error still present -> advance to C
        assert_eq!(
            pick_captcha_answer(&answers, &mut state, true, t1 + Duration::from_secs(3), false),
            ("C".to_string(), false)
        );
        assert_eq!(state.fail_list, vec!["A".to_string(), "B".to_string()]);
    }
}
