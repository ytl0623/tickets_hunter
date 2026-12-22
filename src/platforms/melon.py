#encoding=utf-8
"""
Melon Ticket Global (tkglobal.melon.com) platform module.

Flow:
  Step 1  performance/index.htm
          -> select date  (#list_date > li.item_date)
          -> select time  (#list_time > li.item_time)
          -> click Get Tickets (button.reservationBtn) with a TRUSTED CDP click
  Step 2  reservation/popup/onestop.htm -> iframe #oneStopFrame
          #certification    : auto-fill security code with OCR when enabled,
                              otherwise wait for manual input
          stepBlock / Seat  : expand grades (#divGradeSummary), pick block
                              (area_keyword / mode / keyword_exclude), pick
                              available seats on ezCusPaper (adjacent-aware),
                              press Seat Selection Completed (#nextTicketSelection)
          stepTicket        : set quantity (with lower-count fallback), press Next
          stepDelivery/Pay  : mobile (contact.phone), International Credit Card + VISA,
                              agree to all terms, then Checkout (opt-in)
          -> STOP at the payment gateway. Card details stay with the user.

Five findings drive this design. Each one cost a debugging session; none of
them should be "simplified" away:

1. element.click() on Get Tickets dispatches an untrusted event and grants no
   user activation, so Melon's handler runs but its window.open is refused --
   the click reports success and nothing happens. Only CDP input works there.
2. onestop.htm is an empty shell; every booking control lives inside
   #oneStopFrame (same origin). A document-level query finds nothing at all.
3. That iframe starts at about:blank, where readyState is already "complete".
   Readiness must be judged by the frame URL, not readyState, or the first
   probe latches onto an empty document and never runs again.
4. onestop.htm calls alert() for login / sales-period / service errors. A
   native alert freezes JS, so every tab.evaluate times out and the main loop
   goes blind. The dialog handler is mandatory, not a nicety.
5. The iframe keeps its stepTicket URL until the POST completes, so a submit
   button with no cooldown gets pressed dozens of times per second by the 50ms
   main loop. That earned a 403 from Melon's WAF. Every submitting click in
   this module goes through _submit_once().

Seat selection is not automated: the observed products (flplanTypeCode=DR0003)
submit straight to stepTicket with no seat step. DR0001 / DR0002 products open
stepSeat / stepBlock, whose DOM has not been captured -- the module stops and
says so rather than guessing at selectors.

Dependency: util.py, nodriver_common.py (no cross-platform imports)
"""

import asyncio
import base64
import hashlib
import io
import json
import random
import re
import time

from zendriver import cdp

import util
from nodriver_common import (
    CONST_NATIVE_INPUT_SETTER_JS,
    asyncio_sleep_with_pause_check,
    cdp_click_at,
    check_and_handle_pause,
    check_and_handle_quit,
    create_ocr_for_platform,
    nodriver_get_live_page_target_ids,
    play_sound_while_ordering,
    send_discord_notification,
    send_telegram_notification,
)

__all__ = [
    "nodriver_melon_main",
    "is_melon_url",
    "is_melon_booking_url",
]


# ===== Constants =====

CONST_MELON_PLATFORM_NAME = "Melon Ticket"
CONST_MELON_PERFORMANCE_PATH = "/performance/index.htm"

CONST_MELON_BOOKING_URL_HINTS = (
    "/reservation/popup/",
    "onestop",
    "stepticket",
    "stepdelvy",
    "stepdelivery",
    "steppay",
    "stepseat",
    "stepblock",
    "stepfinish",
)

CONST_MELON_SOLD_OUT_KEYWORDS = [
    "No Tickets", "No Ticket", "Sold Out", "sold out",
    "매진", "売り切れ", "售罄", "已售完",
]

# Button / option labels. English first (the module drives langCd=EN); other
# locales kept so a user who switches language is not silently unsupported.
CONST_MELON_NEXT_TEXTS = ["Next", "다음", "次へ", "下一步"]
CONST_MELON_CHECKOUT_TEXTS = ["Checkout", "Check out", "결제하기", "決済"]
CONST_MELON_PAYMENT_TEXTS = ["International Credit Card", "해외 신용카드",
                             "海外クレジットカード"]
CONST_MELON_CARD_TEXTS = ["VISA", "Visa", "비자"]
CONST_MELON_AGREE_ALL_TEXTS = ["Agreed to all terms", "Agree to all terms",
                               "Agree to all", "전체 동의", "모두 동의"]
# Default behavior for the delivery-page Checkout button (advances to the
# external 3DS payment gateway where the user completes payment manually).
CONST_MELON_AUTO_CHECKOUT = True
# Max horizontal center-to-center distance (px) for two 11x11px seats in the
# same row on ezCusPaper to count as adjacent (excludes aisles and taken gaps).
CONST_MELON_SEAT_ADJACENT_MAX_DX = 24.0
# Melon's security code captcha is 6 alphanumeric characters. OCR answers with
# another length are treated as a misread and reloaded.
CONST_MELON_CAPTCHA_LENGTH = 6
CONST_MELON_CAPTCHA_MAX_ATTEMPTS = 6
CONST_MELON_CAPTCHA_LOAD_TIMEOUT = 3.0
CONST_MELON_CAPTCHA_SUBMIT_TIMEOUT = 4.0
CONST_MELON_CAPTCHA_RELOAD_TIMEOUT = 3.0
# In-page waits (seconds) for the checkCaptcha.json verdict and for the next
# image after #btnReload. Past them the tick-driven fallback keeps watching
# until CONST_MELON_CAPTCHA_SUBMIT_TIMEOUT / CONST_MELON_CAPTCHA_RELOAD_TIMEOUT.
CONST_MELON_CAPTCHA_SUBMIT_WAIT = 2.0
CONST_MELON_CAPTCHA_RELOAD_WAIT = 1.5
# Extra Python-side allowance on top of an in-page wait for the CDP round trip.
CONST_MELON_CAPTCHA_EVAL_GRACE = 1.0
# In-page MutationObserver wait caps (seconds) for AJAX / iframe transitions.
CONST_MELON_PERF_REFRESH_WAIT = 1.5
CONST_MELON_FRAME_READY_WAIT = 1.5
CONST_MELON_SEAT_READY_WAIT = 1.5
CONST_MELON_GRADE_EXPAND_WAIT = 1.5
CONST_MELON_BLOCK_OPEN_WAIT = 2.5

# Throttle intervals (seconds)
CONST_MELON_RESERVE_CLICK_INTERVAL = 3.0
CONST_MELON_LOG_INTERVAL = 5.0
CONST_MELON_LOGIN_WAIT_SLICE = 5.0
CONST_MELON_MIN_RELOAD_INTERVAL = 3.0
# No booking window within this window means the Get Tickets click did not
# take; retry rather than idling forever, but slowly (netfunnel queue).
CONST_MELON_RESERVE_RETRY_AFTER = 30.0
# How long to wait for a form submission to navigate before reporting it stuck.
CONST_MELON_SUBMIT_COOLDOWN = 8.0
# How long after that before saying so again.
CONST_MELON_STUCK_LOG_INTERVAL = 15.0

# Module-level state (cleared when the user switches to another prodId)
_state = {}


# ===== URL helpers =====

def is_melon_url(url):
    return "melon.com" in (url or "").lower()


def is_melon_performance_url(url):
    return CONST_MELON_PERFORMANCE_PATH in (url or "").lower()


def is_melon_booking_url(url):
    url_lower = (url or "").lower()
    if not is_melon_url(url_lower):
        return False
    if is_melon_performance_url(url_lower):
        return False
    return any(hint in url_lower for hint in CONST_MELON_BOOKING_URL_HINTS)


def _is_melon_login_url(url):
    url_lower = (url or "").lower()
    return "gmember.melon.com" in url_lower or "gaccounts.melon.com" in url_lower


def _throttled(key, interval):
    """True when the caller should act (and marks the timestamp)."""
    now = time.time()
    if now - _state.get(key, 0) < interval:
        return False
    _state[key] = now
    return True


def _reset_state_for_product(url):
    """Clear per-run latches when the user switches to another event."""
    prod_id = ""
    if "prodId=" in (url or ""):
        prod_id = url.split("prodId=")[-1].split("&")[0]
    if not prod_id or _state.get("prod_id") == prod_id:
        return
    _state.clear()
    _state["prod_id"] = prod_id


def _get_melon_reload_interval(config_dict):
    """Return throttled reload interval in seconds, or None when reload is disabled."""
    raw = util.get_reload_interval(config_dict, default=5)
    if isinstance(raw, bool) or not isinstance(raw, (int, float)) or raw <= 0:
        return None
    return max(float(raw), CONST_MELON_MIN_RELOAD_INTERVAL)


# ===== Stage 12: Alert handling =====

async def _register_alert_handler(tab, config_dict):
    """Dismiss Melon's alert() dialogs per tab and surface their text.

    Tracked on the tab object (not _state) so both the performance tab and the
    booking popup tab receive their own handler, and product switches do not
    register duplicate handlers on the same tab.
    """
    if getattr(tab, "_melon_alert_handler_registered", False):
        return
    debug = util.create_debug_logger(config_dict)

    async def handle_melon_alert(event):
        message = getattr(event, "message", "")
        print(f"[MELON ALERT] {message}")
        _state["last_alert"] = message
        _state["last_alert_time"] = time.time()
        for _ in range(3):
            try:
                await tab.send(cdp.page.handle_java_script_dialog(accept=True))
                return
            except Exception as exc:
                text = str(exc)
                if "No dialog is showing" in text or "-32602" in text:
                    return
                await asyncio.sleep(0.1)

    try:
        tab.add_handler(cdp.page.JavascriptDialogOpening, handle_melon_alert)
        # Ensure Page domain events are active on newly opened popup tabs too.
        await tab.send(cdp.page.enable())
        setattr(tab, "_melon_alert_handler_registered", True)
        debug.log("[MELON ALERT] handler registered")
    except Exception as exc:
        debug.log(f"[MELON ALERT] handler register failed: {exc}")


# ===== Stage 2: Manual login wait =====

async def _wait_for_manual_login(tab, config_dict):
    """Suspend rapid polling while the user finishes Melon login.

    Uses CDP FrameNavigated for instant wake-up, capped per call so the main
    loop keeps updating its heartbeat, hot-reloading config, and responding
    to stop/pause controls.
    """
    login_event = getattr(tab, "_melon_login_event", None)
    if login_event is None:
        login_event = asyncio.Event()

        async def handle_navigation(event):
            frame = getattr(event, "frame", None)
            # Only top-level navigation proves the login flow finished.
            if frame and getattr(frame, "parent_id", None) is None:
                if not _is_melon_login_url(getattr(frame, "url", "")):
                    login_event.set()

        try:
            tab.add_handler(cdp.page.FrameNavigated, handle_navigation)
            await tab.send(cdp.page.enable())
            setattr(tab, "_melon_login_event", login_event)
        except Exception as exc:
            util.create_debug_logger(config_dict).log(
                f"[MELON LOGIN] handler setup failed: {exc}"
            )

    login_event.clear()
    current_url = str(getattr(getattr(tab, "target", None), "url", "") or "")
    if not _is_melon_login_url(current_url):
        _state.pop("login_waiting", None)
        return

    if not _state.get("login_waiting"):
        _state["login_waiting"] = True
        print("[MELON] 目前在 Melon 登入頁，請手動登入；登入完成後會自動繼續")

    deadline = time.time() + CONST_MELON_LOGIN_WAIT_SLICE
    while time.time() < deadline:
        if await check_and_handle_quit(config_dict) or await check_and_handle_pause(config_dict):
            return
        try:
            await asyncio.wait_for(login_event.wait(), timeout=1.0)
            _state.pop("login_waiting", None)
            print("[MELON] 偵測到登入完成，繼續執行")
            return
        except asyncio.TimeoutError:
            live_url = str(getattr(getattr(tab, "target", None), "url", "") or "")
            if not _is_melon_login_url(live_url):
                _state.pop("login_waiting", None)
                print("[MELON] 偵測到登入完成，繼續執行")
                return


# ===== Keyword matching =====

def _parse_keyword_array(keyword_str):
    """settings syntax: "a","b"  or  ["a","b"],"c"  (AND inside a list)."""
    keyword_str = (keyword_str or "").strip()
    if not keyword_str:
        return []
    try:
        parsed = json.loads("[" + keyword_str + "]")
        if isinstance(parsed, list):
            return parsed
    except Exception:
        pass
    return [keyword_str]


def _is_match(text, keyword_item):
    normalized = re.sub(r"\s+", " ", text)
    if isinstance(keyword_item, list):
        return all(re.sub(r"\s+", " ", str(k)) in normalized for k in keyword_item)
    return re.sub(r"\s+", " ", str(keyword_item)) in normalized


def _pick_index(rows, keyword_str, mode, fallback, config_dict, debug, label):
    """Stage 4: index of the row to click, or None.

    Keyword groups are checked in priority order (first hit wins), matching the
    KKTIX date-selection semantics so users only learn one keyword syntax.
    """
    candidates = []
    for row in rows:
        if not row.get("selectable"):
            continue
        row_text = str(row.get("text") or "").strip()
        # Guard against empty string before calling keyword_exclude helper.
        if row_text and util.reset_row_text_if_match_keyword_exclude(config_dict, row_text):
            continue
        candidates.append(row["index"])

    if not candidates:
        debug.log(f"[MELON {label}] no selectable row ({len(rows)} total)")
        return None

    keyword_array = _parse_keyword_array(keyword_str)
    if keyword_array:
        for order, keyword_item in enumerate(keyword_array):
            matched = [i for i in candidates if _is_match(rows[i]["text"], keyword_item)]
            if matched:
                target = util.get_target_item_from_matched_list(matched, mode)
                debug.log(
                    f"[MELON {label}] keyword #{order + 1} {keyword_item!r} "
                    f"matched: {rows[target]['text'][:60]}"
                )
                return target
        if not fallback:
            debug.log(f"[MELON {label}] no keyword matched and fallback is off")
            return None
        debug.log(f"[MELON {label}] no keyword matched, falling back to mode='{mode}'")

    target = util.get_target_item_from_matched_list(candidates, mode)
    debug.log(f"[MELON {label}] selected: {rows[target]['text'][:60]}")
    return target


# ===== Shared in-page wait & async CDP eval =====

# Resolve with the first truthy check() result, or null after timeoutMs.
# MutationObserver reacts as soon as Melon's JS updates the DOM; the 25ms poll
# covers changes it cannot see (computed style, img.complete, frameWin.paysync).
CONST_MELON_WAIT_FOR_JS = '''
    const waitFor = (check, timeoutMs, rootDoc) => new Promise((resolve) => {
        let done = false;
        let observer = null;
        let poll = null;
        let timer = null;
        const finish = (value) => {
            if (done) return;
            done = true;
            if (observer) observer.disconnect();
            if (poll) clearInterval(poll);
            if (timer) clearTimeout(timer);
            resolve(value);
        };
        const test = () => {
            let value = null;
            try { value = check(); } catch (e) { value = null; }
            if (value) finish(value);
        };
        test();
        if (done) return;
        try {
            const targetDoc = rootDoc || document;
            const rootEl = targetDoc && targetDoc.documentElement;
            if (rootEl) {
                observer = new MutationObserver(test);
                observer.observe(rootEl, {
                    subtree: true, childList: true, attributes: true, characterData: true
                });
            }
        } catch (e) { observer = null; }
        poll = setInterval(test, 25);
        timer = setTimeout(() => finish(null), timeoutMs);
    });
'''


def _drain_melon_task(task):
    """Retrieve a finished task's exception so asyncio does not warn about it."""
    if not task.cancelled():
        task.exception()


async def _melon_eval_async(tab, js, timeout, config_dict, label, tag="MELON"):
    """Evaluate a (possibly Promise-returning) script with a shielded timeout.

    shield(): a timeout must not cancel zendriver's pending CDP transaction
    (see AGENTS.md and nodriver_common._get_url_probe). Returns the dict the
    script produced, or None on timeout / failure.
    """
    task = asyncio.ensure_future(tab.evaluate(js, await_promise=True))
    task.add_done_callback(_drain_melon_task)
    try:
        result = await asyncio.wait_for(asyncio.shield(task), timeout)
    except asyncio.TimeoutError:
        util.create_debug_logger(config_dict).log(
            f"[{tag}] {label} timed out after {timeout:.1f}s"
        )
        return None
    except Exception as exc:
        util.create_debug_logger(config_dict).log(f"[{tag}] {label} failed: {exc}")
        return None
    return result if isinstance(result, dict) else None


# ===== Stage 3/4: Performance page =====

CONST_MELON_READ_PERF_HELPERS_JS = '''
    const soldOutWords = %s;

    const readRow = (li, idx) => {
        const text = (li.innerText || "").replace(/\\s+/g, " ").trim();
        const btn = li.querySelector("button");
        const disabled = !!(btn && btn.disabled) || li.classList.contains("disabled");
        const soldOut = !!li.querySelector(".sold_color")
            || soldOutWords.some(w => text.indexOf(w) >= 0);
        return {
            index: idx,
            text: text,
            selected: li.classList.contains("on"),
            disabled: disabled,
            soldOut: soldOut,
            selectable: !disabled && !soldOut && text.length > 0
        };
    };

    const readList = (sel) =>
        Array.from(document.querySelectorAll(sel)).map(readRow);

    const readPerfState = () => {
        const authPopup = document.querySelector("#authpopup");
        let authVisible = false;
        if (authPopup) {
            const st = window.getComputedStyle(authPopup);
            authVisible = st.display !== "none" && st.visibility !== "hidden";
        }
        const waitingEl = document.querySelector("#pop_waiting");
        const waitingVisible = !!(waitingEl && window.getComputedStyle(waitingEl).display !== "none");
        return {
            dates: readList("#list_date > li"),
            times: readList("#list_time > li"),
            grades: Array.from(document.querySelectorAll("#list_seat > li")).map(
                (li, idx) => ({
                    index: idx,
                    text: (li.innerText || "").replace(/\\s+/g, " ").trim()
                })
            ),
            hasReserveBtn: !!document.querySelector("button.reservationBtn"),
            authPopupVisible: authVisible,
            waitingVisible: waitingVisible
        };
    };
''' % json.dumps(CONST_MELON_SOLD_OUT_KEYWORDS)

CONST_MELON_READ_PERFORMANCE_JS = '''
(() => {
    __PERF_HELPERS__
    return readPerfState();
})()
'''.replace("__PERF_HELPERS__", CONST_MELON_READ_PERF_HELPERS_JS)


CONST_MELON_CLICK_ROW_AND_WAIT_JS = '''
(async () => {
    __WAIT_FOR__
    __PERF_HELPERS__
    const listSel = __LIST_SEL__;
    const index = __INDEX__;
    const waitKind = __WAIT_KIND__;
    const waitMs = __WAIT_MS__;
    const items = document.querySelectorAll(listSel);
    const li = items[index];
    if (!li) { return { clicked: false, reason: "index-out-of-range" }; }
    const target = li.querySelector("button") || li;
    if (target.disabled) { return { clicked: false, reason: "disabled" }; }

    const listText = (sel) => Array.from(document.querySelectorAll(sel))
        .map(el => (el.innerText || "").replace(/\\s+/g, " ").trim())
        .filter(Boolean)
        .join("|");
    const prevFirstTime = document.querySelector("#list_time > li");
    const prevTimesText = listText("#list_time > li");
    const prevFirstGrade = document.querySelector("#list_seat > li");
    const prevGradesText = listText("#list_seat > li");

    try { target.scrollIntoView({ behavior: "instant", block: "center" }); } catch (e) {}
    target.click();

    await waitFor(() => {
        const curLi = document.querySelectorAll(listSel)[index];
        const isSelected = !!(curLi && curLi.classList.contains("on"));
        if (!isSelected) return null;
        if (waitKind === "date") {
            const curFirst = document.querySelector("#list_time > li");
            const curText = listText("#list_time > li");
            if (!curText) return null;
            if (!prevFirstTime || curFirst !== prevFirstTime || curText !== prevTimesText) {
                return true;
            }
            return null;
        }
        const curFirstG = document.querySelector("#list_seat > li");
        const curTextG = listText("#list_seat > li");
        if (curTextG && (!prevFirstGrade || curFirstG !== prevFirstGrade || curTextG !== prevGradesText)) {
            return true;
        }
        const reserveBtn = document.querySelector("button.reservationBtn");
        if (!prevFirstGrade && reserveBtn && !reserveBtn.disabled) {
            return true;
        }
        return null;
    }, waitMs, document);

    return {
        clicked: true,
        text: (li.innerText || "").replace(/\\s+/g, " ").trim(),
        state: readPerfState()
    };
})()
'''.replace("__WAIT_FOR__", CONST_MELON_WAIT_FOR_JS).replace("__PERF_HELPERS__", CONST_MELON_READ_PERF_HELPERS_JS)


CONST_MELON_RESERVE_RECT_JS = '''
(async () => {
    const btn = document.querySelector('button.reservationBtn');
    if (!btn) { return { ok: false, reason: 'not-found' }; }
    if (btn.disabled) { return { ok: false, reason: 'disabled' }; }

    let r = btn.getBoundingClientRect();
    const inView = r.width > 0 && r.height > 0
        && r.top >= 0 && r.left >= 0
        && r.bottom <= window.innerHeight && r.right <= window.innerWidth;
    if (!inView) {
        try { btn.scrollIntoView({ behavior: 'instant', block: 'center' }); } catch (e) {}
        await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
        r = btn.getBoundingClientRect();
    }
    if (r.width <= 0 || r.height <= 0) { return { ok: false, reason: 'zero-size' }; }

    const cx = r.x + r.width / 2;
    const cy = r.y + r.height / 2;

    // A CDP click lands on whatever is topmost at (cx, cy); an overlay would
    // silently swallow it.
    const top = document.elementFromPoint(cx, cy);
    const covered = !(top && (btn === top || btn.contains(top) || top.contains(btn)));

    return { ok: true, x: cx, y: cy, covered: covered };
})()
'''


async def _read_performance_state(tab, config_dict):
    debug = util.create_debug_logger(config_dict)
    try:
        state = await tab.evaluate(CONST_MELON_READ_PERFORMANCE_JS)
        if isinstance(state, dict) and "dates" in state:
            return state
        debug.log(f"[MELON] unexpected page state: {type(state).__name__}")
    except Exception as exc:
        debug.log(f"[MELON] read page state failed: {exc}")
    return None


async def _click_row_and_wait(tab, list_selector, index, wait_kind, config_dict, label):
    """Click a date/time row and wait in-page for Melon's AJAX list refresh."""
    debug = util.create_debug_logger(config_dict)
    js = (
        CONST_MELON_CLICK_ROW_AND_WAIT_JS
        .replace("__LIST_SEL__", json.dumps(list_selector))
        .replace("__INDEX__", str(int(index)))
        .replace("__WAIT_KIND__", json.dumps(wait_kind))
        .replace("__WAIT_MS__", str(int(CONST_MELON_PERF_REFRESH_WAIT * 1000)))
    )
    result = await _melon_eval_async(
        tab, js, CONST_MELON_PERF_REFRESH_WAIT + CONST_MELON_CAPTCHA_EVAL_GRACE,
        config_dict, f"click-{wait_kind}", tag=f"MELON {label}",
    )
    if not (isinstance(result, dict) and result.get("clicked")):
        reason = result.get("reason", "unknown") if isinstance(result, dict) else "unknown"
        debug.log(f"[MELON {label}] click failed at index {index}: {reason}")
        return None
    debug.log(f"[MELON {label}] clicked: {result.get('text', '')[:60]}")
    state = result.get("state")
    if isinstance(state, dict) and "dates" in state:
        return state
    return await _read_performance_state(tab, config_dict)


async def _click_reserve_button(tab, config_dict):
    """Click Get Tickets with a real CDP mouse event (see module docstring)."""
    debug = util.create_debug_logger(config_dict)

    rect = await _melon_eval_async(
        tab, CONST_MELON_RESERVE_RECT_JS, 1.5, config_dict, "locate-reserve", tag="MELON RESERVE"
    )
    if not (isinstance(rect, dict) and rect.get("ok")):
        reason = rect.get("reason", "unknown") if isinstance(rect, dict) else "no-result"
        debug.log(f"[MELON RESERVE] cannot locate button: {reason}")
        return False

    if rect.get("covered"):
        debug.log("[MELON RESERVE] button is covered by another element")
        return False

    x, y = float(rect["x"]), float(rect["y"])
    debug.log(f"[MELON RESERVE] CDP click at ({x:.0f}, {y:.0f})")
    try:
        await cdp_click_at(tab, x, y)
        return True
    except Exception as exc:
        debug.log(f"[MELON RESERVE] CDP click failed: {exc}")
        return False


async def _reload_performance_throttled(tab, key, reason, config_dict):
    """Stage 3: reload performance page at the configured interval."""
    interval = _get_melon_reload_interval(config_dict)
    if interval is None:
        return
    if _throttled(key, interval):
        util.create_debug_logger(config_dict).log(f"[MELON] {reason}, reloading page")
        try:
            await tab.reload()
        except Exception:
            pass


async def nodriver_melon_date_auto_select(tab, page, config_dict, pick_debug):
    """Stage 4: select matching date and time on the Melon performance page.

    Returns updated page state dict when both date and time are ready,
    or None when the caller should return and wait for the next loop tick.
    """
    debug = util.create_debug_logger(config_dict)
    dates = page.get("dates", [])
    times = page.get("times", [])
    date_cfg = config_dict.get("date_auto_select", {})

    if not date_cfg.get("enable", True):
        if any(d.get("selected") for d in dates) and any(t.get("selected") for t in times):
            return page
        return None

    date_index = _pick_index(
        dates,
        date_cfg.get("date_keyword", ""),
        date_cfg.get("mode", "from top to bottom"),
        config_dict.get("date_auto_fallback", False),
        config_dict, pick_debug, "DATE",
    )
    if date_index is None:
        if not any(d.get("selectable") for d in dates):
            await _reload_performance_throttled(
                tab, "reload_sold_out_dates", "all dates sold out", config_dict
            )
        return None

    if not dates[date_index].get("selected"):
        page = await _click_row_and_wait(
            tab, "#list_date > li", date_index, "date", config_dict, "DATE"
        )
        if page is None:
            return None
        times = page.get("times", [])

    if not times:
        debug.log("[MELON TIME] time list not rendered yet")
        return None

    # Times reuse date_keyword: users write "Sep 04","06:00 PM" in one field and
    # a non-matching group falls through. Fallback is forced on because a session
    # always needs a time; strict mode would deadlock when only a date is given.
    time_index = _pick_index(
        times,
        date_cfg.get("date_keyword", ""),
        date_cfg.get("mode", "from top to bottom"),
        True,
        config_dict, pick_debug, "TIME",
    )
    if time_index is None:
        if not any(t.get("selectable") for t in times):
            await _reload_performance_throttled(
                tab, "reload_sold_out_times", "all times sold out", config_dict
            )
        return None

    if not times[time_index].get("selected"):
        page = await _click_row_and_wait(
            tab, "#list_time > li", time_index, "time", config_dict, "TIME"
        )
        if page is None:
            return None

    return page


async def nodriver_melon_performance_main(tab, url, config_dict):
    """Step 1: date -> time -> Get Tickets."""
    if await check_and_handle_pause(config_dict):
        return

    debug = util.create_debug_logger(config_dict)
    await _register_alert_handler(tab, config_dict)

    # While waiting for the popup window after Get Tickets, skip redundant
    # date/time selection so the main loop stays focused on popup discovery.
    if _state.get("reserve_clicked"):
        elapsed = time.time() - _state.get("reserve_clicked_time", 0)
        if elapsed < CONST_MELON_RESERVE_RETRY_AFTER:
            if _throttled("log_waiting_popup", CONST_MELON_LOG_INTERVAL):
                print(f"[MELON] 已送出訂票請求，等待訂票視窗... ({elapsed:.0f}s)")
            return
        # Melon queues through netfunnel, so re-clicking restarts the queue.
        # Only retry once the popup has clearly failed to appear.
        debug.log(f"[MELON RESERVE] no booking window after {elapsed:.0f}s, retrying")
        _state["reserve_clicked"] = False

    page = await _read_performance_state(tab, config_dict)
    if page is None:
        return

    # The main loop spins every 50ms; suppress repetitive selection logs when
    # the date/time lists have not changed.
    fingerprint = (
        tuple(d.get("text", "") + str(d.get("selected")) for d in page.get("dates", [])),
        tuple(t.get("text", "") + str(t.get("selected")) for t in page.get("times", [])),
    )
    quiet = (fingerprint == _state.get("page_fingerprint"))
    _state["page_fingerprint"] = fingerprint
    pick_debug = util.create_debug_logger(enabled=False) if quiet else debug

    if page.get("waitingVisible"):
        if _throttled("log_waiting", CONST_MELON_LOG_INTERVAL):
            print("[MELON] 排隊中 (netfunnel)，等待進入訂票頁...")
        return

    if page.get("authPopupVisible"):
        if _throttled("log_auth", CONST_MELON_LOG_INTERVAL):
            print("[MELON] 偵測到會員驗證彈窗，請手動完成驗證")
        return

    if not page.get("dates"):
        await _reload_performance_throttled(
            tab, "reload_no_date", "no date list", config_dict
        )
        return

    page = await nodriver_melon_date_auto_select(tab, page, config_dict, pick_debug)
    if page is None:
        return

    # All grades sold out -> reload instead of opening a dead popup.
    grades = page.get("grades", [])
    if grades:
        all_sold = all(
            any(w in g.get("text", "") for w in CONST_MELON_SOLD_OUT_KEYWORDS)
            for g in grades
        )
        if all_sold:
            await _reload_performance_throttled(
                tab, "reload_sold_out", "all grades sold out", config_dict
            )
            return

    # Stage 4/10: click Get Tickets via trusted CDP mouse event.
    if not page.get("hasReserveBtn"):
        debug.log("[MELON] reservation button not found")
        return

    if not _throttled("reserve_click", CONST_MELON_RESERVE_CLICK_INTERVAL):
        return

    if await _click_reserve_button(tab, config_dict):
        _state["reserve_clicked"] = True
        _state["reserve_clicked_time"] = time.time()
        print("[MELON] 已點擊 Get Tickets，等待訂票視窗...")
        play_sound_cfg = config_dict.get("advanced", {}).get("play_sound", {})
        if play_sound_cfg.get("ticket") and not _state.get("played_sound_ticket"):
            play_sound_while_ordering(config_dict)
            _state["played_sound_ticket"] = True
        send_discord_notification(config_dict, "ticket", CONST_MELON_PLATFORM_NAME)
        send_telegram_notification(config_dict, "ticket", CONST_MELON_PLATFORM_NAME)


# ===== Booking window discovery =====

async def _find_booking_tab(tab, config_dict):
    """Find the booking popup window Melon opened after Get Tickets.

    Prefers tabs matching is_melon_booking_url(), and only falls back to other
    non-performance melon.com tabs once Get Tickets has been clicked so stray
    browser tabs (settings UI, chrome://, other sites) are never hijacked.
    """
    debug = util.create_debug_logger(config_dict)
    browser = getattr(tab, "browser", None)
    if browser is None:
        return None
    try:
        update_targets = getattr(browser, "update_targets", None)
        if update_targets:
            await update_targets()
    except Exception:
        pass

    current_url = str(getattr(getattr(tab, "target", None), "url", "") or "")
    live_page_ids = await nodriver_get_live_page_target_ids(browser)
    seen = []
    fallback_candidate = None
    try:
        for candidate in (getattr(browser, "tabs", None) or []):
            candidate_id = getattr(getattr(candidate, "target", None), "target_id", None)
            if live_page_ids is not None and candidate_id not in live_page_ids:
                continue
            candidate_url = str(getattr(getattr(candidate, "target", None), "url", "") or "")
            seen.append(candidate_url)
            if not candidate_url or not candidate_url.lower().startswith(("http://", "https://")):
                continue
            if candidate_url == current_url:
                continue
            if _is_melon_login_url(candidate_url):
                if _throttled("log_login_popup", CONST_MELON_LOG_INTERVAL):
                    print("[MELON] 開啟了登入視窗，請先完成登入")
                continue
            if is_melon_booking_url(candidate_url):
                debug.log(f"[MELON] booking window found: {candidate_url}")
                return candidate
            if (
                _state.get("reserve_clicked")
                and is_melon_url(candidate_url)
                and not is_melon_performance_url(candidate_url)
                and fallback_candidate is None
            ):
                fallback_candidate = candidate
    except Exception as exc:
        debug.log(f"[MELON] window lookup failed: {exc}")

    if fallback_candidate is not None:
        fb_url = str(getattr(getattr(fallback_candidate, "target", None), "url", "") or "")
        debug.log(f"[MELON] booking window found (fallback): {fb_url}")
        return fallback_candidate

    if _state.get("reserve_clicked") and _throttled("log_targets", CONST_MELON_LOG_INTERVAL):
        debug.log(f"[MELON DIAG] open targets ({len(seen)}): {seen}")
    return None


# ===== iframe access =====

# onestop.htm is an empty shell. Every booking control lives in the iframe,
# which is same-origin, so contentDocument works. All booking queries must go
# through this wrapper or they search the shell and silently find nothing.
# __INNER__ is replaced textually (not %-formatted) so inner JS may contain %.
CONST_MELON_IFRAME_WRAP = '''
(() => {
    const frame = document.getElementById('oneStopFrame');
    if (!frame) { return { ok: false, reason: 'no-iframe' }; }
    let win = null;
    let doc = null;
    try {
        win = frame.contentWindow;
        doc = frame.contentDocument || (win && win.document);
    } catch (e) {
        return { ok: false, reason: 'cross-origin: ' + e };
    }
    if (!doc || !doc.body) { return { ok: false, reason: 'no-document' }; }
    if (doc.readyState === 'loading') { return { ok: false, reason: 'loading' }; }
    try {
        return { ok: true, data: ((document, frameWin) => { __INNER__ })(doc, win) };
    } catch (e) {
        return { ok: false, reason: 'inner-threw: ' + e };
    }
})()
'''

CONST_MELON_IFRAME_ASYNC_WRAP = '''
(async () => {
    const frame = document.getElementById('oneStopFrame');
    if (!frame) { return { ok: false, reason: 'no-iframe' }; }
    let win = null;
    let doc = null;
    try {
        win = frame.contentWindow;
        doc = frame.contentDocument || (win && win.document);
    } catch (e) {
        return { ok: false, reason: 'cross-origin: ' + e };
    }
    if (!doc || !doc.body) { return { ok: false, reason: 'no-document' }; }
    if (doc.readyState === 'loading') { return { ok: false, reason: 'loading' }; }
    try {
        const data = await (async (document, frameWin) => { __INNER__ })(doc, win);
        return { ok: true, data: data };
    } catch (e) {
        return { ok: false, reason: 'inner-threw: ' + e };
    }
})()
'''

# ===== Stage 7: security code captcha (#certification on onestop.htm) =====
#
# CaptchaUtils.js owns this modal: #captchaImg carries a data:image/png;base64
# image, #captchaEncStr the server token, #label-for-captcha the answer input,
# #btnComplete submits via /reservation/ajax/checkCaptcha.json and #btnReload
# fetches a fresh image. A wrong answer only shows #errorMessage; it does not
# reload the image, so retries must click #btnReload themselves.
#
# Speed: the server round trips (checkCaptcha.json, reload) dominate, so the
# page waits for their results itself (MutationObserver + short poll) inside a
# single awaited evaluate, instead of the main loop re-reading the DOM every
# tick. One call can fill, submit, see the rejection, reload and hand the fresh
# image straight back to OCR. When an in-page wait runs out, the tick-driven
# fallback below (captcha_submitted_* / captcha_reload_*) takes over.

CONST_MELON_CAPTCHA_HELPERS_JS = '''
    const isShown = (el) => {
        if (!el) return false;
        const st = window.getComputedStyle(el);
        return st.display !== 'none' && st.visibility !== 'hidden';
    };
    const certVisible = () => isShown(document.getElementById('certification'));
    const readError = () => {
        const errEl = document.getElementById('errorMessage');
        if (!isShown(errEl)) return '';
        return (errEl.innerText || errEl.textContent || '').replace(/\\s+/g, ' ').trim();
    };
    const imageKey = () => {
        const img = document.getElementById('captchaImg');
        const tokenEl = document.getElementById('captchaEncStr');
        return (img ? (img.getAttribute('src') || '') : '') + '|'
            + (tokenEl ? String(tokenEl.value || '') : '');
    };
    const imageReady = () => {
        const img = document.getElementById('captchaImg');
        if (!img) return false;
        const src = img.getAttribute('src') || '';
        if (src.startsWith('data:image')) return true;
        return !!src && img.complete && img.naturalWidth > 0;
    };
    const controlsReady = () => imageReady()
        && !!document.getElementById('label-for-captcha')
        && !!document.getElementById('btnComplete');
    const readState = () => {
        if (!certVisible()) return { visible: false };
        const img = document.getElementById('captchaImg');
        let src = '';
        if (img) {
            src = img.getAttribute('src') || img.src || '';
            if (src && !src.startsWith('data:image') && img.complete && img.naturalWidth > 0) {
                try {
                    const canvas = document.createElement('canvas');
                    canvas.width = img.naturalWidth;
                    canvas.height = img.naturalHeight;
                    canvas.getContext('2d').drawImage(img, 0, 0);
                    src = canvas.toDataURL('image/png');
                } catch (e) {}
            }
        }
        const input = document.getElementById('label-for-captcha');
        const tokenEl = document.getElementById('captchaEncStr');
        return {
            visible: true,
            src: src,
            encStr: tokenEl ? String(tokenEl.value || '') : '',
            inputValue: input ? String(input.value || '') : '',
            error: readError(),
            hasInput: !!input,
            hasComplete: !!document.getElementById('btnComplete'),
            hasReload: !!document.getElementById('btnReload')
        };
    };
    __WAIT_FOR__
'''.replace("__WAIT_FOR__", CONST_MELON_WAIT_FOR_JS)

# Single-call shell snapshot: checks outer #certification and #oneStopFrame URL.
CONST_MELON_BOOKING_SHELL_JS = '''
(() => {
    __HELPERS__
    if (certVisible()) {
        return { captcha: readState(), frameUrl: '', frameReason: 'captcha' };
    }
    const frame = document.getElementById('oneStopFrame');
    if (!frame) return { captcha: { visible: false }, frameUrl: '', frameReason: 'no-iframe' };
    let doc = null;
    try {
        const win = frame.contentWindow;
        doc = frame.contentDocument || (win && win.document);
    } catch (e) {
        return { captcha: { visible: false }, frameUrl: '', frameReason: 'cross-origin' };
    }
    if (!doc || !doc.body) return { captcha: { visible: false }, frameUrl: '', frameReason: 'no-document' };
    if (doc.readyState === 'loading') return { captcha: { visible: false }, frameUrl: '', frameReason: 'loading' };
    return {
        captcha: { visible: false },
        frameUrl: String((doc.location && doc.location.href) || ''),
        frameReason: ''
    };
})()
'''.replace("__HELPERS__", CONST_MELON_CAPTCHA_HELPERS_JS)

# Wait in-page for #oneStopFrame to finish loading a real http step URL.
CONST_MELON_WAIT_FRAME_READY_JS = '''
(async () => {
    __WAIT_FOR__
    const readFrameUrl = () => {
        const frame = document.getElementById('oneStopFrame');
        if (!frame) return '';
        let doc = null;
        try {
            const win = frame.contentWindow;
            doc = frame.contentDocument || (win && win.document);
        } catch (e) {
            return '';
        }
        if (!doc || !doc.body || doc.readyState === 'loading') return '';
        const href = String((doc.location && doc.location.href) || '');
        return href.startsWith('http') ? href : '';
    };
    const url = await waitFor(readFrameUrl, __WAIT_MS__, document);
    return { frameUrl: url || '' };
})()
'''.replace("__WAIT_FOR__", CONST_MELON_WAIT_FOR_JS)

CONST_MELON_CAPTCHA_STATE_JS = '''
(() => {
    __HELPERS__
    return readState();
})()
'''.replace("__HELPERS__", CONST_MELON_CAPTCHA_HELPERS_JS)

# Wait for the modal image and controls after the modal first appears.
CONST_MELON_CAPTCHA_WAIT_READY_JS = '''
(async () => {
    __HELPERS__
    await waitFor(() => (!certVisible() || controlsReady()) ? true : null, __WAIT_MS__);
    return readState();
})()
'''.replace("__HELPERS__", CONST_MELON_CAPTCHA_HELPERS_JS)

# Click #btnReload and wait for a different, loaded image.
CONST_MELON_CAPTCHA_RELOAD_JS = '''
(async () => {
    __HELPERS__
    const btn = document.getElementById('btnReload');
    if (!btn) return { clicked: false, reason: 'no-button' };
    if (btn.disabled) return { clicked: false, reason: 'disabled' };
    const before = imageKey();
    btn.click();
    const fresh = await waitFor(
        () => (!certVisible() || (imageKey() !== before && imageReady())) ? true : null,
        __WAIT_MS__);
    return { clicked: true, fresh: !!fresh, state: readState() };
})()
'''.replace("__HELPERS__", CONST_MELON_CAPTCHA_HELPERS_JS)

# Fill the answer; with __SUBMIT__ also press #btnComplete and wait for the
# verdict; on a rejection with __RELOAD__ also fetch the next image.
CONST_MELON_CAPTCHA_SOLVE_JS = '''
(async () => {
    __SETTER__
    __HELPERS__
    const answer = __ANSWER__;
    const input = document.getElementById('label-for-captcha');
    if (!input || input.disabled) return { stage: 'fill-failed', reason: 'no-input' };
    const before = imageKey();
    const filled = setNativeInputValue(input, answer);
    if (!(filled && input.value === answer)) {
        return { stage: 'fill-failed', reason: 'not-verified' };
    }
    const errEl = document.getElementById('errorMessage');
    if (errEl) {
        errEl.style.display = 'none';
        errEl.textContent = '';
    }
    if (!__SUBMIT__) return { stage: 'filled' };
    const btn = document.getElementById('btnComplete');
    if (!btn) return { stage: 'submit-failed', reason: 'no-button' };
    if (btn.disabled) return { stage: 'submit-failed', reason: 'disabled' };
    btn.click();
    const outcome = await waitFor(() => {
        if (!certVisible()) return 'passed';
        if (readError()) return 'rejected';
        if (imageKey() !== before && imageReady()) return 'changed';
        return null;
    }, __SUBMIT_WAIT_MS__);
    if (outcome === 'passed') return { stage: 'passed' };
    if (!outcome) return { stage: 'pending' };
    const error = readError();
    if (outcome === 'changed') {
        return { stage: 'rejected', error: error, reloaded: true, fresh: true, state: readState() };
    }
    if (!__RELOAD__) return { stage: 'rejected', error: error, reloaded: false };
    const reloadBtn = document.getElementById('btnReload');
    if (!reloadBtn || reloadBtn.disabled) {
        return { stage: 'rejected', error: error, reloaded: false };
    }
    reloadBtn.click();
    const fresh = await waitFor(
        () => (!certVisible() || (imageKey() !== before && imageReady())) ? true : null,
        __RELOAD_WAIT_MS__);
    return { stage: 'rejected', error: error, reloaded: true, fresh: !!fresh, state: readState() };
})()
'''

_MELON_CAPTCHA_STATE_KEYS = (
    "captcha_appear_at",
    "captcha_attempts",
    "captcha_submitted_at",
    "captcha_submitted_fp",
    "captcha_reload_at",
    "captcha_reload_fp",
    "captcha_filled_fp",
    "captcha_last_answer",
    "captcha_fill_only_logged",
    "captcha_manual_notified",
)


def _clear_melon_captcha_state(keep_notified=False):
    for key in _MELON_CAPTCHA_STATE_KEYS:
        _state.pop(key, None)
    if not keep_notified:
        _state.pop("captcha_notified", None)


def _decode_melon_captcha_image(src):
    """Extract image bytes from the data URI stored in #captchaImg."""
    if not isinstance(src, str):
        return None
    text = src.strip()
    if not text.startswith("data:") or "," not in text:
        return None
    header, payload = text.split(",", 1)
    if "base64" not in header.lower():
        return None
    try:
        return base64.b64decode(payload, validate=False)
    except Exception:
        return None


def _prepare_melon_captcha_image(image_bytes):
    """Composite Melon's transparent captcha PNG onto white before OCR.

    #captchaImg is black-on-transparent RGBA: every RGB pixel is 0 and the
    glyphs live only in the alpha channel. ddddocr calls PIL convert('RGB'),
    which drops alpha and yields an all-black image, so the model returns a
    constant bogus answer. Paste the image onto white using alpha as the mask.

    Returns a PIL image (ddddocr accepts it directly, which skips a PNG
    encode/decode round trip) or the original bytes when no fix is needed.
    """
    try:
        from PIL import Image
        with Image.open(io.BytesIO(image_bytes)) as img:
            has_alpha = "A" in img.getbands() or "transparency" in img.info
            if not has_alpha:
                return image_bytes
            rgba = img.convert("RGBA")
            background = Image.new("RGB", rgba.size, (255, 255, 255))
            background.paste(rgba, mask=rgba.getchannel("A"))
            return background
    except Exception:
        return image_bytes


def _normalize_melon_captcha_answer(raw):
    if raw is None:
        return ""
    return re.sub(r"[^A-Za-z0-9]", "", str(raw)).upper()


def _melon_captcha_fingerprint(src, token):
    digest = hashlib.sha1()
    digest.update(str(src or "").encode("utf-8", "ignore"))
    digest.update(b"|")
    digest.update(str(token or "").encode("utf-8", "ignore"))
    return digest.hexdigest()


def _get_melon_ocr(config_dict, ocr):
    """Return the shared OCR instance or lazily create one for Melon."""
    if ocr is not None:
        return ocr
    if not config_dict.get("ocr_captcha", {}).get("enable", False):
        return None
    cached = _state.get("ocr_instance")
    if cached is not None:
        return cached
    debug = util.create_debug_logger(config_dict)
    try:
        engine = create_ocr_for_platform(config_dict)
        if engine is None:
            import ddddocr
            engine = ddddocr.DdddOcr(show_ad=False, beta=False)
            engine.set_ranges(1)
    except Exception as exc:
        debug.log(f"[MELON OCR] init failed: {exc}")
        return None
    _state["ocr_instance"] = engine
    return engine


def _melon_ocr_captcha(ocr_engine, image_bytes, debug):
    """Run OCR on the captcha image and return the normalized answer."""
    ocr_start = time.time()
    ocr_image = _prepare_melon_captcha_image(image_bytes)
    try:
        raw_answer = ocr_engine.classification(ocr_image)
    except Exception as exc:
        raw_answer = ""
        debug.log(f"[MELON OCR] classification failed: {exc}")
    answer = _normalize_melon_captcha_answer(raw_answer)
    debug.log(
        f"[MELON OCR] raw={raw_answer!r} answer={answer!r} "
        f"length={len(answer)} elapsed={time.time() - ocr_start:.3f}s"
    )
    return answer


def _notify_melon_captcha_visible(config_dict, auto_mode):
    if _state.get("captcha_notified"):
        return
    _state["captcha_notified"] = True
    if auto_mode:
        print("[MELON] 偵測到安全驗證碼視窗，開始自動辨識並填入驗證碼")
    else:
        print("[MELON] 偵測到安全驗證碼視窗 (Secure booking service)，請手動輸入驗證碼完成驗證")
    if config_dict.get("advanced", {}).get("play_sound", {}).get("ticket"):
        play_sound_while_ordering(config_dict)
    send_discord_notification(config_dict, "ticket", CONST_MELON_PLATFORM_NAME)
    send_telegram_notification(config_dict, "ticket", CONST_MELON_PLATFORM_NAME)


def _report_melon_captcha_manual(config_dict, reason):
    if not _state.get("captcha_manual_notified"):
        _state["captcha_manual_notified"] = True
        print(f"[MELON] {reason}，請手動輸入驗證碼完成驗證")
    if _throttled("log_cert", CONST_MELON_LOG_INTERVAL):
        print("[MELON] 等待手動完成安全驗證碼 (Secure booking service)...")


async def _melon_captcha_eval(tab, js, timeout, config_dict, label):
    """Evaluate a (possibly Promise-returning) captcha script with a timeout."""
    return await _melon_eval_async(
        tab, js, timeout, config_dict, label, tag="MELON CAPTCHA"
    )


async def _melon_read_captcha_state(tab, config_dict):
    try:
        state = await tab.evaluate(CONST_MELON_CAPTCHA_STATE_JS)
        if isinstance(state, dict):
            return state
    except Exception as exc:
        if _throttled("log_captcha_state_error", CONST_MELON_LOG_INTERVAL):
            util.create_debug_logger(config_dict).log(
                f"[MELON CAPTCHA] state read failed: {exc}"
            )
    return None


async def _melon_wait_captcha_ready(tab, config_dict, wait_seconds):
    """Wait in-page for the modal image and controls; return the new state."""
    wait_seconds = max(0.05, min(wait_seconds, CONST_MELON_CAPTCHA_LOAD_TIMEOUT))
    js = CONST_MELON_CAPTCHA_WAIT_READY_JS.replace("__WAIT_MS__", str(int(wait_seconds * 1000)))
    return await _melon_captcha_eval(
        tab, js, wait_seconds + CONST_MELON_CAPTCHA_EVAL_GRACE, config_dict, "wait-ready"
    )


def _latch_melon_captcha_reload(failed_fp, clicked_at):
    """Let the tick loop wait for the image that replaces failed_fp."""
    _state["captcha_reload_at"] = clicked_at
    _state["captcha_reload_fp"] = failed_fp


async def _melon_reload_captcha(tab, config_dict, failed_fp):
    """Click #btnReload and wait in-page for the replacement image.

    Returns (clicked, state): state is the fresh captcha state when the new
    image arrived in time, otherwise None and the captcha_reload_* latch makes
    the next ticks wait for it (and click again after the reload timeout).
    """
    debug = util.create_debug_logger(config_dict)
    _state.pop("captcha_submitted_at", None)
    _state.pop("captcha_submitted_fp", None)
    _state.pop("captcha_filled_fp", None)
    _state.pop("captcha_fill_only_logged", None)
    js = CONST_MELON_CAPTCHA_RELOAD_JS.replace(
        "__WAIT_MS__", str(int(CONST_MELON_CAPTCHA_RELOAD_WAIT * 1000))
    )
    clicked_at = time.time()
    result = await _melon_captcha_eval(
        tab, js, CONST_MELON_CAPTCHA_RELOAD_WAIT + CONST_MELON_CAPTCHA_EVAL_GRACE,
        config_dict, "reload",
    )
    if result is None:
        # Unknown whether the click landed: watch for a new image anyway.
        _latch_melon_captcha_reload(failed_fp, clicked_at)
        return True, None
    if not result.get("clicked"):
        debug.log(f"[MELON CAPTCHA] cannot reload image: {result.get('reason', 'unknown')}")
        return False, None
    state = result.get("state")
    if result.get("fresh") and isinstance(state, dict):
        _state.pop("captcha_reload_at", None)
        _state.pop("captcha_reload_fp", None)
        debug.log(f"[MELON CAPTCHA] new image after {time.time() - clicked_at:.3f}s")
        return True, state
    _latch_melon_captcha_reload(failed_fp, clicked_at)
    return True, None


async def _melon_fill_and_submit_captcha(tab, config_dict, answer, fp, reload_on_reject):
    """Fill #label-for-captcha; unless force_submit is off, also submit and
    wait for the verdict, reloading the image on a rejection.

    Returns a dict whose "stage" is one of:
      filled   - answer filled, submission left to the user
      passed   - the modal closed after our submission
      rejected - wrong answer; "reloaded" / "fresh" / "state" describe the
                 replacement image when reload_on_reject was set
      pending  - submitted, no verdict yet (tick loop keeps watching)
      error    - the input or the submit button could not be used
    """
    debug = util.create_debug_logger(config_dict)
    force_submit = bool(config_dict.get("ocr_captcha", {}).get("force_submit", False))
    js = (
        CONST_MELON_CAPTCHA_SOLVE_JS
        .replace("__SETTER__", CONST_NATIVE_INPUT_SETTER_JS)
        .replace("__HELPERS__", CONST_MELON_CAPTCHA_HELPERS_JS)
        .replace("__ANSWER__", json.dumps(answer))
        .replace("__SUBMIT__", "true" if force_submit else "false")
        .replace("__RELOAD__", "true" if reload_on_reject else "false")
        .replace("__SUBMIT_WAIT_MS__", str(int(CONST_MELON_CAPTCHA_SUBMIT_WAIT * 1000)))
        .replace("__RELOAD_WAIT_MS__", str(int(CONST_MELON_CAPTCHA_RELOAD_WAIT * 1000)))
    )
    timeout = CONST_MELON_CAPTCHA_EVAL_GRACE
    if force_submit:
        timeout += CONST_MELON_CAPTCHA_SUBMIT_WAIT + CONST_MELON_CAPTCHA_RELOAD_WAIT
    submitted_at = time.time()
    result = await _melon_captcha_eval(tab, js, timeout, config_dict, "solve")

    if result is None:
        if not force_submit:
            return {"stage": "error"}
        # The click may have landed: watch for the verdict on later ticks.
        result = {"stage": "pending"}

    stage = result.get("stage")
    if stage in ("fill-failed", "submit-failed"):
        debug.log(f"[MELON CAPTCHA] {stage}: {result.get('reason', 'unknown')}")
        return {"stage": "error"}

    _state["captcha_last_answer"] = answer
    if stage == "filled":
        _state["captcha_filled_fp"] = fp
        if not _state.get("captcha_fill_only_logged"):
            _state["captcha_fill_only_logged"] = True
            print("[MELON] 已自動填入安全驗證碼，請確認後手動點擊送出")
        return result

    elapsed = time.time() - submitted_at
    if stage == "passed":
        debug.log(f"[MELON CAPTCHA] accepted after {elapsed:.3f}s")
        return result
    if stage == "rejected":
        debug.log(
            f"[MELON CAPTCHA] rejected: {result.get('error', '')} "
            f"(reloaded={bool(result.get('reloaded'))}, fresh={bool(result.get('fresh'))}, "
            f"{elapsed:.3f}s)"
        )
        if result.get("reloaded") and not result.get("fresh"):
            _latch_melon_captcha_reload(fp, time.time())
        return result

    # pending (or an unexpected stage): hand over to the tick-driven fallback.
    _state["captcha_submitted_at"] = submitted_at
    _state["captcha_submitted_fp"] = fp
    _state["captcha_filled_fp"] = fp
    return {"stage": "pending"}


async def _melon_next_captcha(tab, config_dict, fp, fail_reason, notice=None):
    """Reload after a failed attempt; return the fresh state or None."""
    clicked, state = await _melon_reload_captcha(tab, config_dict, fp)
    if not clicked:
        _report_melon_captcha_manual(config_dict, fail_reason)
        return None
    if notice:
        print(notice)
    return state


async def nodriver_melon_auto_fill_captcha(tab, config_dict, ocr=None, captcha_state=None):
    """Stage 7: solve the outer onestop.htm security code modal with OCR.

    Called once per main-loop tick while #certification is visible. Returns
    without doing anything when OCR is disabled so the legacy manual path
    remains available. One call may run several attempts back to back (all
    bounded by CONST_MELON_CAPTCHA_MAX_ATTEMPTS) as long as each server reply
    arrives within the in-page waits.

    Returns True when the modal closed after our submission in this call, so
    the caller can continue the booking flow without waiting for a new tick.
    """
    if captcha_state is None:
        captcha_state = await _melon_read_captcha_state(tab, config_dict)
    if not (isinstance(captcha_state, dict) and captcha_state.get("visible")):
        return False

    debug = util.create_debug_logger(config_dict)
    if not _state.get("captcha_appear_at"):
        _state["captcha_appear_at"] = time.time()

    ocr_enabled = bool(config_dict.get("ocr_captcha", {}).get("enable", False))
    ocr_engine = _get_melon_ocr(config_dict, ocr) if ocr_enabled else None
    auto_mode = bool(ocr_enabled and ocr_engine is not None)
    _notify_melon_captcha_visible(config_dict, auto_mode)

    if not auto_mode:
        if _throttled("log_cert", CONST_MELON_LOG_INTERVAL):
            print("[MELON] 等待手動完成安全驗證碼 (Secure booking service)...")
        return False

    # Every pass through the loop either returns or consumes one attempt or
    # one bounded in-page wait, so this range is only a safety net.
    for round_index in range(CONST_MELON_CAPTCHA_MAX_ATTEMPTS * 3 + 2):
        if not (isinstance(captcha_state, dict) and captcha_state.get("visible")):
            return False
        if round_index and await check_and_handle_pause(config_dict):
            return False

        now = time.time()
        attempts = int(_state.get("captcha_attempts", 0) or 0)
        if attempts >= CONST_MELON_CAPTCHA_MAX_ATTEMPTS:
            _report_melon_captcha_manual(config_dict, "安全驗證碼自動辨識多次失敗")
            return False

        src = str(captcha_state.get("src") or "")
        token = str(captcha_state.get("encStr") or "")
        fp = _melon_captcha_fingerprint(src, token)
        input_value = str(captcha_state.get("inputValue") or "")
        error_text = str(captcha_state.get("error") or "")

        # Fallback: a reload whose new image did not arrive within the
        # in-page wait. Keep waiting on ticks, then click again.
        reload_fp = _state.get("captcha_reload_fp")
        if reload_fp:
            if fp != reload_fp:
                _state.pop("captcha_reload_at", None)
                _state.pop("captcha_reload_fp", None)
            elif now - _state.get("captcha_reload_at", 0) < CONST_MELON_CAPTCHA_RELOAD_TIMEOUT:
                return False
            else:
                _state.pop("captcha_reload_at", None)
                _state.pop("captcha_reload_fp", None)
                _state["captcha_attempts"] = attempts + 1
                if attempts + 1 >= CONST_MELON_CAPTCHA_MAX_ATTEMPTS:
                    _report_melon_captcha_manual(config_dict, "安全驗證碼重新載入逾時")
                    return False
                debug.log("[MELON CAPTCHA] image did not change after reload; retrying")
                captcha_state = await _melon_next_captcha(
                    tab, config_dict, fp, "找不到重新載入驗證碼按鈕"
                )
                if captcha_state is None:
                    return False
                continue

        # Fallback: a submission whose verdict did not arrive within the
        # in-page wait. Keep watching on ticks until the submit timeout.
        submitted_at = _state.get("captcha_submitted_at")
        if submitted_at:
            if _state.get("captcha_submitted_fp") != fp:
                _state.pop("captcha_submitted_at", None)
                _state.pop("captcha_submitted_fp", None)
                _state.pop("captcha_filled_fp", None)
            else:
                elapsed = now - submitted_at
                if error_text and elapsed >= 0.15:
                    debug.log(f"[MELON CAPTCHA] rejected after {elapsed:.2f}s: {error_text}")
                    _state.pop("captcha_submitted_at", None)
                    _state.pop("captcha_submitted_fp", None)
                    _state.pop("captcha_filled_fp", None)
                    if attempts >= CONST_MELON_CAPTCHA_MAX_ATTEMPTS:
                        _report_melon_captcha_manual(config_dict, "安全驗證碼自動辨識多次失敗")
                        return False
                    captcha_state = await _melon_next_captcha(
                        tab, config_dict, fp, "找不到重新載入驗證碼按鈕",
                        f"[MELON] 驗證碼辨識錯誤，已重新載入驗證碼（已嘗試 {attempts} 次）",
                    )
                    if captcha_state is None:
                        return False
                    continue
                if elapsed < CONST_MELON_CAPTCHA_SUBMIT_TIMEOUT:
                    return False
                debug.log(f"[MELON CAPTCHA] verification timed out after {elapsed:.2f}s")
                _state.pop("captcha_submitted_at", None)
                _state.pop("captcha_submitted_fp", None)
                _state.pop("captcha_filled_fp", None)
                if attempts >= CONST_MELON_CAPTCHA_MAX_ATTEMPTS:
                    _report_melon_captcha_manual(config_dict, "安全驗證碼多次送出未完成驗證")
                    return False
                captcha_state = await _melon_next_captcha(
                    tab, config_dict, fp, "找不到重新載入驗證碼按鈕",
                    "[MELON] 驗證碼送出後未完成驗證，已重新載入驗證碼",
                )
                if captcha_state is None:
                    return False
                continue

        # force_submit off: the answer is filled once and left for the user.
        if _state.get("captcha_filled_fp") == fp:
            if _throttled("log_cert_manual", CONST_MELON_LOG_INTERVAL):
                print("[MELON] 已自動填入安全驗證碼，等待手動點擊送出...")
            return False

        # Do not overwrite text the user typed themselves. An answer left over
        # from our previous rejected attempt is ours and may be replaced.
        if input_value and input_value != _state.get("captcha_last_answer"):
            _report_melon_captcha_manual(config_dict, "偵測到驗證碼欄位已有手動輸入")
            return False

        image_bytes = _decode_melon_captcha_image(src)
        required_ready = bool(captcha_state.get("hasInput") and captcha_state.get("hasComplete"))
        if not image_bytes or not required_ready:
            remaining = CONST_MELON_CAPTCHA_LOAD_TIMEOUT - (now - _state.get("captcha_appear_at", now))
            if remaining > 0:
                if _throttled("log_captcha_loading", CONST_MELON_LOG_INTERVAL):
                    debug.log("[MELON CAPTCHA] waiting for modal image and controls to load")
                captcha_state = await _melon_wait_captcha_ready(tab, config_dict, remaining)
                if captcha_state is None:
                    return False
                continue
            _report_melon_captcha_manual(config_dict, "找不到安全驗證碼圖片或輸入欄位")
            return False

        answer = _melon_ocr_captcha(ocr_engine, image_bytes, debug)

        if len(answer) != CONST_MELON_CAPTCHA_LENGTH:
            _state["captcha_attempts"] = attempts + 1
            if attempts + 1 >= CONST_MELON_CAPTCHA_MAX_ATTEMPTS:
                _report_melon_captcha_manual(config_dict, "安全驗證碼自動辨識多次失敗")
                return False
            captcha_state = await _melon_next_captcha(
                tab, config_dict, fp, "找不到重新載入驗證碼按鈕",
                f"[MELON] 驗證碼辨識結果無效，已重新載入驗證碼（已嘗試 {attempts + 1} 次）",
            )
            if captcha_state is None:
                return False
            continue

        reload_on_reject = attempts + 1 < CONST_MELON_CAPTCHA_MAX_ATTEMPTS
        outcome = await _melon_fill_and_submit_captcha(
            tab, config_dict, answer, fp, reload_on_reject
        )
        stage = outcome.get("stage")
        if stage == "filled":
            return False

        if stage == "error":
            # Fill or submit failed: keep the attempt count moving so we do not spin.
            _state["captcha_attempts"] = attempts + 1
            if attempts + 1 >= CONST_MELON_CAPTCHA_MAX_ATTEMPTS:
                _report_melon_captcha_manual(config_dict, "安全驗證碼自動填入失敗")
                return False
            captcha_state = await _melon_next_captcha(
                tab, config_dict, fp, "找不到驗證碼輸入欄位或送出按鈕"
            )
            if captcha_state is None:
                return False
            continue

        _state["captcha_attempts"] = attempts + 1
        print(f"[MELON] 已自動填入安全驗證碼並送出（第 {attempts + 1} 次）")

        if stage == "passed":
            print("[MELON] 安全驗證碼驗證通過")
            return True
        if stage == "pending":
            return False

        # rejected
        if attempts + 1 >= CONST_MELON_CAPTCHA_MAX_ATTEMPTS:
            _report_melon_captcha_manual(config_dict, "安全驗證碼自動辨識多次失敗")
            return False
        if not outcome.get("reloaded"):
            _report_melon_captcha_manual(config_dict, "找不到重新載入驗證碼按鈕")
            return False
        print(f"[MELON] 驗證碼辨識錯誤，已重新載入驗證碼（已嘗試 {attempts + 1} 次）")
        fresh_state = outcome.get("state")
        if not (outcome.get("fresh") and isinstance(fresh_state, dict)):
            return False        # captcha_reload_* latch waits for the image
        captcha_state = fresh_state
    return False


async def _eval_in_frame(tab, inner_js, config_dict, label):
    """Run inner_js with `document` bound to the booking iframe."""
    debug = util.create_debug_logger(config_dict)
    try:
        wrapped = CONST_MELON_IFRAME_WRAP.replace("__INNER__", inner_js)
        result = await tab.evaluate(wrapped)
        if isinstance(result, dict) and result.get("ok"):
            return result.get("data")
        reason = result.get("reason", "unknown") if isinstance(result, dict) else "no-result"
        if _throttled(f"frame_fail_{label}", CONST_MELON_LOG_INTERVAL):
            debug.log(f"[MELON {label}] iframe not ready: {reason}")
    except Exception as exc:
        debug.log(f"[MELON {label}] iframe eval failed: {exc}")
    return None


async def _eval_in_frame_async(tab, inner_js, timeout, config_dict, label):
    """Run an async inner_js inside #oneStopFrame with a shielded timeout."""
    debug = util.create_debug_logger(config_dict)
    wrapped = CONST_MELON_IFRAME_ASYNC_WRAP.replace("__INNER__", inner_js)
    result = await _melon_eval_async(
        tab, wrapped, timeout, config_dict, label, tag=f"MELON {label}"
    )
    if isinstance(result, dict) and result.get("ok"):
        return result.get("data")
    if isinstance(result, dict):
        reason = result.get("reason", "unknown")
        if _throttled(f"frame_fail_{label}", CONST_MELON_LOG_INTERVAL):
            debug.log(f"[MELON {label}] iframe not ready: {reason}")
    return None


async def _melon_read_booking_shell(tab, config_dict):
    """Read outer captcha visibility and #oneStopFrame URL in one CDP call."""
    try:
        shell = await tab.evaluate(CONST_MELON_BOOKING_SHELL_JS)
        if isinstance(shell, dict):
            return shell
    except Exception as exc:
        if _throttled("log_booking_shell_error", CONST_MELON_LOG_INTERVAL):
            util.create_debug_logger(config_dict).log(
                f"[MELON] booking shell read failed: {exc}"
            )
    return None


async def _melon_wait_frame_ready(tab, config_dict):
    """Wait briefly in-page for #oneStopFrame to expose a loaded step URL."""
    js = CONST_MELON_WAIT_FRAME_READY_JS.replace(
        "__WAIT_MS__", str(int(CONST_MELON_FRAME_READY_WAIT * 1000))
    )
    res = await _melon_eval_async(
        tab, js, CONST_MELON_FRAME_READY_WAIT + CONST_MELON_CAPTCHA_EVAL_GRACE,
        config_dict, "wait-frame", tag="MELON URL",
    )
    return str(res.get("frameUrl") or "") if isinstance(res, dict) else ""


async def _frame_url(tab, config_dict):
    url = await _eval_in_frame(tab, "return document.location.href;", config_dict, "URL")
    return url if isinstance(url, str) else ""


def _frame_step(frame_url):
    """Which booking step the iframe is on ('' means not loaded yet).

    Path names are Melon's own abbreviations taken from live URLs: the delivery
    step is stepDelvy.htm, not stepDelivery. Names are normalised so the
    dispatcher and the submit-gate cleanup agree on one vocabulary.
    """
    low = (frame_url or "").lower()
    if not low or not low.startswith("http"):
        return ""
    table = [
        ("stepticket", "stepticket"),
        ("stepdelvy", "stepdelivery"),      # observed live
        ("stepdelivery", "stepdelivery"),   # kept in case Melon renames it
        ("steppay", "stepdelivery"),
        ("stepseat", "stepseat"),
        ("stepblock", "stepblock"),
        ("stepfinish", "stepfinish"),
        ("pick.htm", "pick"),
    ]
    for needle, name in table:
        if needle in low:
            return name
    return "unknown"


# ===== Frame diagnostics =====

CONST_MELON_FRAME_PROBE_JS = '''
    const visible = (el) => {
        const r = el.getBoundingClientRect();
        return r.width > 0 && r.height > 0;
    };
    // Melon labels controls three different ways: a wrapping <label>, a
    // label[for], or plain sibling text. Collect all of them so labels match.
    const labelOf = (el) => {
        let t = "";
        const wrap = el.closest('label');
        if (wrap) t += " " + (wrap.innerText || "");
        if (el.id) {
            const lf = document.querySelector('label[for="' + el.id + '"]');
            if (lf) t += " " + (lf.innerText || "");
        }
        const p = el.parentElement;
        if (p) t += " " + (p.innerText || "");
        return t.replace(/\\s+/g, ' ').trim().slice(0, 60);
    };
    const ctl = (el) => ({
        id: el.id, name: el.name, value: el.value,
        checked: !!el.checked, disabled: !!el.disabled, label: labelOf(el)
    });
    return {
        url: document.location.href,
        selects: Array.from(document.querySelectorAll('select')).map(s => ({
            id: s.id, name: s.name, disabled: s.disabled, value: s.value,
            options: Array.from(s.options).slice(0, 20)
                .map(o => o.value + '|' + (o.text || '').trim())
        })),
        radios: Array.from(document.querySelectorAll('input[type=radio]'))
            .filter(visible).map(ctl),
        checkboxes: Array.from(document.querySelectorAll('input[type=checkbox]'))
            .filter(visible).map(ctl),
        buttons: Array.from(document.querySelectorAll(
            'button, a, input[type=button], input[type=submit]'
        )).filter(visible).map(b => ({
            tag: b.tagName, id: b.id, cls: b.className,
            text: (b.innerText || b.value || '').replace(/\\s+/g, ' ').trim().slice(0, 40)
        })),
        textInputs: Array.from(document.querySelectorAll(
            'input[type=number], input[type=text], input[type=tel]'
        )).filter(visible).map(i => ({
            id: i.id, name: i.name, cls: i.className,
            value: i.value, ph: i.placeholder || '', label: labelOf(i)
        }))
    };
'''


async def _probe_booking_frame(tab, config_dict, step):
    """Structural dump of the current step, once per step in verbose mode.

    Gated on a real http URL: about:blank reports readyState 'complete', so a
    readiness check alone would latch this onto an empty document forever.
    """
    debug = util.create_debug_logger(config_dict)
    if not debug.enabled or not step:
        return
    probed = _state.setdefault("probed_steps", set())
    if step in probed:
        return
    info = await _eval_in_frame(tab, CONST_MELON_FRAME_PROBE_JS, config_dict, "PROBE")
    if not isinstance(info, dict) or not str(info.get("url", "")).startswith("http"):
        return
    probed.add(step)
    debug.log(f"[MELON PROBE:{step}] url={info.get('url')}")
    debug.log(f"[MELON PROBE:{step}] selects={info.get('selects')}")
    debug.log(f"[MELON PROBE:{step}] radios={info.get('radios')}")
    debug.log(f"[MELON PROBE:{step}] checkboxes={info.get('checkboxes')}")
    debug.log(f"[MELON PROBE:{step}] textInputs={info.get('textInputs')}")
    debug.log(f"[MELON PROBE:{step}] buttons={info.get('buttons')}")


# ===== Shared button helpers =====

CONST_MELON_FIND_AND_CLICK_BUTTON_JS = '''
    const wanted = __WANTED__;
    const preferredId = __PREFERRED_ID__;
    const isUsable = (el) => {
        if (!el || el.disabled) return false;
        const r = el.getBoundingClientRect();
        return r.width > 0 && r.height > 0;
    };
    const clickTarget = (el) => {
        const text = (el.innerText || el.value || '').replace(/\\s+/g, ' ').trim();
        try { el.scrollIntoView({ behavior: 'instant', block: 'center' }); } catch (e) {}
        el.click();
        return { clicked: true, found: true, text: text, id: el.id || '', cls: el.className || '' };
    };
    if (preferredId) {
        const direct = document.getElementById(preferredId);
        if (isUsable(direct)) {
            return clickTarget(direct);
        }
    }
    const cands = Array.from(document.querySelectorAll(
        'button, a, input[type=button], input[type=submit]'
    ));
    for (const el of cands) {
        if (!isUsable(el)) continue;
        const text = (el.innerText || el.value || '').replace(/\\s+/g, ' ').trim();
        if (!wanted.some(w => text.toLowerCase().indexOf(w.toLowerCase()) >= 0)) continue;
        return clickTarget(el);
    }
    return { clicked: false, found: false, count: cands.length };
'''


async def _melon_click_labeled_button(tab, config_dict, texts, label, preferred_id=""):
    """Find and click an in-frame button in a single CDP evaluation.

    An in-frame click suffices: these buttons submit a form rather than opening
    a window, so no user activation is required (unlike Get Tickets).
    """
    debug = util.create_debug_logger(config_dict)
    js = (
        CONST_MELON_FIND_AND_CLICK_BUTTON_JS
        .replace("__WANTED__", json.dumps(texts))
        .replace("__PREFERRED_ID__", json.dumps(preferred_id or ""))
    )
    result = await _eval_in_frame(tab, js, config_dict, label)
    if not (isinstance(result, dict) and result.get("found")):
        if _throttled(f"log_no_{label}", CONST_MELON_LOG_INTERVAL):
            count = result.get("count", "?") if isinstance(result, dict) else "?"
            print(f"[MELON] 尚未找到 {label} 按鈕（掃描 {count} 個可點元素）")
        return False

    debug.log(f"[MELON {label}] clicked: {result.get('text')!r} id={result.get('id')!r}")
    return bool(result.get("clicked"))


def _submit_once(key, stuck_message):
    """Gate a form submission so the 50ms main loop cannot repeat it.

    Returns one of:
      'go'    -- no submission in flight, the caller may click
      'wait'  -- a submission is in flight, do nothing
      'stuck' -- the cooldown expired and we are still here; the caller should
                 report it and stop rather than resubmit

    This exists because the iframe keeps its pre-submit URL until the POST
    completes. Without it the module pressed Next ~5 times a second and Melon
    answered with 403.
    """
    sent_at = _state.get(key, 0)
    if not sent_at:
        return "go"
    elapsed = time.time() - sent_at
    if elapsed < CONST_MELON_SUBMIT_COOLDOWN:
        if _throttled(f"log_wait_{key}", CONST_MELON_LOG_INTERVAL):
            print(f"[MELON] {stuck_message}... ({elapsed:.0f}s)")
        return "wait"
    return "stuck"


def _report_stuck(key, what):
    """Explain a submission that never navigated, without resubmitting it."""
    if not _throttled(f"log_stuck_{key}", CONST_MELON_STUCK_LOG_INTERVAL):
        return
    last = _state.get("last_alert", "")
    suffix = f"，最後訊息：{last}" if last else ""
    print(f"[MELON] 送出後仍停留在{what}{suffix}")
    print("[MELON] 請檢查瀏覽器畫面；若被伺服器擋下（403）請關閉程式稍候再試")


# ===== Stage 5: stepBlock / stepSeat (area + seat selection) =====
#
# Melon's setLoading(false) flips frameWin.paysync = false immediately when
# AJAX finishes, then hides #loadingLayer 500ms later purely for animation.
# Checking paysync (+ initial grade/zone readiness) avoids two 500ms stalls.

CONST_MELON_READ_SEAT_PAGE_HELPER_JS = '''
    const readSeatPage = () => {
        const loadingEl = document.getElementById('loadingLayer');
        const loadingLayerShown = !!(
            loadingEl && frameWin.getComputedStyle(loadingEl).display !== 'none'
        );
        const canvasEl = document.getElementById('ez_canvas');
        const canvasVisible = !!(
            canvasEl
            && frameWin.getComputedStyle(canvasEl).display !== 'none'
            && canvasEl.querySelector('svg')
        );
        const blockEl = document.querySelector('.seat_block');
        const blockVisible = !!(
            blockEl && frameWin.getComputedStyle(blockEl).display !== 'none'
        );
        const parentWin = frameWin.parent || frameWin;
        const pDoc = parentWin.document;
        const valOf = (id) => {
            const el = pDoc ? pDoc.getElementById(id) : null;
            return el ? String(el.value || '').trim() : '';
        };
        const selectedSeatCount = Number(
            (parentWin.data && parentWin.data.selectedSeatCount) || 0
        );
        const seatLimit = Number(parentWin.lmt || 0);
        const activeGradeNo = valOf('seatGradeNo');
        const activeBlockId = valOf('blockId');

        const grades = [];
        for (const tr of document.querySelectorAll('#divGradeSummary > tr[id^="gd"]')) {
            const gradeNo = (tr.id || '').replace(/^gd/, '');
            const nameEl = tr.querySelector('td.seat_name');
            const priceEl = tr.querySelector('td.price');
            const remainEl = tr.querySelector('td.seat_remain');
            const boxRow = tr.nextElementSibling;
            const listArea = boxRow ? boxRow.querySelector('.list_area') : null;
            const expanded = !!(listArea && listArea.classList.contains('listOn'));
            const blocks = [];
            if (expanded && listArea) {
                for (const li of listArea.querySelectorAll('ul > li[id^="li"]')) {
                    const titEl = li.querySelector('.area_tit');
                    const resEl = li.querySelector('.seat_residual strong');
                    blocks.push({
                        id: li.id || '',
                        text: (titEl ? titEl.textContent : li.textContent || '')
                            .replace(/\\s+/g, ' ').trim(),
                        remain: resEl ? (resEl.textContent || '').replace(/,/g, '').trim() : '',
                        checked: li.classList.contains('ck'),
                    });
                }
            }
            grades.push({
                id: tr.id || '',
                gradeNo: gradeNo,
                name: nameEl ? (nameEl.textContent || '').replace(/\\s+/g, ' ').trim() : '',
                price: priceEl ? (priceEl.textContent || '').replace(/\\s+/g, ' ').trim() : '',
                remain: remainEl ? (remainEl.textContent || '').replace(/,/g, '').trim() : '',
                expanded: expanded,
                blocks: blocks,
            });
        }

        const zoneMap = frameWin.ZONE_BLOCK_ID;
        const zonePending = blockVisible && !canvasVisible
            && zoneMap && typeof zoneMap === 'object'
            && Object.keys(zoneMap).length === 0
            && loadingLayerShown;
        const initialPending = !canvasVisible && grades.length === 0 && loadingLayerShown;
        const loadingVisible = !!(frameWin.paysync || initialPending || zonePending);

        const seats = [];
        const paperStats = { total: 0, rects: 0, clickable: 0 };
        const paper = frameWin.ezCusPaper;
        const selMap = frameWin.SELECTED_SEAT || {};
        if (canvasVisible && paper && typeof paper.forEach === 'function') {
            paper.forEach((el) => {
                if (!el) return;
                paperStats.total++;
                if (el.type === 'rect') paperStats.rects++;
                const hasClick = Array.isArray(el.events)
                    && el.events.some((ev) => ev && ev.name === 'click');
                if (hasClick) paperStats.clickable++;
                if (el.id == null || el.id === '') return;
                const sid = String(el.id);
                const hasData = typeof el.data === 'function';
                const sbt = hasData ? (el.data('sbt') || '') : '';
                const snm = hasData ? (el.data('snm') || '') : '';
                const bid = hasData ? (el.data('bid') || '') : '';
                const gd = hasData ? (el.data('gd') || '') : '';
                const rn = hasData ? (el.data('rn') || '') : '';
                const gn = hasData ? (el.data('gn') || '') : '';
                // Every available seat in EzZMSeatCus.js has a Raphael click handler
                // (and/or sbt/bid data); pSB.sbt may be empty on some venues.
                if (!hasClick && !sbt && !bid) return;
                const attrs = el.attrs || {};
                seats.push({
                    sid: sid,
                    sbt: String(sbt || (bid ? 'SE0003' : 'SE0001')),
                    gd: String(gd || ''),
                    gn: String(gn || ''),
                    rn: String(rn || ''),
                    snm: String(snm || ''),
                    x: Number(attrs.x || 0),
                    y: Number(attrs.y || 0),
                    selected: selMap[sid] !== undefined,
                });
            });
        }

        return {
            loading: loadingVisible,
            canvasVisible: canvasVisible,
            blockVisible: blockVisible,
            selectedSeatCount: selectedSeatCount,
            seatLimit: seatLimit,
            activeGradeNo: activeGradeNo,
            activeBlockId: activeBlockId,
            grades: grades,
            seats: seats,
            paperStats: paperStats,
        };
    };
'''

CONST_MELON_READ_SEAT_PAGE_JS = '''
    __READ_SEAT__
    return readSeatPage();
'''.replace("__READ_SEAT__", CONST_MELON_READ_SEAT_PAGE_HELPER_JS)

CONST_MELON_WAIT_SEAT_READY_JS = '''
    __WAIT_FOR__
    __READ_SEAT__
    await waitFor(() => {
        const s = readSeatPage();
        return s.loading ? null : true;
    }, __WAIT_MS__, document);
    return readSeatPage();
'''.replace("__WAIT_FOR__", CONST_MELON_WAIT_FOR_JS).replace("__READ_SEAT__", CONST_MELON_READ_SEAT_PAGE_HELPER_JS)

# Expand grades sequentially (goSummary shares jsonpCallback getBlockSummaryCallBack)
# and return the refreshed seat page state with zero inter-grade sleep.
CONST_MELON_EXPAND_GRADES_JS = '''
    __WAIT_FOR__
    __READ_SEAT__
    const gradeIds = __GRADE_IDS__;
    const waitMs = __WAIT_MS__;
    for (const gid of gradeIds) {
        const tr = document.getElementById(gid);
        if (!tr) continue;
        const boxRow = tr.nextElementSibling;
        const listArea = boxRow ? boxRow.querySelector('.list_area') : null;
        if (listArea && listArea.classList.contains('listOn')) continue;
        tr.click();
        await waitFor(() => {
            const curRow = tr.nextElementSibling;
            const curArea = curRow ? curRow.querySelector('.list_area') : null;
            return (curArea && curArea.classList.contains('listOn')) ? true : null;
        }, waitMs, document);
    }
    return readSeatPage();
'''.replace("__WAIT_FOR__", CONST_MELON_WAIT_FOR_JS).replace("__READ_SEAT__", CONST_MELON_READ_SEAT_PAGE_HELPER_JS)

# Click a block li and wait in-page for getBlockSeatList to finish rendering #ez_canvas.
CONST_MELON_OPEN_BLOCK_JS = '''
    __WAIT_FOR__
    __READ_SEAT__
    const el = document.getElementById(__ID__);
    if (!el) return { clicked: false, reason: 'not-found' };
    const canvasEl = document.getElementById('ez_canvas');
    const wasCanvasVisible = !!(
        canvasEl
        && frameWin.getComputedStyle(canvasEl).display !== 'none'
        && canvasEl.querySelector('svg')
    );
    const prevSvg = canvasEl ? canvasEl.querySelector('svg') : null;
    try { el.scrollIntoView({ behavior: 'instant', block: 'center' }); } catch (e) {}
    el.click();
    let sawSync = !!frameWin.paysync;
    await waitFor(() => {
        if (frameWin.paysync) {
            sawSync = true;
            return null;
        }
        const c = document.getElementById('ez_canvas');
        const curSvg = c ? c.querySelector('svg') : null;
        const cVis = !!(c && frameWin.getComputedStyle(c).display !== 'none' && curSvg);
        if (!cVis) return null;
        const paper = frameWin.ezCusPaper;
        if (!paper || typeof paper.forEach !== 'function') return null;
        if (sawSync || !wasCanvasVisible || (curSvg && curSvg !== prevSvg)) {
            return true;
        }
        return null;
    }, __WAIT_MS__, document);
    return { clicked: true, id: el.id, state: readSeatPage() };
'''.replace("__WAIT_FOR__", CONST_MELON_WAIT_FOR_JS).replace("__READ_SEAT__", CONST_MELON_READ_SEAT_PAGE_HELPER_JS)

CONST_MELON_CLICK_ELEMENT_ID_JS = '''
    const el = document.getElementById(__ID__);
    if (!el) return { clicked: false, reason: 'not-found' };
    try { el.scrollIntoView({ behavior: 'instant', block: 'center' }); } catch (e) {}
    el.click();
    return { clicked: true, id: el.id };
'''

CONST_MELON_CLEAR_SEATS_JS = '''
    if (typeof frameWin.removeAllSelectedSeat === 'function') {
        frameWin.removeAllSelectedSeat();
        return true;
    }
    return false;
'''

CONST_MELON_CLICK_SEATS_JS = '''
    const targetIds = new Set(__SIDS__);
    const need = Number(__NEED__ || 0);
    const paper = frameWin.ezCusPaper;
    if (!paper || typeof paper.forEach !== 'function') {
        return { clicked: 0, selectedCount: 0, nextClicked: false };
    }
    let clicked = 0;
    paper.forEach((el) => {
        if (!el || el.id == null) return;
        const sid = String(el.id);
        if (!targetIds.has(sid)) return;
        if (frameWin.SELECTED_SEAT && frameWin.SELECTED_SEAT[sid] !== undefined) return;
        if (el.node) {
            const rect = el.node.getBoundingClientRect();
            el.node.dispatchEvent(new frameWin.MouseEvent('click', {
                bubbles: true,
                cancelable: true,
                view: frameWin,
                clientX: rect.left + rect.width / 2,
                clientY: rect.top + rect.height / 2,
            }));
        }
        // Fallback: if DOM MouseEvent did not register in SELECTED_SEAT, invoke
        // Raphael's attached click handler directly.
        if (!frameWin.SELECTED_SEAT || frameWin.SELECTED_SEAT[sid] === undefined) {
            const clickEv = Array.isArray(el.events)
                ? el.events.find((ev) => ev && ev.name === 'click' && typeof ev.f === 'function')
                : null;
            if (clickEv) {
                clickEv.f.call(el);
            }
        }
        clicked++;
    });
    const parentWin = frameWin.parent || frameWin;
    const selectedCount = Number(
        (parentWin.data && parentWin.data.selectedSeatCount) || 0
    );
    let nextClicked = false;
    if (need > 0 && selectedCount >= need) {
        const nextBtn = document.getElementById('nextTicketSelection');
        if (nextBtn) {
            nextBtn.click();
            nextClicked = true;
        }
    }
    return { clicked: clicked, selectedCount: selectedCount, nextClicked: nextClicked };
'''


def _melon_grade_eligible(grade, ticket_number, config_dict):
    """True when a #divGradeSummary grade is neither sold out nor excluded."""
    remain = str(grade.get("remain") or "").strip()
    if remain.isdigit() and int(remain) < ticket_number:
        return False
    label = f"{grade.get('name', '')} {grade.get('price', '')}".strip()
    if label and util.reset_row_text_if_match_keyword_exclude(config_dict, label):
        return False
    return True


def _melon_pick_block(grades, tried_blocks, expanded_grades, config_dict, debug):
    """Stage 5: decide whether to expand grade(s), click a block, or refresh.

    Returns a tuple:
      ('expand', grade_list) -- click tr#gd... sequentially to load block lists
      ('block', block_dict)  -- click li#li... to open #ez_canvas
      ('refresh', None)      -- all eligible blocks exhausted; refresh map
      ('none', None)         -- strict area_keyword did not match anything
    """
    ticket_number = int(config_dict.get("ticket_number", 1))
    area_cfg = config_dict.get("area_auto_select", {})
    keyword_str = area_cfg.get("area_keyword", "")
    mode = area_cfg.get("mode", "from top to bottom")
    fallback = bool(config_dict.get("area_auto_fallback", False))
    keyword_array = _parse_keyword_array(keyword_str)

    eligible_grades = [
        g for g in (grades or []) if _melon_grade_eligible(g, ticket_number, config_dict)
    ]
    if not eligible_grades:
        return "refresh", None

    unexpanded = [
        g for g in eligible_grades
        if not g.get("expanded") and g.get("id") not in expanded_grades
    ]

    # Collect available, untried blocks from all currently expanded eligible grades.
    candidates = []
    for g in eligible_grades:
        if not g.get("expanded"):
            continue
        for b in g.get("blocks") or []:
            bid = b.get("id", "")
            if not bid or bid in tried_blocks:
                continue
            remain = str(b.get("remain") or "").strip()
            if remain.isdigit() and int(remain) < ticket_number:
                continue
            full_text = f"{g.get('name', '')} {g.get('price', '')} {b.get('text', '')}".strip()
            if full_text and util.reset_row_text_if_match_keyword_exclude(config_dict, full_text):
                continue
            candidates.append({
                "id": bid,
                "grade_id": g.get("id", ""),
                "grade_no": g.get("gradeNo", ""),
                "text": full_text,
            })

    if keyword_array:
        # Check keywords in priority order; if a higher-priority keyword matches
        # an unexpanded grade name, expand that grade before picking a lower one.
        for kw in keyword_array:
            matched_blocks = [c for c in candidates if _is_match(c["text"], kw)]
            if matched_blocks:
                chosen = util.get_target_item_from_matched_list(matched_blocks, mode)
                debug.log(f"[MELON BLOCK] keyword {kw!r} matched: {chosen['text'][:60]}")
                return "block", chosen
            matched_unexp = [
                g for g in unexpanded
                if _is_match(f"{g.get('name', '')} {g.get('price', '')}", kw)
            ]
            if matched_unexp:
                return "expand", [matched_unexp[0]]
        if unexpanded:
            return "expand", [unexpanded[0]]
        if not fallback:
            return "none", None
        if candidates:
            chosen = util.get_target_item_from_matched_list(candidates, mode)
            debug.log(f"[MELON BLOCK] fallback selected: {chosen['text'][:60]}")
            return "block", chosen
        return "refresh", None

    # No area_keyword: modes needing the full list (bottom/center/random) expand
    # every eligible grade in one in-page batch; top-to-bottom expands one.
    if unexpanded and mode != "from top to bottom":
        return "expand", unexpanded
    if unexpanded and not candidates:
        return "expand", [unexpanded[0]]
    if candidates:
        chosen = util.get_target_item_from_matched_list(candidates, mode)
        debug.log(f"[MELON BLOCK] selected: {chosen['text'][:60]}")
        return "block", chosen
    return "refresh", None


def _melon_pick_seats(seats, need, active_grade_no, config_dict):
    """Stage 5: pick `need` available seats from ezCusPaper seat metadata.

    Prefers seats matching active_grade_no (if any) and filters out excluded
    seat grade names. When need > 1 and disable_adjacent_seat is False, requires
    consecutive seats in the same row within CONST_MELON_SEAT_ADJACENT_MAX_DX.
    """
    if need <= 0 or not seats:
        return []

    def _not_excluded(seat):
        gn = str(seat.get("gn") or "").strip()
        return not (gn and util.reset_row_text_if_match_keyword_exclude(config_dict, gn))

    available = [s for s in seats if not s.get("selected") and _not_excluded(s)]
    if not available:
        return []

    if active_grade_no:
        grade_matched = [s for s in available if str(s.get("gd") or "") == str(active_grade_no)]
        if grade_matched:
            available = grade_matched

    # Standing / non-assigned seat block (SE0003): clicking the zone advances directly.
    non_assigned = [s for s in available if s.get("sbt") == "SE0003"]
    if non_assigned:
        return [non_assigned[0]]

    if len(available) < need:
        return []

    # Group by row label (or quantized y coordinate) and sort front-to-back, left-to-right.
    rows = {}
    for seat in available:
        rn = str(seat.get("rn") or "").strip()
        row_key = f"r:{rn}" if rn else f"y:{int(round(float(seat.get('y', 0)) / 8.0))}"
        rows.setdefault(row_key, []).append(seat)

    sorted_rows = []
    for row_seats in rows.values():
        row_seats.sort(key=lambda s: (float(s.get("x", 0)), str(s.get("snm", ""))))
        avg_y = sum(float(s.get("y", 0)) for s in row_seats) / len(row_seats)
        sorted_rows.append((avg_y, row_seats))
    sorted_rows.sort(key=lambda item: item[0])

    mode = config_dict.get("area_auto_select", {}).get("mode", "from top to bottom")
    allow_not_adjacent = bool(
        config_dict.get("advanced", {}).get("disable_adjacent_seat", False)
    )

    if need == 1:
        ordered = [s for _, r_seats in sorted_rows for s in r_seats]
        return [util.get_target_item_from_matched_list(ordered, mode)]

    adjacent_runs = []
    for _, row_seats in sorted_rows:
        if len(row_seats) < need:
            continue
        for idx in range(len(row_seats) - need + 1):
            window = row_seats[idx:idx + need]
            if all(
                0 < (float(window[j + 1]["x"]) - float(window[j]["x"])) <= CONST_MELON_SEAT_ADJACENT_MAX_DX
                for j in range(need - 1)
            ):
                adjacent_runs.append(window)

    if adjacent_runs:
        return util.get_target_item_from_matched_list(adjacent_runs, mode)

    if not allow_not_adjacent:
        return []

    ordered = [s for _, r_seats in sorted_rows for s in r_seats]
    if mode == "from bottom to top":
        return ordered[-need:]
    if mode == "center":
        start = max(0, (len(ordered) - need) // 2)
        return ordered[start:start + need]
    if mode == "random":
        return random.sample(ordered, need)
    return ordered[:need]


async def _melon_refresh_seat_map(tab, config_dict, reason):
    """Stage 5: click #btnReloadSchedule in place at the configured interval."""
    interval = _get_melon_reload_interval(config_dict)
    if interval is None:
        return
    if not _throttled("reload_seat_map", interval):
        return
    debug = util.create_debug_logger(config_dict)
    debug.log(f"[MELON SEAT] {reason}; refreshing seat map")
    await _eval_in_frame(tab, CONST_MELON_CLEAR_SEATS_JS, config_dict, "CLEAR_SEAT")
    js = CONST_MELON_CLICK_ELEMENT_ID_JS.replace("__ID__", json.dumps("btnReloadSchedule"))
    await _eval_in_frame(tab, js, config_dict, "REFRESH_SEAT")
    _state.pop("tried_blocks", None)
    _state.pop("expanded_grades", None)
    await asyncio_sleep_with_pause_check(0.5, config_dict)


async def _melon_expand_grades(tab, grade_list, config_dict, debug):
    """Expand one or more #divGradeSummary rows sequentially in a single call."""
    grade_ids = [g["id"] for g in grade_list if g.get("id")]
    if not grade_ids:
        return None
    names = ", ".join(f"{g.get('name', '')} ({g['id']})" for g in grade_list if g.get("id"))
    debug.log(f"[MELON BLOCK] expanding grade(s): {names}")
    js = (
        CONST_MELON_EXPAND_GRADES_JS
        .replace("__GRADE_IDS__", json.dumps(grade_ids))
        .replace("__WAIT_MS__", str(int(CONST_MELON_GRADE_EXPAND_WAIT * 1000)))
    )
    timeout = len(grade_ids) * CONST_MELON_GRADE_EXPAND_WAIT + CONST_MELON_CAPTCHA_EVAL_GRACE
    return await _eval_in_frame_async(tab, js, timeout, config_dict, "EXPAND_GRADE")


async def _melon_open_block(tab, target, config_dict, debug):
    """Click a block li and wait in-page for #ez_canvas to render."""
    _state["current_block_li_id"] = target["id"]
    _state["current_block_grade_no"] = target.get("grade_no", "")
    debug.log(f"[MELON BLOCK] opening block '{target['text']}' ({target['id']})")
    js = (
        CONST_MELON_OPEN_BLOCK_JS
        .replace("__ID__", json.dumps(target["id"]))
        .replace("__WAIT_MS__", str(int(CONST_MELON_BLOCK_OPEN_WAIT * 1000)))
    )
    res = await _eval_in_frame_async(
        tab, js, CONST_MELON_BLOCK_OPEN_WAIT + CONST_MELON_CAPTCHA_EVAL_GRACE,
        config_dict, "OPEN_BLOCK",
    )
    if isinstance(res, dict) and res.get("clicked") and isinstance(res.get("state"), dict):
        return res["state"]
    return None


async def _melon_try_pick_and_submit_seats(tab, info, need, selected_count, tried_blocks, config_dict, debug):
    """Pick seats on #ez_canvas and immediately press Seat Selection Completed.

    Returns True when the caller should return (submitted or partial click),
    False when the block lacked enough seats and the caller should try another.
    """
    remaining = max(0, need - selected_count)
    block_grade_no = _state.get("current_block_grade_no") or info.get("activeGradeNo", "")
    picked = _melon_pick_seats(
        info.get("seats") or [], remaining, block_grade_no, config_dict
    )
    if picked:
        sids = [s["sid"] for s in picked]
        click_js = (
            CONST_MELON_CLICK_SEATS_JS
            .replace("__SIDS__", json.dumps(sids))
            .replace("__NEED__", str(int(need)))
        )
        click_res = await _eval_in_frame(tab, click_js, config_dict, "PICK_SEAT")
        new_count = int(click_res.get("selectedCount", 0)) if isinstance(click_res, dict) else 0
        debug.log(f"[MELON SEAT] clicked {len(sids)} seat(s), selectedCount={new_count}")
        if isinstance(click_res, dict) and click_res.get("nextClicked"):
            _state["seat_submit_time"] = time.time()
            print(f"[MELON] 已選取 {new_count} 個座位並點擊 Seat Selection Completed")
            return True
        if new_count >= need:
            next_js = CONST_MELON_CLICK_ELEMENT_ID_JS.replace(
                "__ID__", json.dumps("nextTicketSelection")
            )
            res = await _eval_in_frame(tab, next_js, config_dict, "SEAT_NEXT")
            if isinstance(res, dict) and res.get("clicked"):
                _state["seat_submit_time"] = time.time()
                print(f"[MELON] 已選取 {new_count} 個座位並點擊 Seat Selection Completed")
            return True
        if isinstance(click_res, dict) and click_res.get("clicked", 0) > 0:
            return True

    # Not enough valid seats in this block -> mark block tried & switch blocks.
    if selected_count > 0:
        await _eval_in_frame(tab, CONST_MELON_CLEAR_SEATS_JS, config_dict, "CLEAR_SEAT")
    active_li_id = _state.get("current_block_li_id")
    if active_li_id:
        tried_blocks.add(active_li_id)
    for g in info.get("grades") or []:
        for b in g.get("blocks") or []:
            if b.get("checked") and b.get("id"):
                tried_blocks.add(b["id"])
    pstats = info.get("paperStats") or {}
    debug.log(
        f"[MELON SEAT] insufficient seats in current block "
        f"(available={len(info.get('seats') or [])}, clickable={pstats.get('clickable', '?')}, "
        f"rects={pstats.get('rects', '?')}, need={need}); switching block"
    )
    return False


async def nodriver_melon_area_auto_select(tab, config_dict):
    """Stage 5: automate block selection and seat picking on stepBlock / stepSeat."""
    debug = util.create_debug_logger(config_dict)

    if not config_dict.get("area_auto_select", {}).get("enable", True):
        if _throttled("log_seat_auto_off", CONST_MELON_LOG_INTERVAL):
            print("[MELON] 自動選區已關閉，請手動選區／選位")
        return

    # If a seat submission was rejected by an alert (e.g. T8270/T8280 seat taken),
    # clear the submit gate immediately so we pick fresh seats without waiting 8s.
    sent_at = _state.get("seat_submit_time", 0)
    if sent_at and _state.get("last_alert_time", 0) > sent_at:
        _state.pop("seat_submit_time", None)

    gate = _submit_once("seat_submit_time", "已送出選位，等待進入選張數頁")
    if gate == "wait":
        return
    if gate == "stuck":
        _report_stuck("seat_submit_time", "選位頁")
        return

    info = await _eval_in_frame(tab, CONST_MELON_READ_SEAT_PAGE_JS, config_dict, "SEAT")
    if isinstance(info, dict) and info.get("loading"):
        wait_js = CONST_MELON_WAIT_SEAT_READY_JS.replace(
            "__WAIT_MS__", str(int(CONST_MELON_SEAT_READY_WAIT * 1000))
        )
        info = await _eval_in_frame_async(
            tab, wait_js, CONST_MELON_SEAT_READY_WAIT + CONST_MELON_CAPTCHA_EVAL_GRACE,
            config_dict, "SEAT_WAIT",
        )
    if not isinstance(info, dict) or info.get("loading"):
        return

    ticket_number = int(config_dict.get("ticket_number", 1))
    tried_blocks = _state.setdefault("tried_blocks", set())
    expanded_grades = _state.setdefault("expanded_grades", set())

    # Bounded loop so expand -> open block -> pick seats -> submit happens back-to-back.
    for round_index in range(12):
        if round_index and await check_and_handle_pause(config_dict):
            return
        if not isinstance(info, dict) or info.get("loading"):
            return

        seat_limit = int(info.get("seatLimit") or 0)
        need = min(ticket_number, seat_limit) if seat_limit > 0 else ticket_number
        selected_count = int(info.get("selectedSeatCount") or 0)

        if selected_count >= need and need > 0:
            js = CONST_MELON_CLICK_ELEMENT_ID_JS.replace(
                "__ID__", json.dumps("nextTicketSelection")
            )
            res = await _eval_in_frame(tab, js, config_dict, "SEAT_NEXT")
            if isinstance(res, dict) and res.get("clicked"):
                _state["seat_submit_time"] = time.time()
                print(f"[MELON] 已選取 {selected_count} 個座位並點擊 Seat Selection Completed")
            return

        if info.get("canvasVisible"):
            if await _melon_try_pick_and_submit_seats(
                tab, info, need, selected_count, tried_blocks, config_dict, debug
            ):
                return

        action, target = _melon_pick_block(
            info.get("grades") or [], tried_blocks, expanded_grades, config_dict, debug
        )
        if action == "expand" and target:
            for g in target:
                if g.get("id"):
                    expanded_grades.add(g["id"])
            info = await _melon_expand_grades(tab, target, config_dict, debug)
            continue

        if action == "block" and target:
            info = await _melon_open_block(tab, target, config_dict, debug)
            continue

        if action == "none":
            if _throttled("log_no_area_match", CONST_MELON_LOG_INTERVAL):
                print("[MELON] 找不到符合區域關鍵字的區塊（自動遞補未開啟），依刷新間隔重試")
            await _melon_refresh_seat_map(tab, config_dict, "no block matched area_keyword")
            return

        await _melon_refresh_seat_map(tab, config_dict, "all eligible blocks exhausted")
        return


# ===== Stage 6: stepTicket (quantity + Next) =====

CONST_MELON_SET_QTY_AND_NEXT_JS = '''
    const want = String(__WANT__);
    const requested = Number(want);
    const wantedNext = __NEXT_TEXTS__;
    const selects = Array.from(document.querySelectorAll('select'))
        .filter(s => !s.disabled && s.offsetParent !== null);

    const clickNext = () => {
        const direct = document.getElementById('nextPayment');
        if (direct && !direct.disabled) {
            const r = direct.getBoundingClientRect();
            const parentOn = !direct.parentElement || direct.parentElement.classList.contains('on');
            if (r.width > 0 && r.height > 0 && parentOn) {
                direct.click();
                return { nextClicked: true, nextId: direct.id, nextText: (direct.innerText || '').replace(/\\s+/g, ' ').trim() };
            }
        }
        const cands = Array.from(document.querySelectorAll('button, a, input[type=button], input[type=submit]'));
        for (const el of cands) {
            if (el.disabled) continue;
            const r = el.getBoundingClientRect();
            if (r.width <= 0 || r.height <= 0) continue;
            const text = (el.innerText || el.value || '').replace(/\\s+/g, ' ').trim();
            if (!wantedNext.some(w => text.toLowerCase().indexOf(w.toLowerCase()) >= 0)) continue;
            el.click();
            return { nextClicked: true, nextId: el.id || '', nextText: text };
        }
        return { nextClicked: false, btnCount: cands.length };
    };

    // sltTicket() updates parent.typeData and adds .on to #nextPayment synchronously,
    // so Next can be clicked in the same turn with no sleep or extra CDP round trip.
    const finish = (sel, opt, selectedCount, fallback) => {
        const already = sel.value === opt.value;
        if (!already) {
            sel.value = opt.value;
            sel.dispatchEvent(new Event('change', { bubbles: true }));
        }
        const nextRes = clickNext();
        return Object.assign({
            success: true, already: already, id: sel.id, name: sel.name,
            value: opt.value, selectedCount: selectedCount, fallback: fallback
        }, nextRes);
    };

    // Prefer the requested count exactly. Melon exposes one select per ticket
    // type, so checking every select preserves the existing ticket-type choice.
    for (const sel of selects) {
        const opt = Array.from(sel.options)
            .find(o => o.value === want || (o.text || '').trim() === want);
        if (opt) return finish(sel, opt, requested, false);
    }

    // If the requested quantity is sold out, use the largest remaining option
    // that is still no greater than the request (e.g. 4 -> 3 -> 2 -> 1).
    let fallback = null;
    for (const sel of selects) {
        for (const opt of Array.from(sel.options)) {
            const value = (opt.value || '').trim();
            const text = (opt.text || '').trim();
            const valueCount = Number(value);
            const textCount = Number(text);
            const count = Number.isInteger(valueCount) ? valueCount : textCount;
            if (!Number.isInteger(count) || count < 1 || count > requested) continue;
            if (!fallback || count > fallback.count) {
                fallback = { sel: sel, opt: opt, count: count };
            }
        }
    }
    if (fallback) {
        return finish(fallback.sel, fallback.opt, fallback.count, true);
    }
    return { success: false, selectCount: selects.length,
             optionSets: selects.map(s => Array.from(s.options)
                 .map(o => o.value).slice(0, 10)) };
'''


async def nodriver_melon_assign_ticket_number(tab, config_dict):
    """Stage 6: set the ticket count on stepTicket, then press Next once."""
    debug = util.create_debug_logger(config_dict)

    gate = _submit_once("ticket_submit_time", "已送出張數，等待進入付款頁")
    if gate == "wait":
        return
    if gate == "stuck":
        _report_stuck("ticket_submit_time", "選張數頁")
        return

    ticket_number = int(config_dict.get("ticket_number", 1))
    js = (
        CONST_MELON_SET_QTY_AND_NEXT_JS
        .replace("__WANT__", str(ticket_number))
        .replace("__NEXT_TEXTS__", json.dumps(CONST_MELON_NEXT_TEXTS))
    )
    qty = await _eval_in_frame(tab, js, config_dict, "QTY")
    if not (isinstance(qty, dict) and qty.get("success")):
        if _throttled("log_no_qty", CONST_MELON_LOG_INTERVAL):
            count = qty.get("selectCount", "?") if isinstance(qty, dict) else "?"
            print(
                f"[MELON] 尚未找到可選 {ticket_number} 張的下拉選單"
                f"（頁面上有 {count} 個 select）"
            )
            if isinstance(qty, dict) and qty.get("optionSets"):
                debug.log(f"[MELON QTY] available options: {qty['optionSets']}")
        return

    selected_number = qty.get("selectedCount", ticket_number)
    if not qty.get("already"):
        selection_note = " (requested unavailable)" if qty.get("fallback") else ""
        debug.log(
            f"[MELON QTY] set {selected_number} on select{selection_note} "
            f"id={qty.get('id')!r} name={qty.get('name')!r}"
        )

    if qty.get("nextClicked"):
        debug.log(f"[MELON NEXT] clicked: {qty.get('nextText')!r} id={qty.get('nextId')!r}")
        _state["ticket_submit_time"] = time.time()
        if qty.get("fallback"):
            print(f"[MELON] 要求 {ticket_number} 張但庫存不足，改選 {selected_number} 張並點擊 Next")
        else:
            print(f"[MELON] 已選 {selected_number} 張並點擊 Next")
    elif _throttled("log_no_NEXT", CONST_MELON_LOG_INTERVAL):
        print(f"[MELON] 尚未找到 NEXT 按鈕（掃描 {qty.get('btnCount', '?')} 個可點元素）")


# ===== Stage 8/9/10: stepDelivery / stepPay (mobile, card, terms, checkout) =====

CONST_MELON_DELIVERY_JS_TEMPLATE = '''
    __SETTER__
    const phone = __PHONE__;
    const report = { phone: 'skip', payment: 'miss', card: 'miss',
                     agreed: 0, checkboxTotal: 0, unchecked: [] };

    // --- mobile number ---
    const tel = document.getElementById('tel');
    if (!tel) {
        report.phone = 'no-field';
    } else if (tel.value && tel.value.trim()) {
        report.phone = 'already';
    } else if (phone) {
        tel.focus();
        const ok = setNativeInputValue(tel, phone);
        tel.dispatchEvent(new Event('blur', { bubbles: true }));
        report.phone = ok ? 'set' : 'set-fail';
    }

    // --- payment method: International Credit Card ---
    const pay = document.getElementById('payMethodCode001');
    if (pay && !pay.disabled) {
        if (pay.checked) {
            report.payment = 'already';
        } else {
            pay.click();
            report.payment = pay.checked ? 'clicked' : 'click-fail';
        }
    }

    // --- card brand: the VISA option of #cardCode ---
    // The select only renders after a payment method is chosen, so this runs
    // after the click above rather than in its own pass.
    const card = document.getElementById('cardCode');
    if (card && !card.disabled) {
        if (card.value === 'FOREIGN_VISA') {
            report.card = 'already';
        } else {
            card.value = 'FOREIGN_VISA';
            card.dispatchEvent(new Event('change', { bubbles: true }));
            report.card = card.value === 'FOREIGN_VISA' ? 'set' : 'reject';
        }
    }

    // --- terms ---
    // #chkAgreeAll is supposed to cascade to the four chkAgree boxes, but do
    // not trust it: sweep whatever it left unchecked before reporting.
    const master = document.getElementById('chkAgreeAll');
    if (master && !master.checked) master.click();
    const boxes = Array.from(document.querySelectorAll('input[name="chkAgree"]'))
        .filter(c => !c.disabled);
    for (const c of boxes) { if (!c.checked) c.click(); }
    report.checkboxTotal = boxes.length;
    report.agreed = boxes.filter(c => c.checked).length;
    report.unchecked = boxes.filter(c => !c.checked).map(c => c.id || '?');

    return report;
'''


async def nodriver_melon_auto_fill_and_agree(tab, config_dict):
    """Stage 8/9: fill mobile, pick International Credit Card + VISA, agree to terms.

    Returns True only when the form is complete: each of these is required by
    Melon, and submitting without them just bounces off a validation alert.
    """
    debug = util.create_debug_logger(config_dict)
    phone = (config_dict.get("contact", {}).get("phone", "") or "").strip()

    inner_js = (
        CONST_MELON_DELIVERY_JS_TEMPLATE
        .replace("__SETTER__", CONST_NATIVE_INPUT_SETTER_JS)
        .replace("__PHONE__", json.dumps(phone))
    )
    report = await _eval_in_frame(tab, inner_js, config_dict, "DELIVERY")
    if not isinstance(report, dict):
        return False

    # Log once per distinct outcome, not once per 50ms poll.
    signature = (
        report.get("phone"),
        report.get("payment"),
        report.get("card"),
        report.get("agreed"),
        report.get("checkboxTotal"),
    )
    if signature != _state.get("delivery_signature"):
        _state["delivery_signature"] = signature
        debug.log(f"[MELON DELIVERY] {report}")

    problems = []
    phone_status = report.get("phone", "")
    if phone_status == "no-field":
        problems.append("找不到手機號碼欄位 (#tel)")
    elif phone_status == "skip" and not phone:
        problems.append("請先在設定介面的「手機號碼」欄位填入聯絡電話")
    elif phone_status == "set-fail":
        problems.append("手機號碼填入驗證失敗，請手動確認")
    if report.get("payment") in ("miss", "click-fail"):
        problems.append("找不到或無法選取 International Credit Card 選項")
    if report.get("card") in ("miss", "reject"):
        problems.append("找不到或無法選取 VISA 選項")
    if report.get("unchecked"):
        problems.append(f"仍有未勾選的同意項：{report['unchecked']}")

    if problems:
        if _throttled("log_delivery_problem", CONST_MELON_LOG_INTERVAL):
            for item in problems:
                print(f"[MELON] {item}")
        return False

    if not _state.get("delivery_ready_logged"):
        _state["delivery_ready_logged"] = True
        print("[MELON] 表單已填妥：手機 / 海外信用卡 / VISA / 同意條款")

    # payMethodCode, setCardContent and chkAgree all run doChecking() synchronously.
    return True


async def nodriver_melon_confirm_order(tab, config_dict):
    """Stage 10: press Checkout once, then hand the payment gateway to the user."""
    gate = _submit_once("checkout_submit_time", "已送出結帳，等待付款頁")
    if gate == "wait":
        return False
    if gate == "stuck":
        _report_stuck("checkout_submit_time", "付款資料頁")
        return False

    if not await _melon_click_labeled_button(
        tab, config_dict, CONST_MELON_CHECKOUT_TEXTS, "CHECKOUT",
        preferred_id="btnFinalPayment",
    ):
        return False

    _state["checkout_submit_time"] = time.time()
    return True


# ===== Stage 11: Booking dispatcher =====

async def _run_step_diagnostics(tab, config_dict, step):
    """Run verbose-only structural probe off the critical path."""
    if not util.create_debug_logger(config_dict).enabled:
        return
    await _probe_booking_frame(tab, config_dict, step)


async def nodriver_melon_booking_main(tab, url, config_dict, ocr=None):
    """Booking popup: quantity -> Next -> delivery form -> Checkout."""
    if await check_and_handle_pause(config_dict):
        return
    if _state.get("manual_takeover"):
        return

    debug = util.create_debug_logger(config_dict)
    await _register_alert_handler(tab, config_dict)

    # Stage 7 + iframe URL in one CDP call: keep automation paused while Melon's
    # outer security code modal is open, and try OCR auto-fill on each tick.
    shell = await _melon_read_booking_shell(tab, config_dict)
    captcha_state = shell.get("captcha") if isinstance(shell, dict) else None
    frame_url = str(shell.get("frameUrl") or "") if isinstance(shell, dict) else ""
    if isinstance(captcha_state, dict) and captcha_state.get("visible"):
        _state.pop("seat_submit_time", None)
        passed = await nodriver_melon_auto_fill_captcha(tab, config_dict, ocr, captcha_state)
        if not passed:
            return
        # The modal closed during this call: wait briefly in-page for the iframe
        # to finish loading so we continue immediately without losing a tick.
        frame_url = await _melon_wait_frame_ready(tab, config_dict)
    _clear_melon_captcha_state()

    if not frame_url:
        reason = shell.get("frameReason", "") if isinstance(shell, dict) else ""
        if reason and reason != "captcha" and _throttled("frame_fail_URL", CONST_MELON_LOG_INTERVAL):
            debug.log(f"[MELON URL] iframe not ready: {reason}")
        return          # iframe still about:blank or loading

    step = _frame_step(frame_url)
    if not step:
        return          # iframe still about:blank

    if step != _state.get("last_step"):
        previous = _state.get("last_step")
        _state["last_step"] = step
        debug.log(f"[MELON STEP] {previous or 'start'} -> {step} ({frame_url})")
        # Leaving a step means its submission landed; clear the gate so a
        # Previous/back navigation can retry cleanly.
        if step not in ("stepblock", "stepseat"):
            _state.pop("seat_submit_time", None)
            _state.pop("tried_blocks", None)
            _state.pop("expanded_grades", None)
            _state.pop("current_block_li_id", None)
            _state.pop("current_block_grade_no", None)
        if step != "stepticket":
            _state.pop("ticket_submit_time", None)
        if step != "stepdelivery":
            _state.pop("checkout_submit_time", None)
            _state.pop("delivery_ready_logged", None)
            _state.pop("delivery_signature", None)

    if step in ("stepblock", "stepseat"):
        await nodriver_melon_area_auto_select(tab, config_dict)
        await _run_step_diagnostics(tab, config_dict, step)
        return

    if step == "pick":
        if _throttled("log_seat_step", CONST_MELON_LOG_INTERVAL):
            print("[MELON] 此活動為特殊抽籤／指定選位頁（pick），尚未自動化，請手動操作")
        await _run_step_diagnostics(tab, config_dict, step)
        return

    if step == "stepfinish":
        _state["manual_takeover"] = True
        print("=" * 60)
        print("[MELON] 已進入完成頁，訂票流程結束")
        print("=" * 60)
        if config_dict.get("advanced", {}).get("play_sound", {}).get("order"):
            play_sound_while_ordering(config_dict)
        send_discord_notification(config_dict, "order", CONST_MELON_PLATFORM_NAME)
        send_telegram_notification(config_dict, "order", CONST_MELON_PLATFORM_NAME)
        await _run_step_diagnostics(tab, config_dict, step)
        return

    if step == "stepticket":
        await nodriver_melon_assign_ticket_number(tab, config_dict)
        await _run_step_diagnostics(tab, config_dict, step)
        return

    if step == "unknown":
        if _throttled("log_unknown_step", CONST_MELON_LOG_INTERVAL):
            debug.log(f"[MELON] unrecognised booking step: {frame_url}")
        await _run_step_diagnostics(tab, config_dict, step)
        return

    # --- stepDelivery / stepPay ---
    if not await nodriver_melon_auto_fill_and_agree(tab, config_dict):
        await _run_step_diagnostics(tab, config_dict, step)
        return

    auto_checkout = config_dict.get("melon", {}).get(
        "auto_checkout", CONST_MELON_AUTO_CHECKOUT
    )
    if not auto_checkout:
        if _throttled("log_checkout_off", CONST_MELON_LOG_INTERVAL):
            print("[MELON] 自動結帳未開啟，請自行點擊 Checkout")
        await _run_step_diagnostics(tab, config_dict, step)
        return

    if not await nodriver_melon_confirm_order(tab, config_dict):
        await _run_step_diagnostics(tab, config_dict, step)
        return

    # Stop here: payment details and 3-D Secure stay with the user.
    _state["manual_takeover"] = True
    print("=" * 60)
    print("[MELON] 已點擊 Checkout")
    print("[MELON] 請在後續的信用卡頁面完成 3-D Secure 驗證與付款")
    print("=" * 60)
    if config_dict.get("advanced", {}).get("play_sound", {}).get("order"):
        play_sound_while_ordering(config_dict)
    send_discord_notification(config_dict, "order", CONST_MELON_PLATFORM_NAME)
    send_telegram_notification(config_dict, "order", CONST_MELON_PLATFORM_NAME)
    await _run_step_diagnostics(tab, config_dict, step)


# ===== Entry point =====

async def nodriver_melon_main(tab, url, config_dict, ocr=None):
    """Stage 3: dispatcher. Returns the tab to keep polling (may switch to popup)."""
    debug = util.create_debug_logger(config_dict)

    if _is_melon_login_url(url):
        await _wait_for_manual_login(tab, config_dict)
        return tab

    _state.pop("login_waiting", None)

    if is_melon_booking_url(url):
        _state["in_booking_popup"] = True
        await nodriver_melon_booking_main(tab, url, config_dict, ocr)
        return tab

    if is_melon_performance_url(url):
        _reset_state_for_product(url)

        # A booking window opened by an earlier click takes priority.
        booking_tab = await _find_booking_tab(tab, config_dict)
        if booking_tab is not None:
            _state["in_booking_popup"] = True
            try:
                await booking_tab.activate()
            except Exception:
                pass
            debug.log("[MELON] switching main loop to the booking window")
            booking_url = str(getattr(getattr(booking_tab, "target", None), "url", "") or "")
            await nodriver_melon_booking_main(booking_tab, booking_url, config_dict, ocr)
            return booking_tab

        # If we returned from a closed booking popup, clear stale popup latches
        # so the next booking attempt starts cleanly.
        if _state.pop("in_booking_popup", False):
            for key in (
                "reserve_clicked", "reserve_clicked_time", "manual_takeover",
                "last_step", "seat_submit_time", "tried_blocks",
                "expanded_grades", "current_block_li_id", "current_block_grade_no",
                "captcha_notified",
                "ticket_submit_time", "checkout_submit_time",
                "delivery_ready_logged", "delivery_signature",
                "probed_steps",
            ):
                _state.pop(key, None)
            _clear_melon_captcha_state()
            debug.log("[MELON] booking popup closed; cleared booking state")

        await nodriver_melon_performance_main(tab, url, config_dict)
        return tab

    return tab
