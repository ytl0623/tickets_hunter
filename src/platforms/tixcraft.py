#encoding=utf-8
# =============================================================================
# TixCraft + Ticketmaster Platform Module
# Extracted from nodriver_tixcraft.py during modularization (Phase 1)
# Contains: tixcraft.com, indievox.com, ticketmaster.* family
# =============================================================================

import asyncio
import base64
import json
import os
import random
import re
import time
import traceback
import urllib.parse
import webbrowser

try:
    import ddddocr
except Exception:
    pass

from zendriver import cdp

import util
from nodriver_common import (
    asyncio_sleep_with_pause_check,
    check_and_handle_pause,
    sleep_with_pause_check,
    convert_remote_object,
    CONST_NATIVE_INPUT_SETTER_JS,
    nodriver_check_checkbox,
    nodriver_check_checkbox_enhanced,
    nodriver_current_url,
    nodriver_get_text_by_selector,
    play_sound_while_ordering,
    send_discord_notification,
    send_telegram_notification,
    write_question_to_file,
    CONST_MAXBOT_ANSWER_ONLINE_FILE,
    CONST_MAXBOT_INT28_FILE,
    CONST_OCR_CAPTCH_IMAGE_SOURCE_CANVAS,
    CONST_OCR_CAPTCH_IMAGE_SOURCE_NON_BROWSER,
)

__all__ = [
    "nodriver_tixcraft_redirect",
    "nodriver_ticketmaster_parse_zone_info",
    "get_ticketmaster_target_area",
    "nodriver_ticketmaster_get_ticketPriceList",
    "nodriver_ticketmaster_date_auto_select",
    "nodriver_ticketmaster_area_auto_select",
    "nodriver_ticketmaster_assign_ticket_number",
    "nodriver_ticketmaster_captcha",
    "nodriver_ticketmaster_promo",
    "nodriver_tixcraft_verify",
    "nodriver_fill_verify_form",
    "nodriver_tixcraft_input_check_code",
    "nodriver_tixcraft_date_auto_select",
    "nodriver_tixcraft_area_auto_select",
    "nodriver_get_tixcraft_target_area",
    "nodriver_ticket_number_select_fill",
    "nodriver_tixcraft_assign_ticket_number",
    "nodriver_tixcraft_ticket_main_agree",
    "nodriver_tixcraft_ticket_main",
    "nodriver_tixcraft_keyin_captcha_code",
    "nodriver_tixcraft_toast",
    "nodriver_tixcraft_reload_captcha",
    "nodriver_tixcraft_get_ocr_answer",
    "nodriver_tixcraft_has_captcha",
    "nodriver_tixcraft_submit_without_captcha",
    "nodriver_tixcraft_auto_ocr",
    "nodriver_tixcraft_ticket_main_ocr",
    "nodriver_tixcraft_main",
    "nodriver_ticketmaster_check_ip_block",
]

# Module-level state (replaces global tixcraft_dict)
_state = {}

# Seconds the Ticketmaster check-captcha handler waits for the captcha input:
# the URL flips before the form renders, and nodriver_tixcraft_auto_ocr reads a
# missing input as "no captcha" and ends the OCR loop on the first pass.
CONST_TICKETMASTER_CAPTCHA_WAIT_SEC = 6.0

# Seconds nodriver_fill_verify_form waits for TixCraft's jQuery submit handler
# before submitting anyway (the handler may be undetectable after a site change).
CONST_TIXCRAFT_VERIFY_READY_WAIT_SEC = 3.0

CONST_TIXCRAFT_CAPTCHA_IMAGE_ID = "TicketForm_verifyCode-image"
CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR = "#TicketForm_verifyCode"
CONST_TIXCRAFT_FAST_POLL_INTERVAL = 0.02
CONST_TIXCRAFT_CAPTCHA_ERROR_KEYWORDS = (
    "verification code",
    "incorrect",
    "try again",
    "captcha",
    "wrong code",
    "驗證碼",
    "验证码",
    "認証コード",
    "確認コード",
)

# Stage 6: batch-read all ticket quantity selects in one CDP round-trip.
CONST_TIXCRAFT_TICKET_SELECTS_JS = '''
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
'''


# Keywords that identify serial-number / membership-code / promo-code style
# verify prompts -- i.e. prompts the discount_code setting can actually answer.
# Used as a guard for the discount_code fallback in nodriver_tixcraft_input_check_code
# to avoid wasting an attempt on unrelated questions (math, common knowledge, etc.).
# Match is case-insensitive substring on question_text; covers zh-TW/zh-CN/en/ja/ko.
_SERIAL_CODE_QUESTION_KEYWORDS = (
    "會員",        # zh-TW: member (會員)
    "会员",        # zh-CN: member (会员)
    "序號",        # zh-TW: serial (序號)
    "序号",        # zh-CN: serial (序号)
    "編號",        # zh-TW: ID/number (編號)
    "编号",        # zh-CN: ID/number (编号)
    "員編",        # zh-TW: member ID (員編)
    "会員番号",  # ja: member number (会員番号)
    "シリアル",  # ja: serial (シリアル)
    "회원",        # ko: member (회원)
    "멤버십",  # ko: membership (멤버십)
    "membership",
    "member id",
    "member no",
    "serial",
    "weverse",
    # Promo / discount code prompts (Ticketmaster #promoBox and TixCraft
    # discount gates). These read the same discount_code setting as the
    # member/serial prompts above, so they belong on the same allow list.
    "優惠碼",      # zh-TW: promo code
    "优惠码",      # zh-CN: promo code
    "折扣碼",      # zh-TW: discount code
    "折扣码",      # zh-CN: discount code
    "兌換碼",      # zh-TW: redemption code
    "兑换码",      # zh-CN: redemption code
    "promo",       # also covers "promotion" / "promotional code"
    "discount",
    "coupon",
)

_TIXCRAFT_SOFT_BLOCK_SCOPE_HOSTS = (
    "tixcraft.com",
    "teamear.com",
    "indievox.com",
)


def _is_serial_code_question(question_text):
    if not question_text:
        return False
    text_lower = question_text.lower()
    for kw in _SERIAL_CODE_QUESTION_KEYWORDS:
        if kw.lower() in text_lower:
            return True
    return False


def _should_leave_dialog_to_user(current_url):
    """True when a JS dialog on this page must NOT be answered automatically.

    Checkout dialogs are the user's decision, not the bot's. cdp.page
    .handle_java_script_dialog(accept=True) is the OK button of a confirm(),
    so auto-answering the checkout page's "Are you sure you want to cancel
    your order?" actually cancels the order (issue #378).
    """
    return '/ticket/checkout' in (current_url or '')


def _is_tixcraft_soft_block_scope(url):
    url_lower = (url or "").lower()
    return any(host in url_lower for host in _TIXCRAFT_SOFT_BLOCK_SCOPE_HOSTS)


def _parse_tixcraft_soft_block_delay(config_dict):
    advanced = (config_dict or {}).get("advanced", {})
    raw_value = advanced.get("tixcraft_soft_block_delay", "")

    if raw_value is None:
        return None

    text = str(raw_value).strip()
    if not text:
        return None

    try:
        delay_seconds = int(text)
    except (TypeError, ValueError):
        return None

    if delay_seconds <= 0:
        return None

    return min(delay_seconds, 600)


def _resolve_soft_block_wait_seconds(config_dict, scope_url, default_wait_seconds=None):
    custom_delay = _parse_tixcraft_soft_block_delay(config_dict)
    if custom_delay is not None and _is_tixcraft_soft_block_scope(scope_url):
        return custom_delay, True

    if default_wait_seconds is None:
        default_wait_seconds = random.randint(240, 420)

    return default_wait_seconds, False


def _process_queue_it_state(url, state, current_time):
    """Update queue-it tracking state and decide whether the main loop should pause.

    Returns:
        (should_pause: bool, elapsed_seconds: float | None)
        - should_pause=True means the caller must short-circuit the main loop
          (we're still inside *.queue-it.net).
        - elapsed_seconds is set to the wait duration when this call detects
          the queue has been passed; otherwise None.
    """
    url_lower = (url or "").lower()
    if 'queue-it.net' in url_lower:
        if state.get("queue_it_enter_time") is None:
            state["queue_it_enter_time"] = current_time
        return True, None
    if state.get("queue_it_enter_time") is not None:
        elapsed = current_time - state["queue_it_enter_time"]
        state["queue_it_enter_time"] = None
        return False, elapsed
    return False, None


def _is_page_reload_enabled(config_dict, debug, log_tag):
    """True when auto_reload_page_interval allows a polling reload (issue #396).

    The settings help defines 0 as "disable auto reload", but the date and
    area selection sites, which reload to retry when nothing was selected,
    only skipped the wait before tab.reload(), so 0 still reloaded the page,
    on most of them once per 50ms main-loop pass. A value <= 0 now skips
    those polling reloads. Recovery reloads (TixCraft ticket page, issue
    #174; Ticketmaster after 30 retries, issue #378) do not use this check
    and keep their original behavior.
    The skip is logged once per call site. A site's mark is cleared the next
    time that same site runs with an interval above 0, so a change between
    two values <= 0 is not logged again. The mark is only set while verbose
    is on, so a site that skipped while verbose was off still logs the first
    time verbose is on.
    """
    interval = config_dict.get("advanced", {}).get("auto_reload_page_interval", 0)
    try:
        is_enabled = interval > 0
    except TypeError:
        # Non-numeric value (e.g. a hand-edited string): the Ticketmaster
        # date and area sites swallowed this TypeError inside try/except and
        # did not reload, while the TixCraft date and area sites raised it.
        # Treat it as reload disabled at every polling reload site.
        is_enabled = False
    logged_tags = _state.setdefault("reload_disabled_logged_tags", set())
    if is_enabled:
        logged_tags.discard(log_tag)
        return True
    if debug.enabled and log_tag not in logged_tags:
        debug.log(f"[{log_tag}] auto_reload_page_interval={interval!r}, page reload disabled, staying on this page")
        logged_tags.add(log_tag)
    return False


async def _tixcraft_fast_navigate(tab, target_url):
    """Stage 3/4: trigger CDP Page.navigate without blocking on tab.wait() idle.

    zendriver's tab.get() awaits listener.idle, which stalls 0.5-1.5s while
    banners, fonts, and analytics keep emitting CDP events even after the
    target HTML DOM is already interactive.
    """
    resolved_url = target_url
    if resolved_url.startswith("/"):
        base_url = tab.target.url if hasattr(tab, "target") and tab.target else ""
        if base_url:
            resolved_url = urllib.parse.urljoin(base_url, resolved_url)
    try:
        await tab.send(cdp.page.navigate(resolved_url))
        return True
    except Exception:
        await tab.get(resolved_url)
        return True


async def _tixcraft_wait_url_change(tab, prev_url, config_dict=None, timeout=1.5):
    """Wait until the tab navigates away from prev_url, returning the new URL.

    Reads tab.target.url first (non-blocking even if a JS alert opens) and
    falls back to a shielded location.href check so transitions chain
    immediately without waiting for the 50ms main-loop tick.
    """
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if await check_and_handle_pause(config_dict):
            return ""
        if _state.get("sold_out_cooldown_until", 0) > time.time():
            return ""
        target_url = str(getattr(getattr(tab, "target", None), "url", "") or "")
        if target_url and target_url != prev_url:
            return target_url
        try:
            task = asyncio.create_task(tab.evaluate("window.location.href"))
            cur_url = await asyncio.wait_for(asyncio.shield(task), timeout=0.3)
            if isinstance(cur_url, str) and cur_url and cur_url != prev_url:
                return cur_url
        except Exception:
            pass
        if await asyncio_sleep_with_pause_check(CONST_TIXCRAFT_FAST_POLL_INTERVAL, config_dict):
            return ""
    return ""


async def _tixcraft_wait_and_read_game_list(tab, config_dict=None, timeout=2.0, expected_path=""):
    """Stage 4: wait for #gameList rows and batch-read HTML, data-href, and lang in one JS call."""
    deadline = time.monotonic() + timeout
    expected_path_js = json.dumps(expected_path or "")
    js = f'''
        (() => {{
            const expectedPath = {expected_path_js};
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
        }})()
    '''
    while True:
        try:
            task = asyncio.create_task(tab.evaluate(js))
            res = await asyncio.wait_for(asyncio.shield(task), timeout=0.5)
            if isinstance(res, dict) and res.get("status") in ("rows", "empty"):
                return res
        except Exception:
            pass
        if time.monotonic() >= deadline:
            return {"status": "timeout", "lang": "", "rows": []}
        if await asyncio_sleep_with_pause_check(CONST_TIXCRAFT_FAST_POLL_INTERVAL, config_dict):
            return {"status": "paused", "lang": "", "rows": []}


async def _tixcraft_wait_game_list(tab, config_dict=None, timeout=2.0):
    """Stage 4: wait until #gameList rows appear or the container finishes loading."""
    res = await _tixcraft_wait_and_read_game_list(tab, config_dict=config_dict, timeout=timeout)
    return res.get("status") == "rows"


async def nodriver_tixcraft_redirect(tab, url):
    ret = False
    game_name = ""
    url_split = url.split("/")
    if len(url_split) >= 6:
        # Strip URL fragment/query: tixcraft detail pages carry a tab anchor
        # (e.g. .../activity/detail/26_fireball#intro). Without this the fragment
        # leaks into game_name -> the buy-link selector never matches -> the bot
        # never redirects to /activity/game/ and stalls on the detail page.
        game_name = url_split[5].split("#")[0].split("?")[0]
    if len(game_name) > 0:
        if "/activity/detail/%s" % (game_name,) in url:
            # Issue #278: detail pages are server-side rendered. Until the sale
            # opens there is no anchor to /activity/game/{id}. Redirecting
            # blindly drops the user on an empty gameList page and makes manual
            # F5 look broken. Only redirect once the buy link actually exists.
            selector = 'a[href*="/activity/game/%s"]' % game_name
            js = 'document.querySelector(%s) !== null' % json.dumps(selector)
            has_buy_link = False
            try:
                has_buy_link = await tab.evaluate(js)
            except Exception:
                has_buy_link = False
            if not has_buy_link:
                return ret
            entry_url = url.replace("/activity/detail/", "/activity/game/").split("#")[0]
            print("redirect to new url:", entry_url)
            try:
                # Stage 3/4: fast CDP navigate + single-shot wait & read of #gameList
                await _tixcraft_fast_navigate(tab, entry_url)
                game_res = await _tixcraft_wait_and_read_game_list(
                    tab, timeout=2.5, expected_path="/activity/game/"
                )
                if game_res.get("status") in ("rows", "empty"):
                    _state["prefetched_game_list"] = {
                        "url": entry_url,
                        "result": game_res,
                        "ts": time.time(),
                    }
                ret = True
            except Exception:
                pass
    return ret

# ============================================
# Ticketmaster.com NoDriver Platform Migration
# ============================================
# Foundation Functions (T004-T007)
#

# T004: Parse zone_info JSON from #mapSelectArea
async def nodriver_ticketmaster_parse_zone_info(tab, config_dict):
    """
    Parse zone_info JavaScript variable from #mapSelectArea element.
    Returns: zone_info dict or None if parsing fails
    """
    debug = util.create_debug_logger(config_dict)

    zone_info = None

    # Try method 1: String extraction from innerHTML (get_attribute('innerHTML') returns None
    # because innerHTML is a DOM property, not an HTML attribute — use evaluate instead)
    try:
        mapSelectArea_html = await tab.evaluate(
            "document.getElementById('mapSelectArea')?.innerHTML || ''"
        )

        tag_start = "var zone ="
        tag_end = "fieldImageType"
        if mapSelectArea_html and tag_start in mapSelectArea_html and tag_end in mapSelectArea_html:
            zone_string = mapSelectArea_html.split(tag_start)[1]
            zone_string = zone_string.split(tag_end)[0]
            zone_string = zone_string.strip().rstrip('\n,')

            import json
            zone_info = json.loads(zone_string)
            if debug.enabled:
                debug.log(f"[TICKETMASTER ZONE] Parsed zone_info via string extraction ({len(zone_info)} zones)")
                if len(zone_info) > 0:
                    sample_id = list(zone_info.keys())[0]
                    sample = zone_info[sample_id]
                    if isinstance(sample, dict) and "groupName" in sample:
                        debug.log(f"[TICKETMASTER ZONE] Sample zone '{sample_id}' groupName: {sample['groupName']}")
            return zone_info

    except Exception as exc:
        debug.log(f"[TICKETMASTER ZONE] String extraction failed: {exc}")

    # Try method 2: Direct JavaScript evaluation (fallback)
    try:
        result = await tab.evaluate('''
            (function() {
                // Check if zone variable exists in global scope
                if (typeof zone !== 'undefined') {
                    // IMPORTANT: Use JSON.parse(JSON.stringify()) to serialize RemoteObject to plain JSON
                    // Without this, NoDriver returns CDP RemoteObject format:
                    // {"type": "object", "value": [["key", {"type": "string", "value": "..."}]]}
                    // Instead of standard JSON: {"key": "value"}
                    try {
                        return JSON.parse(JSON.stringify(zone));
                    } catch(e) {
                        console.error('Zone serialization failed:', e);
                        return zone;  // Fallback to RemoteObject if serialization fails
                    }
                }

                // Fallback: Extract from #mapSelectArea innerHTML
                const el = document.querySelector('#mapSelectArea');
                if (!el) return null;

                const html = el.innerHTML;
                const match = html.match(/var zone = ({[\\s\\S]*?});/);
                if (!match) return null;

                try {
                    return JSON.parse(match[1]);
                } catch(e) {
                    console.error('JSON parse failed:', e);
                    return null;
                }
            })();
        ''')

        if result:
            # Convert RemoteObject to standard Python types
            zone_info = convert_remote_object(result)

            if debug.enabled:
                zone_type = "dict" if isinstance(zone_info, dict) else "list"
                debug.log(f"[TICKETMASTER ZONE] Successfully parsed zone_info ({len(zone_info)} zones, type: {zone_type})")
                debug.log(f"[TICKETMASTER ZONE] RemoteObject converted to standard format")

                # Print detailed structure for debugging
                if len(zone_info) > 0:
                    try:
                        # Print sample zone keys (BEFORE json.dumps to avoid serialization issues)
                        if isinstance(zone_info, list):
                            sample = zone_info[0]
                            sample_id = "index_0"

                            # Diagnostic for List format
                            debug.log(f"[TICKETMASTER ZONE] List first item type: {type(sample)}")

                            if isinstance(sample, dict):
                                sample_keys = list(sample.keys())[:10]  # First 10 keys
                                debug.log(f"[TICKETMASTER ZONE] List item keys (first 10): {sample_keys}")

                                # Check for zone_id fields
                                zone_id_field = None
                                for field in ["sectionCode", "id", "zoneId", "areaNo"]:
                                    if field in sample:
                                        zone_id_field = field
                                        debug.log(f"[TICKETMASTER ZONE] Found zone_id field: '{field}' = '{sample.get(field)}'")
                                        break

                                if not zone_id_field:
                                    debug.log(f"[TICKETMASTER ZONE] WARNING: No zone_id field found (sectionCode, id, zoneId, areaNo)")

                            elif isinstance(sample, (list, tuple)):
                                debug.log(f"[TICKETMASTER ZONE] List item is tuple/list with {len(sample)} elements")
                                if len(sample) > 0:
                                    debug.log(f"[TICKETMASTER ZONE] First element type: {type(sample[0])}")
                                    if isinstance(sample[0], str):
                                        debug.log(f"[TICKETMASTER ZONE] First element (zone_id): {sample[0]}")
                                if len(sample) > 1:
                                    debug.log(f"[TICKETMASTER ZONE] Second element type: {type(sample[1])}")
                                    zone_data = sample[1]
                                    if isinstance(zone_data, dict):
                                        # Check if conversion successful
                                        if "groupName" in zone_data:
                                            debug.log(f"[TICKETMASTER ZONE] [OK] groupName found: {zone_data.get('groupName')}")
                                        elif "type" in zone_data and "value" in zone_data:
                                            debug.log(f"[TICKETMASTER ZONE] [FAIL] Still RemoteObject format (has 'type' and 'value' keys)")
                                            # Try to convert again
                                            zone_data = convert_remote_object(zone_data)
                                            # Update in the list
                                            sample[1] = zone_data
                                            zone_info[0] = sample
                                            if "groupName" in zone_data:
                                                debug.log(f"[TICKETMASTER ZONE] [OK] After re-conversion, groupName found: {zone_data.get('groupName')}")
                                        else:
                                            debug.log(f"[TICKETMASTER ZONE] zone_data keys: {list(zone_data.keys())[:10]}")
                            else:
                                debug.log(f"[TICKETMASTER ZONE] WARNING: Unknown list item format")
                        else:
                            # Dict format
                            sample_id = list(zone_info.keys())[0]
                            sample = zone_info[sample_id]
                            debug.log(f"[TICKETMASTER ZONE] Sample zone_id: {sample_id}")

                        sample_keys = list(sample.keys()) if isinstance(sample, dict) else []
                        if sample_keys:
                            debug.log(f"[TICKETMASTER ZONE] Sample structure keys: {sample_keys[:10]}")  # First 10 keys
                    except Exception as diag_exc:
                        debug.log(f"[TICKETMASTER ZONE] Diagnostic logging failed: {diag_exc}")

    except Exception as exc:
        debug.log(f"[TICKETMASTER ZONE] JavaScript evaluation failed: {exc}")

    return zone_info

# T005: Get target area from zone_info (Pure function - no DOM access)
def get_ticketmaster_target_area(config_dict, area_keyword_item, zone_info):
    """
    Match areas from zone_info based on keyword.
    Returns: (is_need_refresh, matched_blocks)
    """
    debug = util.create_debug_logger(config_dict)

    area_auto_select_mode = config_dict.get("area_auto_select", {}).get("mode", "from top to bottom")

    is_need_refresh = False
    matched_blocks = []

    if not zone_info or len(zone_info) == 0:
        return True, None

    # Normalize zone_info to uniform iteration format
    # Dict format: {"zone_id": {...}} → [("zone_id", {...}), ...]
    # List format (3 types):
    #   Type A: [{"sectionCode": "field_C1_B", ...}, {...}] → extract sectionCode as zone_id
    #   Type B: [["field_C1_B", {...}], ...] → unpack tuple/list
    #   Type C: [(zone_id, {...}), ...] → already in correct format

    if isinstance(zone_info, dict):
        # Dict format: standard case
        zone_items = list(zone_info.items())
    elif isinstance(zone_info, list):
        # List format: need to detect which type
        if len(zone_info) == 0:
            zone_items = []
        else:
            first_item = zone_info[0]

            if isinstance(first_item, dict):
                # Type A: List of dicts - extract zone_id from dict
                zone_items = []
                for z in zone_info:
                    if not isinstance(z, dict):
                        continue
                    zone_id = z.get("sectionCode") or z.get("id") or z.get("zoneId") or z.get("areaNo")
                    zone_items.append((zone_id, z))

            elif isinstance(first_item, (list, tuple)) and len(first_item) >= 2:
                # Type B: List of [id, data] pairs
                zone_items = []
                for item in zone_info:
                    if isinstance(item, (list, tuple)) and len(item) >= 2:
                        zone_id = item[0]
                        zone_data = item[1]
                        # Convert RemoteObject if needed
                        if isinstance(zone_data, dict) and "type" in zone_data and "value" in zone_data:
                            zone_data = convert_remote_object(zone_data)
                        zone_items.append((zone_id, zone_data))

            else:
                # Unknown format - fallback to old logic
                debug.log(f"[TICKETMASTER AREA] Unknown zone_info list format, first item type: {type(first_item)}")
                zone_items = [(None, z) for z in zone_info]
    else:
        # Unexpected type
        debug.log(f"[TICKETMASTER AREA] Unexpected zone_info type: {type(zone_info)}")
        zone_items = []

    for zone_id, zone_data in zone_items:
        # Validate zone_data is dict-like (has .get() method)
        if not hasattr(zone_data, 'get'):
            debug.log(f"[TICKETMASTER AREA] zone_data is not dict-like: {type(zone_data)}, skipping")
            continue

        # Fallback: extract zone_id if still None
        if zone_id is None:
            zone_id = zone_data.get("sectionCode") or zone_data.get("id") or zone_data.get("zoneId") or zone_data.get("areaNo")

        row_is_enabled = zone_data.get("areaStatus") != "UNAVAILABLE"

        if not row_is_enabled:
            continue

        # Build row text from zone info
        row_text = ""
        group_name = ""
        description = ""
        try:
            group_name = zone_data.get("groupName", "")
            description = zone_data.get("description", "")
            row_text = group_name + " " + description
            if "price" in zone_data and len(zone_data["price"]) > 0:
                row_text += " " + zone_data["price"][0].get("ticketPrice", "")
        except:
            pass

        if debug.enabled:
            # Show human-readable zone info instead of just zone_id
            display_name = f"{group_name} {description}".strip() if group_name or description else zone_id
            debug.log(f"[TICKETMASTER AREA] Processing zone: {zone_id} ({display_name})")

        if not row_text.strip():
            continue

        # Check exclude keywords
        if util.reset_row_text_if_match_keyword_exclude(config_dict, row_text):
            continue

        # Format and match keywords
        row_text = util.format_keyword_string(row_text)

        is_append_this_row = False
        if area_keyword_item:
            # Must match all keywords (AND logic)
            area_keyword_array = area_keyword_item.split(' ')

            # Word boundary matching function
            import re
            def word_boundary_match(keyword, text):
                """
                Match keyword with word boundary awareness.
                - Single char keywords (like 'I') require word boundaries
                - Multi-char keywords use substring match for flexibility
                """
                formatted_kw = util.format_keyword_string(keyword)
                if len(formatted_kw) <= 2:
                    # Short keywords need word boundary to avoid false positives
                    # e.g., 'I' should not match 'CIRCLE'
                    pattern = r'\b' + re.escape(formatted_kw) + r'\b'
                    return bool(re.search(pattern, text, re.IGNORECASE))
                else:
                    # Longer keywords use substring match
                    return formatted_kw in text

            # Detailed AND logic matching with PASS/FAIL logs
            if debug.enabled:
                keyword_results = []
                for kw in area_keyword_array:
                    match_result = word_boundary_match(kw, row_text)
                    status = "PASS" if match_result else "FAIL"
                    keyword_results.append(f"'{kw}':{status}")

                all_matched = all(
                    word_boundary_match(kw, row_text)
                    for kw in area_keyword_array
                )
                overall_status = "MATCHED" if all_matched else "REJECTED"
                debug.log(f"[TICKETMASTER AREA] AND Match: {zone_id} [{', '.join(keyword_results)}] -> {overall_status}")

            is_append_this_row = all(
                word_boundary_match(kw, row_text)
                for kw in area_keyword_array
            )
        else:
            # No keyword = match all
            is_append_this_row = True

        if is_append_this_row:
            matched_blocks.append(zone_id)

            if area_auto_select_mode == "from top to bottom":
                # Only need first match
                break

    if len(matched_blocks) == 0:
        matched_blocks = None
        is_need_refresh = True

    if matched_blocks:
        debug.log(f"[TICKETMASTER AREA] Matched {len(matched_blocks)} areas: {matched_blocks}")

    return is_need_refresh, matched_blocks

# T006: Get ticket price list (wait for page load)
async def nodriver_ticketmaster_get_ticketPriceList(tab, config_dict):
    """
    Wait for ticketPriceList to load and return the table element.
    Uses official NoDriver API (stable, recommended approach).
    Returns: table element or None

    References:
    - Fixed based on famiticket_nodriver_fixes.md (Phase 4: NoDriver Official API Migration)
    - Issue: tab.evaluate() returns None due to JavaScript Context failure
    - Solution: Use tab.wait_for() and tab.query_selector() instead
    """
    debug = util.create_debug_logger(config_dict)

    try:
        # Phase 1: Wait for mapContainer (basic page load)
        await tab.wait_for(selector='#mapContainer', timeout=5)

        # Ensure DOM references are synchronized (official recommendation)
        await tab

        debug.log("[TICKETMASTER TICKET] mapContainer found")

        # Phase 2: Wait for loading to finish (check if loadingmap disappears)
        # Stage 5: poll at 0.1s instead of 1.0s to cut up to 900ms latency
        start_wait = time.monotonic()
        deadline = start_wait + 10.0
        while True:
            loading = await tab.query_selector('#loadingmap')
            if not loading:
                elapsed = time.monotonic() - start_wait
                if elapsed >= 0.1:
                    debug.log(f"[TICKETMASTER TICKET] Loading finished after {elapsed:.2f}s")
                break
            if time.monotonic() >= deadline:
                debug.log("[TICKETMASTER TICKET] Loading timeout after 10s")
                break
            if await asyncio_sleep_with_pause_check(0.1, config_dict):
                return None

        # Phase 3: Try to find ticketPriceList
        table_element = await tab.query_selector('#ticketPriceList')

        if table_element:
            debug.log("[TICKETMASTER TICKET] Found ticketPriceList table")
            return table_element
        else:
            debug.log("[TICKETMASTER TICKET] ticketPriceList not found, will use zone_info")
            return None

    except asyncio.TimeoutError:
        debug.log("[TICKETMASTER TICKET] Timeout waiting for mapContainer")
        return None
    except Exception as e:
        debug.log(f"[TICKETMASTER TICKET] Error: {e}")
        return None

# ============================================
# User Story 1: Date Auto Select (T009)
# ============================================

async def nodriver_ticketmaster_date_auto_select(tab, config_dict):
    """
    Automatically select event date on Ticketmaster artist page.
    Returns: True if date was clicked, False otherwise
    """
    debug = util.create_debug_logger(config_dict)

    # Read config
    auto_select_mode = config_dict.get("date_auto_select", {}).get("mode", "from top to bottom")
    date_keyword = config_dict.get("date_auto_select", {}).get("date_keyword", "").strip()
    pass_date_is_sold_out_enable = config_dict.get("tixcraft", {}).get("pass_date_is_sold_out", False)
    # The key only exists under "tixcraft" (settings.py get_default_config); every
    # other platform reads it from there too. Reading "kktix" made this always
    # False, so a Ticketmaster page never auto-reloaded while waiting for the
    # sale to open (issue #378).
    auto_reload_coming_soon_page_enable = config_dict.get("tixcraft", {}).get("auto_reload_coming_soon_page", False)

    sold_out_text_list = ["Sold out", "No tickets available"]
    find_ticket_text_list = ['Find tickets', 'See Tickets']

    # Query date list
    # Ticketmaster.sg uses a table structure: #gameList tbody tr
    # Stage 4: poll at 0.1s and exit early when #gameList is already loaded empty
    area_list = None
    start_wait = time.monotonic()
    deadline = start_wait + 5.0
    first_exc_logged = False
    while True:
        try:
            area_list = await tab.query_selector_all('#gameList tbody tr')
            if area_list and len(area_list) > 0:
                debug.log(f"[TICKETMASTER DATE] Found date list after {time.monotonic() - start_wait:.2f}s")
                break
            is_empty_ready = await tab.evaluate(
                "document.readyState === 'complete' && document.querySelector('#gameList') !== null"
            )
            if is_empty_ready is True:
                break
        except Exception as exc:
            if not first_exc_logged:
                debug.log(f"[TICKETMASTER DATE] Waiting for date list to load... ({exc})")
                first_exc_logged = True
        if time.monotonic() >= deadline:
            break
        if await asyncio_sleep_with_pause_check(0.1, config_dict):
            return False

    if not area_list:
        debug.log(f"[TICKETMASTER DATE] Failed to find date list after {time.monotonic() - start_wait:.2f}s")
        return False

    matched_blocks = None
    formated_area_list = []
    formated_area_list_text = []

    if not area_list or len(area_list) == 0:
        debug.log("[TICKETMASTER DATE] No dates found on page")
        return False

    debug.log(f"[TICKETMASTER DATE] Found {len(area_list)} date blocks")

    # Stage 4: batch fetch row HTML in one CDP call (avoids 2x sequential get_html per row)
    all_row_htmls = None
    try:
        all_row_htmls = await tab.evaluate(
            "(() => Array.from(document.querySelectorAll('#gameList tbody tr')).map((r) => r.outerHTML))()"
        )
    except Exception:
        pass

    # Filter date blocks
    for i, row in enumerate(area_list):
        try:
            if all_row_htmls and i < len(all_row_htmls):
                row_html = all_row_htmls[i]
            else:
                row_html = await row.get_html()
            row_text = util.remove_html_tags(row_html)
        except Exception:
            break

        if not row_text:
            continue

        row_is_enabled = False

        # Must contain "See Tickets"
        for text_item in find_ticket_text_list:
            if text_item in row_text:
                row_is_enabled = True
                break

        # Check sold out
        if row_is_enabled and pass_date_is_sold_out_enable:
            for sold_out_item in sold_out_text_list:
                if sold_out_item in row_text:
                    row_is_enabled = False
                    debug.log(f"[TICKETMASTER DATE] Skipping sold out event: {row_text[:60]}...")
                    break

        if row_is_enabled:
            formated_area_list.append(row)
            formated_area_list_text.append(row_text)

    debug.log(f"[TICKETMASTER DATE] {len(formated_area_list)} available dates after filtering")

    # Get date_auto_fallback setting (default: False = strict mode)
    date_auto_fallback = config_dict.get('date_auto_fallback', False)

    # T004-T008: Early return pattern (Feature 003)
    if not date_keyword:
        matched_blocks = formated_area_list
        debug.log(f"[TICKETMASTER DATE KEYWORD] No keyword specified, using all {len(formated_area_list)} dates")
    else:
        # Early return pattern - iterate keywords in priority order
        matched_blocks = []
        target_row_found = False
        keyword_matched_index = -1

        try:
            import json
            import re
            keyword_array = json.loads("[" + date_keyword + "]")

            # T005: Start checking keywords log
            debug.log(f"[TICKETMASTER DATE KEYWORD] Start checking keywords in order: {keyword_array}")
            debug.log(f"[TICKETMASTER DATE KEYWORD] Total keyword groups: {len(keyword_array)}")
            debug.log(f"[TICKETMASTER DATE KEYWORD] Checking against {len(formated_area_list_text)} available dates...")

            # Iterate keywords in priority order (early return)
            for keyword_index, keyword_item_set in enumerate(keyword_array):
                debug.log(f"[TICKETMASTER DATE KEYWORD] Checking keyword #{keyword_index + 1}: {keyword_item_set}")

                # Check all rows for this keyword
                for i, row_text in enumerate(formated_area_list_text):
                    normalized_row_text = re.sub(r'\s+', ' ', row_text)
                    is_match = False

                    if isinstance(keyword_item_set, str):
                        # OR logic: single keyword
                        normalized_keyword = re.sub(r'\s+', ' ', keyword_item_set)
                        is_match = normalized_keyword in normalized_row_text
                    elif isinstance(keyword_item_set, list):
                        # AND logic: all keywords must match
                        normalized_keywords = [re.sub(r'\s+', ' ', kw) for kw in keyword_item_set]
                        match_results = [kw in normalized_row_text for kw in normalized_keywords]
                        is_match = all(match_results)

                        # Detailed AND logic log
                        if debug.enabled:
                            result_strs = [f"'{kw}':{('PASS' if r else 'FAIL')}" for kw, r in zip(keyword_item_set, match_results)]
                            overall = "MATCHED" if is_match else "REJECTED"
                            debug.log(f"[TICKETMASTER DATE KEYWORD] AND Match: [{', '.join(result_strs)}] -> {overall}")

                    if is_match:
                        # T006: Keyword matched - IMMEDIATELY select and stop
                        matched_blocks = [formated_area_list[i]]
                        target_row_found = True
                        keyword_matched_index = keyword_index
                        debug.log(f"[TICKETMASTER DATE KEYWORD] Keyword #{keyword_index + 1} matched: '{keyword_item_set}'")
                        debug.log(f"[TICKETMASTER DATE SELECT] Selected date: {row_text[:80]} (keyword match)")
                        break  # Early Return - stop checking other rows

                if target_row_found:
                    # EARLY RETURN: Stop checking further keywords
                    break

            # T007: All keywords failed log
            if not target_row_found:
                debug.log(f"[TICKETMASTER DATE KEYWORD] All keywords failed to match")

        except Exception as e:
            debug.log(f"[TICKETMASTER DATE KEYWORD] Parsing error: {e}")
            matched_blocks = []

    # Match result summary
    debug.log(f"[TICKETMASTER DATE KEYWORD] ========================================")
    debug.log(f"[TICKETMASTER DATE KEYWORD] Match Summary:")
    debug.log(f"[TICKETMASTER DATE KEYWORD]   Total dates available: {len(formated_area_list) if formated_area_list else 0}")
    debug.log(f"[TICKETMASTER DATE KEYWORD]   Total dates matched: {len(matched_blocks) if matched_blocks else 0}")
    debug.log(f"[TICKETMASTER DATE KEYWORD] ========================================")

    # T018-T020: Conditional fallback based on date_auto_fallback switch
    if matched_blocks is not None and len(matched_blocks) == 0 and date_keyword and formated_area_list is not None and len(formated_area_list) > 0:
        if date_auto_fallback:
            # T018: Fallback enabled - use auto_select_mode
            debug.log(f"[TICKETMASTER DATE FALLBACK] date_auto_fallback=true, triggering auto fallback")
            debug.log(f"[TICKETMASTER DATE FALLBACK] Selecting available date based on date_select_order='{auto_select_mode}'")
            matched_blocks = formated_area_list
        else:
            # T019: Fallback disabled - strict mode
            debug.log(f"[TICKETMASTER DATE FALLBACK] date_auto_fallback=false, fallback is disabled")
            debug.log(f"[TICKETMASTER DATE SELECT] No date selected")

    # Select target
    if formated_area_list is None or len(formated_area_list) == 0:
        target_area = None
    elif matched_blocks is None or len(matched_blocks) == 0:
        target_area = None
    else:
        target_area = util.get_target_item_from_matched_list(matched_blocks, auto_select_mode)

    is_date_clicked = False
    if target_area:
        try:
            # Click "See Tickets" link
            link_element = await target_area.query_selector('a')
            if link_element:
                # Snapshot the tabs that already exist, so only a tab spawned by
                # THIS click is closed afterwards. Closing tabs[1:] wholesale
                # also killed tabs the user had opened themselves to queue other
                # dates (issue #378).
                known_target_ids = set()
                try:
                    for known_tab in tab.browser.tabs:
                        known_id = getattr(getattr(known_tab, "target", None), "target_id", None)
                        if known_id:
                            known_target_ids.add(known_id)
                except Exception:
                    pass

                await link_element.click()
                is_date_clicked = True
                debug.log("[TICKETMASTER DATE] Clicked 'See Tickets' link")

                # Handle new tab (close only what this click opened)
                await asyncio_sleep_with_pause_check(0.15, config_dict)
                for extra_tab in list(tab.browser.tabs):
                    extra_id = getattr(getattr(extra_tab, "target", None), "target_id", None)
                    if not extra_id or extra_id in known_target_ids:
                        continue
                    try:
                        await extra_tab.close()
                        debug.log("[TICKETMASTER DATE] Closed the tab opened by the click")
                    except Exception:
                        pass
                    await asyncio_sleep_with_pause_check(0.05, config_dict)

        except Exception as exc:
            debug.log(f"[TICKETMASTER DATE] Failed to click link: {exc}")

    # Auto reload if no match
    if auto_reload_coming_soon_page_enable and not is_date_clicked and len(formated_area_list) == 0 and _is_page_reload_enabled(config_dict, debug, "TICKETMASTER DATE"):
        debug.log("[TICKETMASTER DATE] No dates available, reloading page...")
        try:
            # Honor the user's refresh interval, the same way the area-select
            # path does. The main loop spins every 50ms, so reloading without a
            # delay here means 2-3 page loads per second while waiting for a
            # sale to open -- exactly what trips Ticketmaster's EPS block
            # (issue #378). asyncio_sleep_with_pause_check keeps the pause button
            # responsive during the wait.
            reload_interval = util.get_reload_interval(config_dict)
            if reload_interval > 0:
                if await asyncio_sleep_with_pause_check(reload_interval, config_dict):
                    return is_date_clicked
            await tab.reload()
            await asyncio_sleep_with_pause_check(0.1, config_dict)
        except Exception:
            pass

    return is_date_clicked

# ============================================
# User Story 2: Area Auto Select (T012)
# ============================================

async def nodriver_ticketmaster_area_auto_select(tab, config_dict, zone_info):
    """
    Automatically select seat area on Ticketmaster ticket page.
    """
    debug = util.create_debug_logger(config_dict)

    area_keyword = config_dict.get("area_auto_select", {}).get("area_keyword", "").strip()

    debug.log(f"[TICKETMASTER AREA] area_keyword: {area_keyword}")

    is_need_refresh = False
    matched_blocks = None

    # Get area_auto_fallback setting (default: False = strict mode)
    area_auto_fallback = config_dict.get("area_auto_fallback", False)

    if area_keyword:
        area_keyword_array = util.parse_keyword_string_to_array(area_keyword)

        debug.log(f"[TICKETMASTER AREA] Parsed keyword groups: {area_keyword_array}")

        # Early Return Pattern: Try each keyword group with priority
        for idx, area_keyword_item in enumerate(area_keyword_array):
            debug.log(f"[TICKETMASTER AREA] Trying keyword group {idx + 1}/{len(area_keyword_array)}: '{area_keyword_item}'")

            is_need_refresh, matched_blocks = get_ticketmaster_target_area(config_dict, area_keyword_item, zone_info)

            if not is_need_refresh and matched_blocks:
                # Found match - Early Return
                debug.log(f"[TICKETMASTER AREA] Early Return: keyword group {idx + 1} matched {len(matched_blocks)} area(s)")
                break
            else:
                debug.log(f"[TICKETMASTER AREA] Keyword group {idx + 1} had no matches, trying next...")

        # Conditional fallback: only match all if area_auto_fallback is enabled
        if is_need_refresh:
            if area_auto_fallback:
                debug.log("[TICKETMASTER AREA] Fallback enabled: selecting from all available areas")
                is_need_refresh, matched_blocks = get_ticketmaster_target_area(config_dict, "", zone_info)
            else:
                debug.log("[TICKETMASTER AREA] Strict mode: no keyword match, will refresh page")
                # Keep is_need_refresh = True, matched_blocks = None
    else:
        # Empty keyword = match all
        is_need_refresh, matched_blocks = get_ticketmaster_target_area(config_dict, "", zone_info)

    # Select target
    auto_select_mode = config_dict.get("area_auto_select", {}).get("mode", "from top to bottom")
    target_area = util.get_target_item_from_matched_list(matched_blocks, auto_select_mode)

    if target_area:
        try:
            # Execute JavaScript to select area
            click_area_javascript = f'areaTicket("{target_area}", "map");'
            debug.log(f"[TICKETMASTER AREA] Executing: {click_area_javascript}")

            await tab.evaluate(click_area_javascript)

            # Wait for AJAX to load ticketPriceList (areaTicket executes AJAX request)
            # Stage 5: poll at 0.1s instead of sleeping a blind 1.0s before first check
            start_wait = time.monotonic()
            deadline = start_wait + 5.0
            while True:
                price_list = await tab.query_selector('#ticketPriceList')
                if price_list:
                    debug.log(f"[TICKETMASTER AREA] ticketPriceList loaded after {time.monotonic() - start_wait:.2f}s")
                    break
                if time.monotonic() >= deadline:
                    debug.log("[TICKETMASTER AREA] Timeout waiting for ticketPriceList (5s)")
                    break
                if await asyncio_sleep_with_pause_check(0.1, config_dict):
                    return

            debug.log(f"[TICKETMASTER AREA] Selected zone: {target_area}")

        except Exception as exc:
            debug.log(f"[TICKETMASTER AREA] Failed to execute JavaScript: {exc}")

    # Auto refresh if needed (only when keyword is specified but no match)
    if is_need_refresh:
        # Check if area_keyword is empty (empty = should match all areas)
        area_keyword = config_dict.get("area_auto_select", {}).get("area_keyword", "").strip()

        if area_keyword and _is_page_reload_enabled(config_dict, debug, "TICKETMASTER AREA"):
            # Keyword specified but no match → might need to wait for availability
            debug.log("[TICKETMASTER AREA] No areas matched keyword, reloading page...")
            try:
                reload_interval = util.get_reload_interval(config_dict)
                if reload_interval > 0:
                    if await asyncio_sleep_with_pause_check(reload_interval, config_dict):
                        return
                await tab.reload()
            except Exception:
                pass
        elif not area_keyword:
            # No keyword but no areas → likely a data parsing issue, don't reload
            debug.log("[TICKETMASTER AREA] No areas available (possible zone_info parsing issue)")
            # Let next function (assign_ticket_number) handle it

# ============================================
# User Story 3: Ticket Number Assignment (T015-T016)
# ============================================

async def nodriver_ticketmaster_assign_ticket_number(tab, config_dict):
    """
    Automatically set ticket number on Ticketmaster ticket page.
    Caller is responsible for area selection before calling this function.
    Returns True if ticket number was set, False otherwise.
    """
    debug = util.create_debug_logger(config_dict)

    # Get ticket price list (area must already be selected by caller)
    table_select = await nodriver_ticketmaster_get_ticketPriceList(tab, config_dict)
    if not table_select:
        return False

    # Find select element
    select_element = None
    try:
        select_element = await table_select.query_selector('select')
    except Exception as exc:
        debug.log(f"[TICKETMASTER TICKET] Failed to find select: {exc}")
        return False

    if not select_element:
        debug.log("[TICKETMASTER TICKET] No select element found")
        return False

    # Update element to sync attributes
    try:
        await select_element.update()
    except:
        pass

    # Check if element is enabled
    try:
        select_attrs = select_element.attrs or {}
        is_disabled = 'disabled' in select_attrs
        if is_disabled:
            debug.log("[TICKETMASTER TICKET] Select element is disabled")
            return False
    except Exception as exc:
        debug.log(f"[TICKETMASTER TICKET] Failed to check disabled status: {exc}")
        pass

    # Ticketmaster shares the TixCraft backend but has its own DOM, so it needs
    # its own allow_less_tickets handling (the TixCraft path lives in
    # nodriver_ticket_number_select_fill).
    ticket_number = str(config_dict.get("ticket_number", 1))
    allow_less_tickets = config_dict.get("tixcraft", {}).get("allow_less_tickets", False)

    # Check current value (zendriver evaluate returns Python values directly)
    select_attrs = select_element.attrs or {}
    selector_id = select_attrs.get('id')
    current_value = None
    if selector_id:
        try:
            current_value = await tab.evaluate(f'''
                (function() {{
                    const selectEl = document.getElementById('{selector_id}');
                    if (selectEl && selectEl.selectedIndex >= 0) {{
                        return selectEl.options[selectEl.selectedIndex].text;
                    }}
                    return null;
                }})();
            ''')
        except:
            pass

    if current_value and current_value != "0" and current_value.isnumeric():
        # A leftover value from an earlier round (or from the site itself) must
        # still satisfy the target, otherwise the order is submitted with the
        # wrong count. Only accept fewer tickets when the user opted in.
        current_count = int(current_value)
        target_count = int(ticket_number)
        is_acceptable = (current_count == target_count) or (
            allow_less_tickets and 0 < current_count < target_count
        )
        if is_acceptable:
            debug.log(f"[TICKETMASTER TICKET] Ticket number already set to: {current_value}")
            try:
                auto_mode_button = await tab.query_selector('#autoMode')
                if auto_mode_button:
                    await auto_mode_button.click()
                    debug.log("[TICKETMASTER TICKET] Clicked #autoMode button")
            except:
                pass
            return True
        debug.log(f"[TICKETMASTER TICKET] Existing ticket number {current_value} "
                  f"does not satisfy target {ticket_number}, re-selecting")

    try:
        # Get select element ID for JavaScript manipulation
        select_attrs = select_element.attrs or {}
        selector_id = select_attrs.get('id')
        if not selector_id:
            debug.log("[TICKETMASTER TICKET] Select element has no id attribute")
            return False

        # Dump all option texts for debugging
        option_texts = await tab.evaluate(f'''
            (function(elementId) {{
                const selectEl = document.getElementById(elementId);
                if (!selectEl) return [];
                return Array.from(selectEl.options).map(o => o.text + '|' + o.value);
            }})('{selector_id}');
        ''')
        debug.log(f"[TICKETMASTER TICKET] Available options: {option_texts}")

        # Use JavaScript to set select value. Without allow_less_tickets the exact
        # count is mandatory; with it, fall back to the largest count BELOW the
        # target (never above it -- that would buy more than the user asked for).
        result = await tab.evaluate(f'''
            (function(elementId, targetText, targetCount, allowLess) {{
                const selectEl = document.getElementById(elementId);
                if (!selectEl) {{
                    return {{ success: false, error: "Element not found" }};
                }}
                const options = selectEl.options;
                // Try exact text match first
                for (let i = 0; i < options.length; i++) {{
                    if (options[i].text === targetText) {{
                        selectEl.selectedIndex = i;
                        selectEl.dispatchEvent(new Event('change', {{ bubbles: true }}));
                        return {{ success: true, value: options[i].value, selected: options[i].text }};
                    }}
                }}
                if (!allowLess) {{
                    return {{ success: false, error: "Exact ticket count unavailable" }};
                }}
                // Fallback: largest available count below the target
                let maxIdx = -1;
                let maxVal = 0;
                for (let i = 0; i < options.length; i++) {{
                    const v = parseInt(options[i].value);
                    if (!isNaN(v) && v > 0 && v < targetCount && v > maxVal) {{
                        maxVal = v;
                        maxIdx = i;
                    }}
                }}
                if (maxIdx >= 0) {{
                    selectEl.selectedIndex = maxIdx;
                    selectEl.dispatchEvent(new Event('change', {{ bubbles: true }}));
                    return {{ success: true, value: options[maxIdx].value, selected: options[maxIdx].text, fallback: true }};
                }}
                return {{ success: false, error: "Option not found" }};
            }})({json.dumps(selector_id)}, {json.dumps(ticket_number)}, {json.dumps(int(ticket_number))}, {json.dumps(bool(allow_less_tickets))});
        ''')

        if result and result.get('success'):
            selected = result.get('selected', ticket_number)
            if result.get('fallback'):
                debug.log(f"[TICKETMASTER TICKET] Exact '{ticket_number}' not found, "
                          f"allow_less_tickets enabled, selected: {selected}")
            else:
                debug.log(f"[TICKETMASTER TICKET] Set ticket number to: {selected}")

            # Click autoMode button immediately (change event is synchronous)
            try:
                auto_mode_button = await tab.query_selector('#autoMode')
                if auto_mode_button:
                    await auto_mode_button.click()
                    debug.log("[TICKETMASTER TICKET] Clicked #autoMode button")
            except Exception:
                pass
            return True
        else:
            debug.log(f"[TICKETMASTER TICKET] Failed to set ticket number: {result.get('error') if result else 'no result'}")
            return False

    except Exception as exc:
        debug.log(f"[TICKETMASTER TICKET] Exception setting ticket number: {exc}")
        return False

# ============================================
# User Story 4: Captcha Handling (T019)
# ============================================

async def _wait_for_captcha_input(tab):
    """True once #TicketForm_verifyCode exists, within the wait limit.

    Polls on wall-clock time, so pressing pause mid-wait neither shortens it
    nor gives up early; the OCR loop handles pause. Each poll catches its own
    error: a CDP error while the form is still rendering means "not yet".
    tab.wait_for re-raises those and would give up on the first one.
    """
    deadline = time.monotonic() + CONST_TICKETMASTER_CAPTCHA_WAIT_SEC
    while True:
        try:
            if await tab.query_selector('#TicketForm_verifyCode'):
                return True
        except Exception:
            pass
        if time.monotonic() >= deadline:
            return False
        await asyncio.sleep(0.1)


async def nodriver_ticketmaster_captcha(tab, config_dict, ocr, captcha_browser):
    """
    Handle captcha on Ticketmaster check-captcha page.
    Returns: True if captcha was handled, False otherwise
    """
    debug = util.create_debug_logger(config_dict)

    # Check agree checkbox
    for _ in range(2):
        is_checked = await nodriver_check_checkbox(tab, '#TicketForm_agree')
        if is_checked:
            debug.log("[TICKETMASTER CAPTCHA] Checked TicketForm_agree")
            break

    # Alert state tracked by event handler
    alert_state = {"detected": False, "message": ""}

    async def on_captcha_alert(event: cdp.page.JavascriptDialogOpening):
        alert_state["detected"] = True
        alert_state["message"] = event.message
        debug.log(f"[TICKETMASTER CAPTCHA] Alert event: '{event.message[:60]}'")

        # This handler is registered on the check-captcha page but never removed
        # (zendriver's tab.remove_handlers drops EVERY handler of the type,
        # including the global one), so it stays alive for the rest of the
        # session. Without the guards below it answered OK to the checkout
        # page's "cancel your order?" confirm and cancelled the order (#378).
        if os.path.exists(util.get_instance_state_path(CONST_MAXBOT_INT28_FILE)):
            return
        # tab.target.url is the CDP-cached value; js_dumps would hang here
        # because an open dialog blocks JavaScript execution.
        current_url = tab.target.url if hasattr(tab, 'target') and tab.target else ""
        if _should_leave_dialog_to_user(current_url):
            debug.log("[TICKETMASTER CAPTCHA] Alert on checkout page, NOT auto-dismissing")
            return

        # Dismiss the alert immediately to prevent blocking
        try:
            await tab.send(cdp.page.handle_java_script_dialog(accept=True))
            debug.log("[TICKETMASTER CAPTCHA] Alert auto-dismissed by handler")
        except:
            pass

    # Register handler for this captcha session
    tab.add_handler(cdp.page.JavascriptDialogOpening, on_captcha_alert)

    # Handle captcha
    if not config_dict.get("ocr_captcha", {}).get("enable", False):
        # OCR disabled - manual input
        await nodriver_tixcraft_keyin_captcha_code(tab, answer="", auto_submit=False, config_dict=config_dict)
        return False
    else:
        # OCR enabled - auto recognition
        previous_answer = None
        current_url = tab.target.url
        fail_count = 0
        total_fail_count = 0

        # The caller marks this URL done once we return, so an input that has
        # not rendered yet must be waited for here, not skipped.
        # Canvas reader already awaits image decode, so no blind post-input sleep.
        if not await _wait_for_captcha_input(tab):
            print("[TICKETMASTER CAPTCHA] Captcha input did not appear. "
                  "Please enter the captcha manually.")
            return False

        for redo_ocr in range(99):
            try:
                alert_state["detected"] = False  # Reset before each attempt

                away_from_keyboard_enable = config_dict.get("ocr_captcha", {}).get("force_submit", False)
                ocr_captcha_image_source = config_dict.get("ocr_captcha", {}).get("image_source", "canvas")
                domain_name = tab.target.url.split('/')[2]

                # Call tixcraft_auto_ocr for captcha recognition
                is_need_redo_ocr, previous_answer, is_form_submitted = await nodriver_tixcraft_auto_ocr(
                    tab, config_dict, ocr, away_from_keyboard_enable, previous_answer,
                    captcha_browser, ocr_captcha_image_source, domain_name
                )

                if is_form_submitted:
                    debug.log("[TICKETMASTER CAPTCHA] Form submitted")

                    # Stage 7: poll alert or URL transition at 0.1s (exit immediately on navigation)
                    navigated = False
                    for _ in range(20):
                        if await asyncio_sleep_with_pause_check(0.1, config_dict):
                            return True
                        if alert_state["detected"]:
                            break
                        if tab.target and tab.target.url != current_url:
                            navigated = True
                            break

                    if navigated:
                        debug.log("[TICKETMASTER CAPTCHA] URL changed after submit, exiting OCR loop")
                        break

                    debug.log(f"[TICKETMASTER CAPTCHA] alert_state={alert_state}")

                    error_detected = alert_state["detected"]

                    # If alert was detected (already dismissed by handler), retry OCR
                    if error_detected:
                        debug.log("[TICKETMASTER CAPTCHA] Captcha error detected, retrying...")

                        await nodriver_tixcraft_reload_captcha(tab, domain_name, config_dict)
                        previous_answer = None
                        fail_count = 0
                        total_fail_count += 1

                        if total_fail_count >= 15:
                            print("[TICKETMASTER CAPTCHA] Failed 15 times. Manual input required.")
                            await nodriver_tixcraft_keyin_captcha_code(tab, config_dict=config_dict)
                            break

                        continue

                    # Check for Ticketmaster custom error modal (not native alert)
                    # The modal shows "The verification code that you entered is incorrect"
                    try:
                        # Check for modal overlay or dialog
                        modal_result = await tab.evaluate('''
                            (function() {
                                // Check for visible modal or alert dialog
                                const modals = document.querySelectorAll('.modal, .alert, [role="dialog"], [role="alertdialog"]');
                                for (const modal of modals) {
                                    if (modal.offsetParent !== null || getComputedStyle(modal).display !== 'none') {
                                        return {
                                            found: true,
                                            text: modal.innerText || modal.textContent
                                        };
                                    }
                                }
                                // Also check for any visible buttons that might be confirm/OK
                                const buttons = document.querySelectorAll('button');
                                for (const btn of buttons) {
                                    const text = btn.innerText || btn.textContent;
                                    if ((text.includes('確定') || text.includes('OK') || text.includes('Try again')) &&
                                        btn.offsetParent !== null) {
                                        return {
                                            found: true,
                                            buttonSelector: 'button'
                                        };
                                    }
                                }
                                return { found: false };
                            })();
                        ''')

                        # Handle CDP RemoteObject format (may return as list or dict)
                        modal_content = None
                        if modal_result:
                            if isinstance(modal_result, dict):
                                modal_content = modal_result
                            elif isinstance(modal_result, list) and len(modal_result) > 0:
                                # CDP sometimes returns [{'type': 'object', 'value': {...}}]
                                first_item = modal_result[0]
                                if isinstance(first_item, dict):
                                    if 'value' in first_item:
                                        modal_content = first_item.get('value', {})
                                    else:
                                        modal_content = first_item

                        if modal_content and isinstance(modal_content, dict) and modal_content.get('found'):
                            error_detected = True
                            debug.log(f"[TICKETMASTER CAPTCHA] Error modal detected")

                            # Try to click confirm/OK button to dismiss modal
                            dismiss_result = await tab.evaluate('''
                                (function() {
                                    // Find and click confirm button
                                    const buttons = document.querySelectorAll('button');
                                    for (const btn of buttons) {
                                        const text = btn.innerText || btn.textContent;
                                        if (text.includes('確定') || text.includes('OK') || text.includes('Try again')) {
                                            btn.click();
                                            return true;
                                        }
                                    }
                                    // Try to find any primary button
                                    const primaryBtn = document.querySelector('.btn-primary, [type="button"]');
                                    if (primaryBtn) {
                                        primaryBtn.click();
                                        return true;
                                    }
                                    return false;
                                })();
                            ''')

                            # Handle CDP RemoteObject format
                            dismiss_success = False
                            if dismiss_result is True:
                                dismiss_success = True
                            elif isinstance(dismiss_result, list) and len(dismiss_result) > 0:
                                dismiss_success = dismiss_result[0] is True or dismiss_result[0] == True

                            if debug.enabled:
                                if dismiss_success:
                                    debug.log("[TICKETMASTER CAPTCHA] Error modal dismissed, will retry OCR")
                                else:
                                    debug.log("[TICKETMASTER CAPTCHA] Could not dismiss modal")

                            # Reload captcha for new image (awaits full image load)
                            await nodriver_tixcraft_reload_captcha(tab, domain_name, config_dict)
                            previous_answer = None
                            fail_count = 0
                            total_fail_count += 1

                            # Check retry limit
                            if total_fail_count >= 15:
                                print("[TICKETMASTER CAPTCHA] OCR failed 15 times after error modal. Please enter captcha manually.")
                                await nodriver_tixcraft_keyin_captcha_code(tab, config_dict=config_dict)
                                break

                            continue  # Retry OCR

                    except Exception as modal_exc:
                        debug.log(f"[TICKETMASTER CAPTCHA] Error checking modal: {modal_exc}")

                    # No error modal detected, form submitted successfully
                    if not error_detected:
                        break

                if not away_from_keyboard_enable:
                    break

                if not is_need_redo_ocr:
                    break

                # Track failures and handle retry limits
                fail_count += 1
                total_fail_count += 1

                debug.log(f"[TICKETMASTER CAPTCHA] Fail count: {fail_count}, Total fails: {total_fail_count}")

                # Check if total failures reached 15, switch to manual input mode
                if total_fail_count >= 15:
                    print("[TICKETMASTER CAPTCHA] OCR failed 15 times. Please enter captcha manually.")
                    await nodriver_tixcraft_keyin_captcha_code(tab, config_dict=config_dict)
                    break

                # Refresh captcha after 3 consecutive failures (reload awaits image decode)
                if fail_count >= 3:
                    debug.log("[TICKETMASTER CAPTCHA] 3 consecutive failures, reloading captcha...")
                    await nodriver_tixcraft_reload_captcha(tab, domain_name, config_dict)
                    fail_count = 0
                    previous_answer = None  # Reset to allow fresh OCR
                else:
                    if await asyncio_sleep_with_pause_check(0.1, config_dict):
                        break

                # Check if URL changed
                new_url = tab.target.url
                if new_url != current_url:
                    debug.log("[TICKETMASTER CAPTCHA] URL changed, stopping OCR loop")
                    break

            except Exception as exc:
                debug.log(f"[TICKETMASTER CAPTCHA] OCR error: {exc}")
                break

        return True

async def nodriver_ticketmaster_promo(tab, config_dict, fail_list):
    question_selector = '#promoBox'
    return await nodriver_tixcraft_input_check_code(tab, config_dict, fail_list, question_selector)

async def nodriver_tixcraft_verify(tab, config_dict, fail_list):
    question_selector = '.zone-verify'
    return await nodriver_tixcraft_input_check_code(tab, config_dict, fail_list, question_selector)

async def nodriver_fill_verify_form(tab, config_dict, inferred_answer_string, fail_list, input_text_css, next_step_button_css, submit_by_enter, check_input_interval):
    """
    NoDriver version of fill_common_verify_form for TixCraft verification.

    Fills verification form input and submits the answer.

    Args:
        tab: NoDriver tab object
        config_dict: Configuration dictionary
        inferred_answer_string: Answer to fill in
        fail_list: List of failed answers
        input_text_css: CSS selector for input field
        next_step_button_css: CSS selector for submit button (optional)
        submit_by_enter: Whether to submit by pressing Enter
        check_input_interval: Interval to wait when no answer

    Returns:
        tuple[bool, list]: (is_answer_sent, updated fail_list)
    """
    debug = util.create_debug_logger(config_dict)

    is_answer_sent = False

    try:
        # Check if input field exists and get current value
        selector_js = json.dumps(input_text_css)
        input_info = await tab.evaluate(f'''
            (() => {{
                const input = document.querySelector({selector_js});
                if (input) {{
                    const form = input.closest("form");
                    const $ = window.jQuery;
                    const events = (form && $ && $._data) ? ($._data(form, "events") || {{}}) : {{}};
                    return {{
                        exists: true,
                        value: input.value || "",
                        ready: document.readyState === "complete" || !!events.submit,
                        page: performance.timeOrigin
                    }};
                }}
                return {{ exists: false, value: "", ready: false }};
            }})()
        ''')
        input_info = util.parse_nodriver_result(input_info)

        if not input_info or not input_info.get('exists', False):
            debug.log("[VERIFY FORM] Input field not found:", input_text_css)
            return is_answer_sent, fail_list

        # TixCraft binds the ajax submit handler on jQuery ready. Submitting
        # before that posts the form natively: the page reloads, no alert
        # appears, and the answer is already in fail_list, so it never resends.
        # The wait is capped per document (timeOrigin) so a site change that
        # hides the handler does not block submitting forever.
        if len(inferred_answer_string) > 0 and not input_info.get('ready', False):
            page_id = input_info.get('page')
            ready_wait = _state.get("verify_ready_wait")
            if not ready_wait or ready_wait[0] != page_id:
                ready_wait = (page_id, time.time())
                _state["verify_ready_wait"] = ready_wait
            if time.time() - ready_wait[1] < CONST_TIXCRAFT_VERIFY_READY_WAIT_SEC:
                debug.log("[VERIFY FORM] Page still loading, waiting before submit")
                await asyncio_sleep_with_pause_check(min(0.05, check_input_interval), config_dict)
                return is_answer_sent, fail_list
            debug.log(f"[VERIFY FORM] Submit handler not detected after {CONST_TIXCRAFT_VERIFY_READY_WAIT_SEC:.0f}s, submitting anyway")
        else:
            _state.pop("verify_ready_wait", None)

        inputed_value = input_info.get('value', '')

        debug.log(f"[VERIFY FORM] Current input value: '{inputed_value}'")
        debug.log(f"[VERIFY FORM] Answer to fill: '{inferred_answer_string}'")

        if len(inferred_answer_string) > 0:
            # Fill the answer if different from current value
            if inputed_value != inferred_answer_string:
                # Stage 8: fill via shared native input setter and verify
                filled_ok = await tab.evaluate(f'''
                    (() => {{
                        {CONST_NATIVE_INPUT_SETTER_JS}
                        const input = document.querySelector({selector_js});
                        if (!input || input.disabled) return false;
                        return setNativeInputValue(input, {json.dumps(inferred_answer_string)});
                    }})()
                ''')
                if filled_ok is not True:
                    debug.log("[VERIFY FORM] Native input setter did not confirm value, skipping submit")
                    return is_answer_sent, fail_list
                debug.log(f"[VERIFY FORM] Filled answer: {inferred_answer_string}")

            # Submit the form
            pre_submit_url = tab.target.url if hasattr(tab, "target") and tab.target else ""
            is_button_clicked = False

            if submit_by_enter:
                # Submit by pressing Enter
                await tab.evaluate(f'''
                    (() => {{
                        const input = document.querySelector({selector_js});
                        if (input) {{
                            const event = new KeyboardEvent('keydown', {{
                                key: 'Enter',
                                code: 'Enter',
                                keyCode: 13,
                                which: 13,
                                bubbles: true
                            }});
                            input.dispatchEvent(event);

                            // Also try form submit
                            const form = input.closest('form');
                            if (form) {{
                                form.submit();
                            }}
                        }}
                    }})()
                ''')
                is_button_clicked = True
                debug.log("[VERIFY FORM] Submitted by Enter key")
            elif len(next_step_button_css) > 0:
                # Click the submit button
                try:
                    btn = await tab.query_selector(next_step_button_css)
                    if btn:
                        await btn.click()
                        is_button_clicked = True
                        debug.log(f"[VERIFY FORM] Clicked submit button: {next_step_button_css}")
                except Exception as btn_exc:
                    debug.log(f"[VERIFY FORM] Failed to click button: {btn_exc}")

            if is_button_clicked:
                _state.pop("verify_ready_wait", None)
                is_answer_sent = True
                fail_list.append(inferred_answer_string)
                debug.log(f"[VERIFY FORM] Answer sent, attempt #{len(fail_list)}")

                # Stage 8: exit immediately on URL transition instead of a blind 300ms sleep
                for _ in range(5):
                    if await asyncio_sleep_with_pause_check(0.05, config_dict):
                        break
                    cur_url = tab.target.url if hasattr(tab, "target") and tab.target else ""
                    if pre_submit_url and cur_url and cur_url != pre_submit_url:
                        break
        else:
            # No answer to fill, just focus the input
            if len(inputed_value) == 0:
                await tab.evaluate(f'''
                    (() => {{
                        const input = document.querySelector({selector_js});
                        if (input && document.activeElement !== input) {{
                            input.focus();
                        }}
                    }})()
                ''')
                await asyncio_sleep_with_pause_check(check_input_interval, config_dict)
                debug.log("[VERIFY FORM] No answer, focused input field")

    except Exception as exc:
        debug.log(f"[VERIFY FORM] Error: {exc}")

    return is_answer_sent, fail_list

async def nodriver_tixcraft_input_check_code(tab, config_dict, fail_list, question_selector):
    debug = util.create_debug_logger(config_dict)

    answer_list = []

    question_text = await nodriver_get_text_by_selector(tab, question_selector, 'innerText')
    if len(question_text) > 0:
        write_question_to_file(question_text)

        answer_list = util.get_answer_list_from_user_guess_string(config_dict, CONST_MAXBOT_ANSWER_ONLINE_FILE)
        if len(answer_list)==0:
            if config_dict["advanced"]["auto_guess_options"]:
                # Note: guess_tixcraft_question() doesn't use the driver parameter
                answer_list = util.guess_tixcraft_question(None, question_text, config_dict)

        # Fallback: use discount_code as final answer when user_guess_string is empty
        # and auto_guess_options yielded no result. Covers serial-number style prompts
        # (e.g. Weverse Presale MY MEMBERSHIP) and promo-code gates (Ticketmaster
        # #promoBox) where users naturally fill the discount code field rather than
        # the answer dictionary.
        # Guard: only trigger for member/serial/promo style prompts so the
        # discount_code is not wasted on unrelated questions (math, trivia, etc.).
        if len(answer_list)==0:
            discount_code_fallback = (config_dict["advanced"].get("discount_code") or "").strip()
            if discount_code_fallback and _is_serial_code_question(question_text):
                debug.log("[VERIFY] Using discount_code as serial-code fallback answer")
                answer_list = [discount_code_fallback]

        inferred_answer_string = ""
        for answer_item in answer_list:
            if not answer_item in fail_list:
                inferred_answer_string = answer_item
                break

        debug.log("inferred_answer_string:", inferred_answer_string)
        debug.log("answer_list:", answer_list)

        # PS: auto-focus() when empty inferred_answer_string with empty inputed text value.
        input_text_css = "input[name='checkCode']"
        next_step_button_css = "button.btn.btn-primary"
        submit_by_enter = False
        check_input_interval = 0.2
        is_answer_sent, fail_list = await nodriver_fill_verify_form(tab, config_dict, inferred_answer_string, fail_list, input_text_css, next_step_button_css, submit_by_enter, check_input_interval)

    return fail_list

async def nodriver_tixcraft_date_auto_select(tab, url, config_dict, domain_name):
    debug = util.create_debug_logger(config_dict)

    # Issue #188: Check sold out cooldown before proceeding
    if _state and _state.get("sold_out_cooldown_until", 0) > time.time():
        remaining = _state["sold_out_cooldown_until"] - time.time()
        debug.log(f"[DATE SELECT] Sold out cooldown active, waiting {remaining:.1f}s...")
        if await asyncio_sleep_with_pause_check(remaining, config_dict):
            return False
        _state["sold_out_cooldown_until"] = 0  # Reset after waiting

    # T003: Check main switch (defensive programming)
    if not config_dict["date_auto_select"]["enable"]:
        debug.log("[DATE SELECT] Main switch is disabled, skipping date selection")
        return False

    # read config
    auto_select_mode = config_dict["date_auto_select"]["mode"]
    date_keyword = config_dict["date_auto_select"]["date_keyword"].strip()
    date_auto_fallback = config_dict.get('date_auto_fallback', False)  # T017: Safe access for new field (default: strict mode)
    pass_date_is_sold_out_enable = config_dict["tixcraft"]["pass_date_is_sold_out"]
    auto_reload_coming_soon_page_enable = config_dict["tixcraft"]["auto_reload_coming_soon_page"]

    sold_out_text_list = ["選購一空","已售完","No tickets available","Sold out","空席なし","完売した"]
    find_ticket_text_list = ['立即訂購','Find tickets', 'Start ordering','お申込みへ進む']

    # Stage 4: skip duplicate navigation while an in-flight redirect from this URL is pending
    if (
        _state.get("date_nav_until", 0) > time.time()
        and _state.get("date_nav_url", "") == url
    ):
        debug.log("[DATE SELECT] Navigation already in flight, waiting for page change")
        return False

    game_name = ""
    if "/activity/game/" in url:
        url_split = url.split("/")
        if len(url_split) >= 6:
            game_name = url_split[5]

    check_game_detail = "/activity/game/%s" % (game_name,) in url

    all_row_meta = []
    if check_game_detail:
        # Stage 4: reuse pre-fetched game list from detail->game redirect or wait & read in one call
        prefetched = _state.pop("prefetched_game_list", None)
        game_res = None
        if (
            isinstance(prefetched, dict)
            and prefetched.get("url") == url
            and (time.time() - prefetched.get("ts", 0)) < 2.0
        ):
            game_res = prefetched.get("result")
        if not isinstance(game_res, dict):
            game_res = await _tixcraft_wait_and_read_game_list(tab, config_dict, timeout=2.0)
        all_row_meta = game_res.get("rows") or []
        if game_res.get("lang"):
            _state["html_lang"] = game_res["lang"]

    # Language detection for coming soon
    is_coming_soon = False
    coming_soon_conditions = {
        'en-US': [' day(s)', ' hrs.',' min',' sec',' till sale starts!','0',':','/'],
        'zh-TW': ['開賣','剩餘',' 天',' 小時',' 分鐘',' 秒','0',':','/','20'],
        'ja': ['発売開始', ' 日', ' 時間',' 分',' 秒','0',':','/','20']
    }

    if 'html_lang' not in _state:
        try:
            _state['html_lang'] = await tab.evaluate('document.documentElement.lang') or 'en-US'
        except Exception:
            _state['html_lang'] = 'en-US'
    html_lang = _state['html_lang']

    coming_soon_condictions_list = coming_soon_conditions.get(html_lang, coming_soon_conditions['en-US'])

    matched_blocks = None
    formated_area_list = None
    row_href_by_index = {}

    if all_row_meta:
        formated_area_list = []
        formated_area_list_text = []
        for i, meta in enumerate(all_row_meta):
            try:
                row_html = meta.get('html', '')
                cached_href = meta.get('dataHref', '')
                if cached_href:
                    row_href_by_index[i] = cached_href
                row_text = util.remove_html_tags(row_html)
            except Exception:
                break

            if row_text and not util.reset_row_text_if_match_keyword_exclude(config_dict, row_text):
                # Check coming soon
                if all(cond in row_text for cond in coming_soon_condictions_list):
                    is_coming_soon = True
                    debug.log(f"[DATE SELECT] Detected coming soon countdown")
                    if auto_reload_coming_soon_page_enable:
                        debug.log(f"[DATE SELECT] auto_reload_coming_soon_page=true, will reload and retry")
                        break
                    else:
                        # Skip this row (don't add to formated_area_list)
                        continue

                # Check if row has ticket text
                row_is_enabled = any(text in row_text for text in find_ticket_text_list)

                # Check sold out
                if row_is_enabled and pass_date_is_sold_out_enable:
                    for sold_out_item in sold_out_text_list:
                        if sold_out_item in row_text[-(len(sold_out_item)+5):]:
                            row_is_enabled = False
                            break

                if row_is_enabled:
                    formated_area_list.append(i)
                    formated_area_list_text.append(row_text)

        # T004-T008: NEW LOGIC - Early return pattern (Feature 003)
        # Keyword priority matching: first match wins and stops immediately
        if not date_keyword:
            matched_blocks = formated_area_list
            debug.log(f"[DATE KEYWORD] No keyword specified, using all {len(formated_area_list)} dates")
        else:
            # NEW: Early return pattern - iterate keywords in order
            matched_blocks = []
            target_row_found = False
            keyword_matched_index = -1

            try:
                import json
                import re
                keyword_array = json.loads("[" + date_keyword + "]")

                # T005: Start checking keywords log
                debug.log(f"[DATE KEYWORD] Start checking keywords in order: {keyword_array}")
                debug.log(f"[DATE KEYWORD] Total keyword groups: {len(keyword_array)}")
                debug.log(f"[DATE KEYWORD] Checking against {len(formated_area_list_text)} available dates...")

                # NEW: Iterate keywords in priority order (early return)
                for keyword_index, keyword_item_set in enumerate(keyword_array):
                    debug.log(f"[DATE KEYWORD] Checking keyword #{keyword_index + 1}: {keyword_item_set}")

                    # Check all rows for this keyword
                    for i, row_text in enumerate(formated_area_list_text):
                        normalized_row_text = re.sub(r'\s+', ' ', row_text)
                        is_match = False

                        if isinstance(keyword_item_set, str):
                            # OR logic: single keyword
                            normalized_keyword = re.sub(r'\s+', ' ', keyword_item_set)
                            is_match = normalized_keyword in normalized_row_text
                        elif isinstance(keyword_item_set, list):
                            # AND logic: all keywords must match
                            normalized_keywords = [re.sub(r'\s+', ' ', kw) for kw in keyword_item_set]
                            match_results = [kw in normalized_row_text for kw in normalized_keywords]
                            is_match = all(match_results)

                        if is_match:
                            # T006: Keyword matched log - IMMEDIATELY select and stop
                            matched_blocks = [formated_area_list[i]]
                            target_row_found = True
                            keyword_matched_index = keyword_index
                            debug.log(f"[DATE KEYWORD] Keyword #{keyword_index + 1} matched: '{keyword_item_set}'")
                            debug.log(f"[DATE SELECT] Selected date: {row_text[:80]} (keyword match)")
                            break

                    if target_row_found:
                        # EARLY RETURN: Stop checking further keywords
                        break

                # T007: All keywords failed log
                if not target_row_found:
                    debug.log(f"[DATE KEYWORD] All keywords failed to match")

            except Exception as e:
                debug.log(f"[DATE KEYWORD] Parsing error: {e}")
                # On error, use mode selection
                matched_blocks = []

    # T018-T020: NEW - Conditional fallback based on date_auto_fallback switch
    if matched_blocks is not None and len(matched_blocks) == 0 and date_keyword and formated_area_list is not None and len(formated_area_list) > 0:
        if date_auto_fallback:
            # T018: Fallback enabled - use auto_select_mode
            debug.log(f"[DATE FALLBACK] date_auto_fallback=true, triggering auto fallback")
            debug.log(f"[DATE FALLBACK] Selecting available date based on date_select_order='{auto_select_mode}'")
            matched_blocks = formated_area_list
        else:
            # T019: Fallback disabled - strict mode (no selection, but still reload)
            debug.log(f"[DATE FALLBACK] date_auto_fallback=false, fallback is disabled")
            debug.log(f"[DATE SELECT] No date selected")
            # Don't return - let reload logic execute below
            # matched_blocks remains None (no selection will be made)

    # T020: Handle case when formated_area_list is empty or None (all options excluded or sold out)
    if formated_area_list is None or len(formated_area_list) == 0:
        debug.log(f"[DATE FALLBACK] No available options after exclusion")
        # Don't return - let reload logic execute at function end
        is_date_clicked = False
        target_area = None  # Skip selection when no options available
    elif matched_blocks is None or len(matched_blocks) == 0:
        # matched_blocks is None when fallback=false and keyword didn't match
        target_area = None
        is_date_clicked = False
    else:
        target_area = util.get_target_item_from_matched_list(matched_blocks, auto_select_mode)

    if debug.enabled:
        if target_area is not None and matched_blocks:
            # Find which index was selected
            try:
                target_index = matched_blocks.index(target_area) if target_area in matched_blocks else -1
                debug.log(f"[DATE SELECT] Auto-select mode: {auto_select_mode}")
                debug.log(f"[DATE SELECT] Selected target: #{target_index + 1}/{len(matched_blocks)}")
            except Exception:
                debug.log(f"[DATE SELECT] Auto-select mode: {auto_select_mode}")
                debug.log(f"[DATE SELECT] Target selected from {len(matched_blocks)} matched dates")
        elif not matched_blocks or len(matched_blocks) == 0:
            debug.log(f"[DATE SELECT] No target selected (matched_blocks is empty)")

    is_date_clicked = False

    # 移除：內部選擇細節過度詳細

    if target_area is not None:
        # Priority: button with data-href (tixcraft/indievox) > regular link > regular button
        # IMPORTANT: Search within target_area, not the whole page
        click_method_used = None
        target_row_index = target_area if isinstance(target_area, int) else None
        target_row_el = None if target_row_index is not None else target_area
        try:
            debug.log("[DATE SELECT] Trying button[data-href] method within target_area...")

            # Method 1: button[data-href] within target_area (tixcraft/indievox specific)
            # Stage 4: reuse cached data-href from batch fetch to skip extra CDP round-trips
            data_href = row_href_by_index.get(target_row_index) if target_row_index is not None else None
            if not data_href:
                if target_row_el is None and target_row_index is not None:
                    row_els = await tab.query_selector_all('#gameList > table > tbody > tr')
                    if row_els and target_row_index < len(row_els):
                        target_row_el = row_els[target_row_index]
                if target_row_el is not None:
                    button_with_href = await target_row_el.query_selector('button[data-href]')
                    if button_with_href:
                        await button_with_href.update()
                        button_attrs = button_with_href.attrs or {}
                        data_href = button_attrs.get('data-href')

            if data_href:
                debug.log(f"[DATE SELECT] Navigating via button[data-href]: {data_href}")
                # Stage 4: fast CDP navigate without tab.wait() idle stall
                await _tixcraft_fast_navigate(tab, data_href)
                _state["date_nav_until"] = time.time() + 1.5
                _state["date_nav_url"] = url
                next_url = await _tixcraft_wait_url_change(tab, url, config_dict, timeout=1.5)
                if next_url:
                    _state["date_nav_until"] = 0
                    _state["chained_next_url"] = next_url
                is_date_clicked = True
                click_method_used = "button[data-href]"
                debug.log("[DATE SELECT] Successfully navigated via button[data-href]")
            else:
                debug.log("[DATE SELECT] No button[data-href] in target_area, will try fallback methods")
        except Exception as e:
            debug.log(f"[DATE SELECT] button[data-href] method failed: {e}")

        # Method 2: regular link or button click
        if not is_date_clicked:
            try:
                debug.log("[DATE SELECT] Trying link <a[href]> method within target_area...")
                if target_row_el is None and target_row_index is not None:
                    row_els = await tab.query_selector_all('#gameList > table > tbody > tr')
                    if row_els and target_row_index < len(row_els):
                        target_row_el = row_els[target_row_index]

                # Try link first (ticketmaster, etc)
                link = await target_row_el.query_selector('a[href]') if target_row_el else None
                if link:
                    debug.log("[DATE SELECT] Link found in target_area, clicking...")
                    await link.click()
                    is_date_clicked = True
                    click_method_used = "link <a[href]>"
                    debug.log("[DATE SELECT] Successfully clicked via link")
                else:
                    debug.log("[DATE SELECT] No link found, trying regular button within target_area...")

                    # Try regular button
                    button = await target_row_el.query_selector('button') if target_row_el else None
                    if button:
                        debug.log("[DATE SELECT] Regular button found in target_area, clicking...")
                        await button.click()
                        is_date_clicked = True
                        click_method_used = "regular button"
                        debug.log("[DATE SELECT] Successfully clicked via regular button")
                    else:
                        debug.log("[DATE SELECT] No clickable element found in target_area")
            except Exception as e:
                debug.log(f"[DATE SELECT] Click error: {e}")

        # Final summary
        if debug.enabled:
            if is_date_clicked and click_method_used:
                debug.log(f"[DATE SELECT] ========================================")
                debug.log(f"[DATE SELECT] Date selection completed successfully")
                debug.log(f"[DATE SELECT] Method used: {click_method_used}")
                debug.log(f"[DATE SELECT] ========================================")
            elif not is_date_clicked:
                debug.log(f"[DATE SELECT] ========================================")
                debug.log("[DATE SELECT] All click methods failed")
                debug.log(f"[DATE SELECT] ========================================")

    # Auto refresh if no date was selected (for strict mode or sold out scenarios)
    if not is_date_clicked and _is_page_reload_enabled(config_dict, debug, "DATE SELECT"):
        # Simple wait mode (consistent with TicketPlus/iBon/FamiTicket)
        interval = util.get_reload_interval(config_dict)
        if interval > 0:
            debug.log(f"[DATE SELECT] Waiting {interval}s before reload...")
            if await asyncio_sleep_with_pause_check(interval, config_dict):
                return is_date_clicked

        debug.log(f"[DATE SELECT] No date selected, reloading page...")
        try:
            await tab.reload()
        except Exception:
            pass

    return is_date_clicked

async def nodriver_tixcraft_area_auto_select(tab, url, config_dict):
    # 函數開始時檢查暫停
    if await check_and_handle_pause(config_dict):
        return False

    debug = util.create_debug_logger(config_dict)

    # T010: Check main switch (defensive programming)
    if not config_dict["area_auto_select"]["enable"]:
        debug.log("[AREA SELECT] Main switch is disabled, skipping area selection")
        return False

    import json

    area_keyword = config_dict["area_auto_select"]["area_keyword"].strip()
    auto_select_mode = config_dict["area_auto_select"]["mode"]
    area_auto_fallback = config_dict.get('area_auto_fallback', False)  # T021: Safe access for new field

    # Stage 5: skip duplicate click while navigation from this area URL is already in flight
    if (
        _state.get("area_click_until", 0) > time.time()
        and _state.get("area_click_url", "") == url
    ):
        debug.log("[AREA SELECT] Area click navigation already in flight")
        return

    # Stage 5: wait briefly for .zone and interactive handlers/areaUrlList, then
    # batch-read all area texts, fonts, and URLs in ONE JS call.
    # Avoids clicking `.zone a` while HTML is still loading before TixCraft's
    # areaUrlList / jQuery click handlers are bound (prevents 1.5s misfire).
    zone_snapshot = None
    zone_deadline = time.monotonic() + 1.5
    while True:
        try:
            task = asyncio.create_task(tab.evaluate('''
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
            '''))
            snap = await asyncio.wait_for(asyncio.shield(task), timeout=0.5)
            if isinstance(snap, dict) and snap.get("hasZone"):
                if (snap.get("areas") and snap.get("ready")) or snap.get("complete"):
                    zone_snapshot = snap
                    break
            elif isinstance(snap, dict) and snap.get("complete"):
                return
        except Exception:
            pass
        if time.monotonic() >= zone_deadline:
            return
        if await asyncio_sleep_with_pause_check(CONST_TIXCRAFT_FAST_POLL_INTERVAL, config_dict):
            return

    if not zone_snapshot or not zone_snapshot.get("hasZone"):
        return

    area_text_cache = zone_snapshot.get("areas") or []
    area_list_cache = list(range(len(area_text_cache)))
    el = {"li_count": zone_snapshot.get("liCount", 0)}
    if area_text_cache:
        debug.log(f"[AREA KEYWORD] Batch pre-fetch: {len(area_text_cache)} areas cached")

    is_need_refresh = False
    matched_blocks = None

    if area_keyword:
        # Parse keywords using JSON to avoid splitting keywords containing commas (e.g., "5,600")
        # Format: "\"keyword1\",\"keyword2\"" → ['keyword1', 'keyword2']
        # Supports OR logic - iterates through keywords until match found
        area_keyword_array = util.parse_keyword_string_to_array(area_keyword)
        area_keyword_array = list(dict.fromkeys(area_keyword_array))

        # T012: Start checking keywords log
        debug.log(f"[AREA KEYWORD] Start checking keywords in order: {area_keyword_array}")
        debug.log(f"[AREA KEYWORD] Total keyword groups: {len(area_keyword_array)}")

        # T011: Early return pattern - iterate keywords in priority order
        keyword_matched = False
        for keyword_index, area_keyword_item in enumerate(area_keyword_array):
            debug.log(f"[AREA KEYWORD] Checking keyword #{keyword_index + 1}: {area_keyword_item}")

            is_need_refresh, matched_blocks = await nodriver_get_tixcraft_target_area(
                el, config_dict, area_keyword_item,
                area_list_cache=area_list_cache, area_text_cache=area_text_cache)

            if not is_need_refresh:
                # T013: Keyword matched log
                keyword_matched = True
                debug.log(f"[AREA KEYWORD] Keyword #{keyword_index + 1} matched: '{area_keyword_item}'")
                break

        # T014: All keywords failed log
        if not keyword_matched:
            debug.log(f"[AREA KEYWORD] All keywords failed to match")

        # T022-T024: NEW - Conditional fallback based on area_auto_fallback switch
        is_fallback_selection = False  # Track selection type for logging
        if is_need_refresh and matched_blocks is None:
            if area_auto_fallback:
                # T022: Fallback enabled - use auto_select_mode without keyword
                debug.log(f"[AREA FALLBACK] area_auto_fallback=true, triggering auto fallback")
                debug.log(f"[AREA FALLBACK] Selecting available area based on area_select_order='{auto_select_mode}'")
                is_need_refresh, matched_blocks = await nodriver_get_tixcraft_target_area(
                    el, config_dict, "",
                    area_list_cache=area_list_cache, area_text_cache=area_text_cache)
                is_fallback_selection = True  # Mark as fallback selection
            else:
                # T023: Fallback disabled - strict mode (no selection, but still reload)
                debug.log(f"[AREA FALLBACK] area_auto_fallback=false, fallback is disabled")
                debug.log(f"[AREA SELECT] No area selected")
                # Don't return - let reload logic execute below
                # matched_blocks remains None (no selection will be made)
                # is_need_refresh remains True (will trigger reload)
    else:
        is_need_refresh, matched_blocks = await nodriver_get_tixcraft_target_area(
            el, config_dict, "",
            area_list_cache=area_list_cache, area_text_cache=area_text_cache)
        # No keyword specified, treat as mode-based selection (similar to fallback)
        if not area_keyword:
            is_fallback_selection = True

    # T024: Handle case when matched_blocks is empty or None (all options excluded or sold out)
    if matched_blocks is None or len(matched_blocks) == 0:
        debug.log(f"[AREA FALLBACK] No available options after exclusion")
        # Don't return - let reload logic execute below
        is_need_refresh = True  # Ensure reload will happen
        target_area = None  # Skip selection when no options available
    else:
        target_area = util.get_target_item_from_matched_list(matched_blocks, auto_select_mode)
    if target_area is not None:
        # T013: Log selected area with selection type (reuse batch text cache to avoid extra CDP call)
        if debug.enabled:
            try:
                area_text = ""
                if isinstance(target_area, int) and area_text_cache and target_area < len(area_text_cache):
                    area_text = area_text_cache[target_area].get('text', '')
                elif area_list_cache and area_text_cache and target_area in area_list_cache:
                    area_text = area_text_cache[area_list_cache.index(target_area)].get('text', '')
                if not area_text and not isinstance(target_area, int):
                    area_html = await target_area.get_html()
                    area_text = util.remove_html_tags(area_html)
                area_text = area_text[:80] if area_text else "Unknown"
                selection_type = "fallback" if is_fallback_selection else "keyword match"
                debug.log(f"[AREA SELECT] Selected area: {area_text} ({selection_type})")
            except Exception:
                pass  # If text extraction fails, skip logging

        clicked = False
        direct_area_url = ""
        if isinstance(target_area, int) and area_text_cache and target_area < len(area_text_cache):
            area_meta = area_text_cache[target_area]
            direct_area_url = (area_meta.get("areaUrl") or "").strip()
            if not direct_area_url:
                raw_href = (area_meta.get("href") or "").strip()
                if raw_href and not raw_href.startswith("#") and not raw_href.lower().startswith("javascript:"):
                    direct_area_url = raw_href

        if direct_area_url:
            # Stage 5: direct CDP navigate when areaUrlList[id] or a real href is
            # already available (skips waiting for jQuery click handlers).
            try:
                debug.log(f"[AREA SELECT] Navigating directly to area URL: {direct_area_url}")
                await _tixcraft_fast_navigate(tab, direct_area_url)
                clicked = True
            except Exception:
                clicked = False

        if not clicked and isinstance(target_area, int):
            # Stage 5: click target link directly in 1 CDP round-trip instead of
            # fetching all Element handles + scroll_into_view + box_model + mouse events.
            try:
                clicked = bool(await tab.evaluate(f'''
                    (() => {{
                        const links = document.querySelectorAll('.zone a');
                        const target = links[{target_area}];
                        if (!target) return false;
                        target.click();
                        return true;
                    }})()
                '''))
            except Exception:
                clicked = False
            if not clicked:
                try:
                    links = await tab.query_selector_all('.zone a')
                    if links and target_area < len(links):
                        await links[target_area].click()
                        clicked = True
                except Exception:
                    pass
        elif not clicked:
            try:
                await target_area.click()
                clicked = True
            except Exception:
                try:
                    # Element.apply, not Element.evaluate: zendriver defines
                    # evaluate on Tab only and Element.__getattr__ returns None for
                    # unknown names, so .evaluate(...) is a TypeError.
                    await target_area.apply('(el) => el.click()')
                    clicked = True
                except Exception:
                    pass

        if clicked:
            _state["area_click_until"] = time.time() + 1.0
            _state["area_click_url"] = url
            next_url = await _tixcraft_wait_url_change(tab, url, config_dict, timeout=1.5)
            if next_url:
                _state["area_click_until"] = 0
                _state["chained_next_url"] = next_url
            else:
                # Navigation did not start in time; allow immediate retry next tick
                _state["area_click_until"] = 0

    # Auto refresh if needed (simple wait mode, consistent with TicketPlus/iBon/FamiTicket)
    if is_need_refresh and _is_page_reload_enabled(config_dict, debug, "AREA SELECT"):
        interval = util.get_reload_interval(config_dict)
        if interval > 0:
            debug.log(f"[AREA SELECT] Waiting {interval}s before reload...")
            if await asyncio_sleep_with_pause_check(interval, config_dict):
                return

        debug.log(f"[AREA SELECT] Page reloading...")
        try:
            await tab.reload()
        except Exception:
            pass

async def nodriver_get_tixcraft_target_area(el, config_dict, area_keyword_item,
                                            area_list_cache=None, area_text_cache=None):
    area_auto_select_mode = config_dict["area_auto_select"]["mode"]
    debug = util.create_debug_logger(config_dict)
    is_need_refresh = False
    matched_blocks = None

    # Display keyword information
    if debug.enabled:
        debug.log(f"[AREA KEYWORD] ========================================")
        if area_keyword_item:
            keyword_parts = area_keyword_item.split(' ')
            debug.log(f"[AREA KEYWORD] Raw input: '{area_keyword_item}'")
            debug.log(f"[AREA KEYWORD] Parsed (AND logic): {keyword_parts}")
            debug.log(f"[AREA KEYWORD] Total sub-keywords: {len(keyword_parts)}")
            debug.log(f"[AREA KEYWORD] Auto-select mode: {area_auto_select_mode}")
        else:
            debug.log(f"[AREA KEYWORD] No keyword specified, matching all areas")
            debug.log(f"[AREA KEYWORD] Auto-select mode: {area_auto_select_mode}")

    if not el:
        debug.log(f"[AREA KEYWORD] Element is None, cannot select area")
        return True, None

    if area_list_cache is not None:
        area_list = area_list_cache
    else:
        try:
            area_list = await el.query_selector_all('a')
        except:
            debug.log(f"[AREA KEYWORD] Failed to query area list")
            return True, None

    if not area_list or len(area_list) == 0:
        # TixCraft wraps only buyable areas in <a>; a sold-out area is a bare
        # <li><font>... sold out</font></li>, so listed <li> without any <a>
        # means every area is sold out (issue #448). Counted only for the log.
        listed_count = 0
        if debug.enabled:
            if isinstance(el, dict):
                listed_count = int(el.get("li_count", 0))
            else:
                try:
                    listed_count = len(await el.query_selector_all('li'))
                except Exception:
                    pass
        if listed_count > 0:
            debug.log(f"[AREA KEYWORD] No clickable area: all {listed_count} listed areas are sold out")
        else:
            debug.log(f"[AREA KEYWORD] No areas found")
        return True, None

    debug.log(f"[AREA KEYWORD] Found {len(area_list)} area(s) to check")
    debug.log(f"[AREA KEYWORD] ========================================")

    matched_blocks = []
    area_index = 0
    for row in area_list:
        area_index += 1

        if area_text_cache is not None:
            row_text = area_text_cache[area_index - 1].get('text', '')
        else:
            try:
                row_html = await row.get_html()
                row_text = util.remove_html_tags(row_html)
            except:
                debug.log(f"[AREA KEYWORD] [{area_index}] Failed to get row content")
                break

        if not row_text or util.reset_row_text_if_match_keyword_exclude(config_dict, row_text):
            debug.log(f"[AREA KEYWORD] [{area_index}] Excluded by keyword_exclude")
            continue

        debug.log(f"[AREA KEYWORD] [{area_index}/{len(area_list)}] Checking: {row_text[:80]}...")

        row_text = util.format_keyword_string(row_text)

        # Check keyword match
        if area_keyword_item:
            keyword_parts = area_keyword_item.split(' ')

            debug.log(f"[AREA KEYWORD]   Matching AND keywords: {keyword_parts}")

            # Check each keyword individually for detailed feedback
            match_results = {}
            for kw in keyword_parts:
                formatted_kw = util.format_keyword_string(kw)
                kw_match = formatted_kw in row_text
                match_results[kw] = kw_match

                if debug.enabled:
                    status = "PASS" if kw_match else "FAIL"
                    debug.log(f"[AREA KEYWORD]     {status} '{kw}': {kw_match}")

            is_match = all(match_results.values())

            if debug.enabled:
                if is_match:
                    debug.log(f"[AREA KEYWORD]   All AND keywords matched")
                else:
                    debug.log(f"[AREA KEYWORD]   AND logic failed")

            if not is_match:
                continue
        else:
            debug.log(f"[AREA KEYWORD]   No keyword filter, accepting this area")

        # Check seat availability for multiple tickets
        allow_less_tickets = config_dict.get("tixcraft", {}).get("allow_less_tickets", False)
        if config_dict["ticket_number"] > 1 and not allow_less_tickets:
            try:
                if area_text_cache is not None:
                    font_text = area_text_cache[area_index - 1].get('fontText', '')
                else:
                    font_text = ''
                    font_el = await row.query_selector('font')
                    if font_el:
                        # Element.apply, not Element.evaluate (None on an
                        # Element; see nodriver_tixcraft_area_auto_select).
                        font_text = await font_el.apply('(el) => el.textContent') or ''
                if font_text:
                    font_text = font_text.strip()

                    debug.log(f"[AREA KEYWORD]   Checking seats: {font_text}")

                    # The count is embedded in localized text, never a bare
                    # number: "剩餘 1" (zh) / "1 seat(s) remaining" (en). The old
                    # "@1@".."@9@" substring test therefore never matched and
                    # this guard silently passed every area through (#358).
                    # A status word instead of a count (熱賣中 / Available) means
                    # the page is not telling us how many are left, so the area
                    # is kept - the ticket-number page is the next line of
                    # defence.
                    seats_match = re.search(r'\d+', font_text)
                    if seats_match:
                        remaining = int(seats_match.group())
                        if remaining < config_dict["ticket_number"]:
                            debug.log(f"[AREA KEYWORD]   Insufficient seats (need {config_dict['ticket_number']}, only {remaining} available)")
                            continue
                        debug.log(f"[AREA KEYWORD]   Sufficient seats available ({remaining})")
                    else:
                        debug.log(f"[AREA KEYWORD]   No seat count in '{font_text}', keeping this area")
            except:
                pass

        matched_blocks.append(row)

        debug.log(f"[AREA KEYWORD]   → Area added to matched list (total: {len(matched_blocks)})")

        if area_auto_select_mode == util.CONST_FROM_TOP_TO_BOTTOM:
            debug.log(f"[AREA KEYWORD]   Mode is '{area_auto_select_mode}', stopping at first match")
            break

    if not matched_blocks:
        is_need_refresh = True
        matched_blocks = None

    return is_need_refresh, matched_blocks

async def nodriver_ticket_number_select_fill(tab, select_obj, ticket_number, select_id=None, allow_less_tickets=False):
    """簡化版本：參考 Chrome 邏輯設定票券數量，並檢查 option 是否可用

    Args:
        tab: NoDriver tab object
        select_obj: The select element (for compatibility)
        ticket_number: Target ticket count to select
        select_id: The specific select element ID to use (fixes Issue #200/#201)
        allow_less_tickets: Allow selecting the largest available count below ticket_number
    """
    is_ticket_number_assigned = False

    if select_obj is None and select_id is None:
        return is_ticket_number_assigned

    # Build JavaScript selector - prefer specific ID over querySelector
    if select_id:
        js_selector = f"document.getElementById('{select_id}')"
    else:
        js_selector = "document.querySelector('.mobile-select') || document.querySelector('select[id*=\"TicketForm_ticketPrice_\"]')"

    try:
        # 嘗試透過 JavaScript 設定選擇器的值，並檢查 option 是否 disabled
        result = await tab.evaluate(f'''
            (function() {{
                const select = {js_selector};
                if (!select) return {{success: false, error: "Select not found"}};

                // 售完關鍵字列表
                const soldOutKeywords = ["選購一空", "已售完", "Sold out", "No tickets available", "空席なし", "完売した"];

                // 先嘗試設定目標數量（檢查是否 disabled 或售完）
                const targetOption = Array.from(select.options).find(opt =>
                    opt.value === "{ticket_number}" &&
                    !opt.disabled &&
                    !soldOutKeywords.includes(opt.value)
                );

                if (targetOption) {{
                    select.value = "{ticket_number}";
                    select.selectedIndex = targetOption.index;
                    select.dispatchEvent(new Event('change', {{bubbles: true}}));
                    return {{success: true, selected: "{ticket_number}"}};
                }}

                if (!{str(bool(allow_less_tickets)).lower()}) {{
                    return {{success: false, error: "Target ticket count unavailable"}};
                }}

                // Fallback: select max available option below target ticket count.
                const validOptions = Array.from(select.options).filter(opt =>
                    !opt.disabled &&
                    !soldOutKeywords.includes(opt.value) &&
                    parseInt(opt.value) > 0 &&
                    parseInt(opt.value) < parseInt("{ticket_number}") &&
                    !isNaN(parseInt(opt.value))
                );

                if (validOptions.length > 0) {{
                    const maxOption = validOptions.reduce((max, opt) =>
                        parseInt(opt.value) > parseInt(max.value) ? opt : max
                    );
                    select.value = maxOption.value;
                    select.selectedIndex = maxOption.index;
                    select.dispatchEvent(new Event('change', {{bubbles: true}}));
                    return {{success: true, selected: maxOption.value, fallback: true}};
                }}

                return {{success: false, error: "No valid options (all disabled or sold out)"}};
            }})();
        ''')

        # 解析結果
        result = util.parse_nodriver_result(result)
        if isinstance(result, dict):
            is_ticket_number_assigned = result.get('success', False)

    except Exception as exc:
        pass

    return is_ticket_number_assigned

async def nodriver_tixcraft_assign_ticket_number(tab, config_dict):
    """
    Enhanced ticket type selection with keyword matching support
    支援票種關鍵字選擇（indievox 類型 B 頁面：直接跳到 /ticket/ticket/）
    """
    # 函數開始時檢查暫停
    if await check_and_handle_pause(config_dict):
        return False, None, None

    debug = util.create_debug_logger(config_dict)
    is_ticket_number_assigned = False

    # Stage 6: query-first 20ms poll of CONST_TIXCRAFT_TICKET_SELECTS_JS.
    # Avoids zendriver Tab.wait_for()'s unconditional 500ms post-match sleep
    # and eliminates an extra query_selector round-trip.
    selects_meta = []
    select_deadline = time.monotonic() + 2.0
    while True:
        try:
            task = asyncio.create_task(tab.evaluate(CONST_TIXCRAFT_TICKET_SELECTS_JS))
            raw_meta = await asyncio.wait_for(asyncio.shield(task), timeout=0.5)
            if isinstance(raw_meta, list) and len(raw_meta) > 0:
                selects_meta = raw_meta
                break
        except Exception as exc:
            debug.log(f"[TICKET SELECT] Batch read selects failed: {exc}")
        if time.monotonic() >= select_deadline:
            break
        if await asyncio_sleep_with_pause_check(CONST_TIXCRAFT_FAST_POLL_INTERVAL, config_dict):
            return False, None, None

    form_select_count = len(selects_meta)
    if form_select_count > 0:
        debug.log(f"[TICKET SELECT] Found {form_select_count} select element(s)")

    area_keyword = config_dict["area_auto_select"]["area_keyword"].strip()
    area_auto_fallback = config_dict.get('area_auto_fallback', False)
    auto_select_mode = config_dict["area_auto_select"]["mode"]

    area_keyword_array = util.parse_keyword_string_to_array(area_keyword)
    if area_keyword_array:
        debug.log(f"[TICKET SELECT] Area keywords: {area_keyword_array}")

    valid_ticket_types = []
    sold_out_keywords = {"選購一空", "已售完", "Sold out", "No tickets available", "空席なし", "完売した"}

    for item in selects_meta:
        idx = item.get('index', 0)
        select_id = str(item.get('id') or '')
        display_id = select_id or f'select_{idx}'
        if item.get('disabled'):
            debug.log(f"[TICKET SELECT] Skipping disabled select: {display_id}")
            continue

        has_valid_option = any(
            opt.get('value', '') != "0"
            and not opt.get('disabled')
            and opt.get('value', '') not in sold_out_keywords
            and opt.get('text', '') not in sold_out_keywords
            for opt in (item.get('options') or [])
        )
        if not has_valid_option:
            debug.log(f"[TICKET SELECT] Skipping select (all options sold out or disabled): {display_id}")
            continue

        # Scoped to h4 / td.fcBlue inside the row (avoids pulling remark column)
        name_html = item.get('nameHtml') or ''
        ticket_type_name = util.remove_html_tags(name_html) if name_html else ""

        # Apply keyword_exclude before fallback; guard empty name
        if ticket_type_name and util.reset_row_text_if_match_keyword_exclude(config_dict, ticket_type_name):
            debug.log(f"[TICKET SELECT] Excluded by keyword_exclude: '{ticket_type_name}'")
            continue

        valid_ticket_types.append({
            'id': select_id or None,
            'name': ticket_type_name,
            'value': str(item.get('value') or '0'),
            'index': idx,
        })
        debug.log(f"[TICKET SELECT] Valid ticket type: {display_id} - '{ticket_type_name}'")

    debug.log(f"[TICKET SELECT] Valid ticket types: {len(valid_ticket_types)}/{form_select_count}")

    if not valid_ticket_types:
        debug.log("[TICKET SELECT] Warning: All ticket types are sold out or disabled")
        return False, None, None

    matched_ticket = None
    if area_keyword_array:
        debug.log(f"[TICKET SELECT] Starting keyword matching with {len(area_keyword_array)} keyword(s)")
        for keyword_index, keyword_item in enumerate(area_keyword_array):
            debug.log(f"[TICKET SELECT] Checking keyword #{keyword_index + 1}: '{keyword_item}'")
            keyword_parts = [util.format_keyword_string(kw) for kw in keyword_item.split(' ') if kw]
            for ticket_info in valid_ticket_types:
                row_text = util.format_keyword_string(ticket_info['name'])
                if keyword_parts and all(kw in row_text for kw in keyword_parts):
                    matched_ticket = ticket_info
                    debug.log(f"[TICKET SELECT]   [OK] Keyword matched: '{ticket_info['name']}'")
                    break
            if matched_ticket:
                break  # Early return: first match wins
        if not matched_ticket:
            debug.log("[TICKET SELECT] All keywords failed to match")

    # Single option auto-select (keyword_exclude already applied above)
    if not matched_ticket and len(valid_ticket_types) == 1:
        matched_ticket = valid_ticket_types[0]
        debug.log(f"[TICKET SELECT] Single option auto-select: '{matched_ticket['name']}'")

    if not matched_ticket:
        if area_keyword_array and not area_auto_fallback:
            debug.log("[TICKET SELECT] area_auto_fallback=false, fallback is disabled")
            debug.log("[TICKET SELECT] No ticket type selected")
            return False, None, None
        if area_keyword_array:
            debug.log("[TICKET SELECT] area_auto_fallback=true, using fallback selection")
        matched_ticket = util.get_target_item_from_matched_list(valid_ticket_types, auto_select_mode)
        if matched_ticket:
            selection_type = "fallback" if area_keyword_array else "mode-based"
            debug.log(f"[TICKET SELECT] Selected ticket type ({selection_type}): '{matched_ticket['name']}'")

    select_id = matched_ticket['id'] if matched_ticket else None
    select_obj = None
    if matched_ticket and not select_id:
        # Rare fallback when <select> has no id attribute
        try:
            select_obj = await tab.query_selector('.mobile-select, select[id*="TicketForm_ticketPrice_"]')
        except Exception:
            select_obj = None

    # Check if already set to an acceptable ticket count (from batch read, 0 extra CDP calls)
    if matched_ticket:
        current_value = matched_ticket.get('value', '0')
        if current_value and current_value != "0" and current_value.isnumeric():
            target_ticket_number = int(config_dict.get("ticket_number", 1))
            current_ticket_number = int(current_value)
            allow_less_tickets = config_dict.get("tixcraft", {}).get("allow_less_tickets", False)
            is_expected_count = current_ticket_number == target_ticket_number
            is_allowed_less_count = allow_less_tickets and 0 < current_ticket_number < target_ticket_number
            if is_expected_count or is_allowed_less_count:
                is_ticket_number_assigned = True
                debug.log(f"Ticket number already set to: {current_value}")

    return is_ticket_number_assigned, select_obj, select_id

async def nodriver_tixcraft_ticket_main_agree(tab, config_dict):
    debug = util.create_debug_logger(config_dict)

    debug.log("Starting to check agreement checkbox")
    is_finish_checkbox_click = False

    for i in range(3):
        is_finish_checkbox_click = await nodriver_check_checkbox_enhanced(tab, '#TicketForm_agree', config_dict)
        if is_finish_checkbox_click:
            debug.log("Agreement checkbox checked successfully")
            break
        debug.log(f"Failed to check agreement, retry {i+1}/3")
        if i < 2:
            # Stage 9: short pause-aware settle only between retries (never after last try)
            if await asyncio_sleep_with_pause_check(0.1, config_dict):
                break

    if not is_finish_checkbox_click:
        debug.log("Warning: Failed to check agreement checkbox")

async def _tixcraft_fill_agree_and_probe_captcha(tab, select_id, ticket_number,
                                                 allow_less_tickets=False, need_fill=True):
    """Stage 6/7/9: atomically set ticket select, check #TicketForm_agree, and probe captcha in 1 CDP call."""
    select_id_js = json.dumps(select_id or "")
    ticket_num_js = json.dumps(str(ticket_number))
    allow_less_js = json.dumps(bool(allow_less_tickets))
    need_fill_js = json.dumps(bool(need_fill))
    img_id_js = json.dumps(CONST_TIXCRAFT_CAPTCHA_IMAGE_ID)
    input_sel_js = json.dumps(CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR)
    try:
        res = await tab.evaluate(f'''
            (() => {{
                const needFill = {need_fill_js};
                const selectId = {select_id_js};
                const targetStr = {ticket_num_js};
                const targetNum = parseInt(targetStr, 10);
                const allowLess = {allow_less_js};
                const soldOutKeywords = ["選購一空", "已售完", "Sold out", "No tickets available", "空席なし", "完売した"];

                let ticketFilled = !needFill;
                if (needFill) {{
                    const select = selectId
                        ? document.getElementById(selectId)
                        : (document.querySelector('.mobile-select') || document.querySelector('select[id*="TicketForm_ticketPrice_"]'));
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

                const verifyInput = document.querySelector({input_sel_js});
                const img = document.getElementById({img_id_js});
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
                if (img) {{
                    const src = img.getAttribute('src') || '';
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
                    captchaStatus: captchaStatus,
                    captchaDataUrl: captchaDataUrl,
                }};
            }})()
        ''')
        return res if isinstance(res, dict) else None
    except Exception:
        return None


async def nodriver_tixcraft_ticket_main(tab, config_dict, ocr, Captcha_Browser, domain_name, current_url=None):
    # 函數開始時檢查暫停
    if await check_and_handle_pause(config_dict):
        return False
    debug = util.create_debug_logger(config_dict)

    # Stage 6: reuse current_url from nodriver_tixcraft_main to avoid an extra CDP round-trip
    if not current_url:
        current_url, _ = await nodriver_current_url(tab)
    ticket_number = str(config_dict["ticket_number"])
    allow_less_tickets = config_dict.get("tixcraft", {}).get("allow_less_tickets", False)
    ticket_state_key = f"ticket_assigned_{current_url}_{ticket_number}_{int(allow_less_tickets)}"

    # Skip this iteration while a captcha submit is in flight on this same URL.
    if (
        _state.get("captcha_submit_until", 0) > time.time()
        and _state.get("captcha_submit_url", current_url) == current_url
    ):
        debug.log("[TIXCRAFT OCR] Submit in progress, waiting for navigation")
        return

    if ticket_state_key in _state and _state[ticket_state_key]:
        debug.log(f"Ticket number already set ({ticket_number}), skipping")

        # Stage 7/9: check agreement and pre-probe captcha in one CDP call
        atomic_res = await _tixcraft_fill_agree_and_probe_captcha(
            tab, None, ticket_number, allow_less_tickets=allow_less_tickets, need_fill=False
        )
        if not (atomic_res and atomic_res.get("agreeOk")):
            await nodriver_tixcraft_ticket_main_agree(tab, config_dict)
        else:
            debug.log(f"Checkbox result: True ({atomic_res.get('agreeReason')})")

        # Reset OCR state if captcha alert detected (wrong answer submitted)
        if _state.get("captcha_alert_detected", False):
            _state["ocr_completed_url"] = ""
            _state["captcha_alert_detected"] = False

        # Skip OCR if already completed on this URL (non-force_submit mode only)
        is_force_submit = config_dict["ocr_captcha"]["force_submit"]
        if is_force_submit or _state.get("ocr_completed_url", "") != current_url:
            await nodriver_tixcraft_ticket_main_ocr(
                tab, config_dict, ocr, Captcha_Browser, domain_name,
                current_url=current_url, prefetched_captcha=atomic_res,
            )
        return

    # Stage 6 before Stage 9: assign_ticket_number waits for the ticket form DOM,
    # so checking #TicketForm_agree right after succeeds on the first try with 0ms delay.
    is_ticket_number_assigned, select_obj, select_id = await nodriver_tixcraft_assign_ticket_number(tab, config_dict)

    need_fill = not is_ticket_number_assigned and (select_obj is not None or select_id is not None)
    if need_fill:
        debug.log(f"Setting ticket number: {ticket_number}")

    # Stage 6/7/9: combine ticket fill, #TicketForm_agree check, and captcha probe in 1 CDP call
    atomic_res = await _tixcraft_fill_agree_and_probe_captcha(
        tab, select_id, ticket_number, allow_less_tickets=allow_less_tickets, need_fill=need_fill
    )
    if need_fill:
        if atomic_res is not None:
            is_ticket_number_assigned = bool(atomic_res.get("ticketFilled"))
        else:
            is_ticket_number_assigned = await nodriver_ticket_number_select_fill(
                tab,
                select_obj,
                ticket_number,
                select_id,
                allow_less_tickets=allow_less_tickets,
            )

    if atomic_res and atomic_res.get("agreeOk"):
        debug.log(f"Checkbox result: True ({atomic_res.get('agreeReason')})")
    else:
        await nodriver_tixcraft_ticket_main_agree(tab, config_dict)

    # Record state after successful setting
    if is_ticket_number_assigned:
        _state[ticket_state_key] = True
        debug.log("Ticket number set successfully, starting OCR captcha processing")
        await nodriver_tixcraft_ticket_main_ocr(
            tab, config_dict, ocr, Captcha_Browser, domain_name,
            current_url=current_url, prefetched_captcha=atomic_res,
        )
    else:
        # T026: Fix Issue #174 - reload page when ticket number cannot be set
        # This prevents infinite loop when desired ticket count is unavailable
        debug.log("[TICKET SELECT] Ticket count unavailable, reloading page to retry...")
        try:
            # Wait based on auto_reload_page_interval setting
            interval = util.get_reload_interval(config_dict)
            if interval > 0:
                if await asyncio_sleep_with_pause_check(interval, config_dict):
                    return
            await tab.reload()
        except Exception as reload_exc:
            debug.log(f"[TICKET SELECT] Reload failed: {reload_exc}")

async def _tixcraft_read_captcha_input_value(tab):
    """Stage 7: return current #TicketForm_verifyCode text, or None if absent."""
    try:
        val = await tab.evaluate(f'''
            (() => {{
                const input = document.querySelector({json.dumps(CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR)});
                return input ? (input.value || '') : null;
            }})()
        ''')
        return None if val is None else str(val).strip()
    except Exception:
        return None


async def _tixcraft_set_captcha_input_value(tab, value):
    """Stage 7: set #TicketForm_verifyCode via native input setter and verify."""
    try:
        ok = await tab.evaluate(f'''
            (() => {{
                {CONST_NATIVE_INPUT_SETTER_JS}
                const input = document.querySelector({json.dumps(CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR)});
                if (!input || input.disabled) return false;
                return setNativeInputValue(input, {json.dumps(str(value))});
            }})()
        ''')
        return ok is True
    except Exception:
        return False


async def _tixcraft_probe_captcha_canvas(tab, image_id=CONST_TIXCRAFT_CAPTCHA_IMAGE_ID):
    """Stage 7: single non-blocking probe of the captcha <img> via <canvas>."""
    try:
        res = await tab.evaluate(f'''
            (() => {{
                const img = document.getElementById({json.dumps(image_id)});
                if (!img) return {{ status: 'no_img' }};
                const src = img.getAttribute('src') || '';
                if (!src || src.indexOf('data:image/gif') === 0) {{
                    return {{ status: 'loading', src: src }};
                }}
                if (!img.complete || img.naturalWidth <= 1 || img.naturalHeight <= 1) {{
                    return {{ status: 'loading', src: src }};
                }}
                try {{
                    const canvas = document.createElement('canvas');
                    canvas.width = img.naturalWidth;
                    canvas.height = img.naturalHeight;
                    const ctx = canvas.getContext('2d');
                    ctx.drawImage(img, 0, 0);
                    return {{ status: 'ok', dataUrl: canvas.toDataURL('image/png'), src: src }};
                }} catch (e) {{
                    return {{ status: 'tainted', error: String(e) }};
                }}
            }})()
        ''')
        return res if isinstance(res, dict) else {"status": "no_img"}
    except Exception:
        return {"status": "no_img"}


async def _tixcraft_read_captcha_canvas(tab, image_id=CONST_TIXCRAFT_CAPTCHA_IMAGE_ID,
                                        config_dict=None, timeout=3.0, prev_src=""):
    """Stage 7: wait in-page for captcha <img> decode via onload/MutationObserver and return PNG bytes.

    Resolves on the exact millisecond Chrome finishes decoding the captcha image
    (no 50ms CDP polling jitter) while slicing waits to 0.5s so pause stays responsive.
    Also caches the current Yii2 captcha hash1 in _state['last_yii_captcha_hash'].
    """
    debug = util.create_debug_logger(config_dict)
    deadline = time.monotonic() + timeout
    img_id_js = json.dumps(image_id)
    prev_src_js = json.dumps(prev_src or "")

    while True:
        if await check_and_handle_pause(config_dict):
            return None
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            debug.log("[TIXCRAFT OCR] Timed out waiting for captcha image to load")
            return None
        slice_sec = min(remaining, 0.5)
        slice_ms = max(50, int(slice_sec * 1000))
        js = f'''
            (() => new Promise((resolve) => {{
                const imgId = {img_id_js};
                const prevSrc = {prev_src_js};
                const readHash = () => {{
                    try {{
                        if (typeof jQuery !== 'undefined') {{
                            const d = jQuery('body').data('yiiCaptcha/ticket/captcha');
                            if (d && d[0]) return Number(d[0]) || 0;
                        }}
                    }} catch (e) {{}}
                    return 0;
                }};
                const tryCapture = () => {{
                    const img = document.getElementById(imgId);
                    if (!img) return {{ status: 'no_img' }};
                    const src = img.getAttribute('src') || '';
                    if (!src || src.indexOf('data:image/gif') === 0) return null;
                    if (prevSrc && src === prevSrc) return null;
                    if (!img.complete || img.naturalWidth <= 1 || img.naturalHeight <= 1) return null;
                    try {{
                        const canvas = document.createElement('canvas');
                        canvas.width = img.naturalWidth;
                        canvas.height = img.naturalHeight;
                        const ctx = canvas.getContext('2d');
                        ctx.drawImage(img, 0, 0);
                        return {{ status: 'ok', dataUrl: canvas.toDataURL('image/png'), src: src, yiiHash: readHash() }};
                    }} catch (e) {{
                        return {{ status: 'tainted', error: String(e) }};
                    }}
                }};
                const immediate = tryCapture();
                if (immediate) {{
                    resolve(immediate);
                    return;
                }}
                const img = document.getElementById(imgId);
                if (!img) {{
                    resolve({{ status: 'no_img' }});
                    return;
                }}
                let done = false;
                let obs = null;
                let timer = null;
                const finish = (val) => {{
                    if (done) return;
                    done = true;
                    img.removeEventListener('load', onReady);
                    if (obs) {{
                        try {{ obs.disconnect(); }} catch (e) {{}}
                    }}
                    if (timer) clearTimeout(timer);
                    resolve(val);
                }};
                const onReady = () => {{
                    const r = tryCapture();
                    if (r) finish(r);
                }};
                img.addEventListener('load', onReady);
                try {{
                    obs = new MutationObserver(onReady);
                    obs.observe(img, {{ attributes: true, attributeFilter: ['src'] }});
                }} catch (e) {{}}
                timer = setTimeout(() => finish({{ status: 'loading' }}), {slice_ms});
            }}))()
        '''
        res = None
        try:
            task = asyncio.create_task(tab.evaluate(js, await_promise=True))
            res = await asyncio.wait_for(asyncio.shield(task), timeout=slice_sec + 0.5)
        except Exception:
            res = await _tixcraft_probe_captcha_canvas(tab, image_id=image_id)

        if isinstance(res, dict):
            status = res.get("status")
            if status == "ok":
                if "yiiHash" in res:
                    _state["last_yii_captcha_hash"] = int(res.get("yiiHash") or 0)
                if not prev_src or res.get("src", "") != prev_src:
                    data_url = res.get("dataUrl") or ""
                    if "," in data_url:
                        return base64.b64decode(data_url.split(",", 1)[1])
                    return None
            elif status in ("no_img", "tainted"):
                return None

        if time.monotonic() >= deadline:
            debug.log("[TIXCRAFT OCR] Timed out waiting for captcha image to load")
            return None


async def nodriver_tixcraft_keyin_captcha_code(tab, answer="", auto_submit=False, config_dict=None):
    """輸入驗證碼到表單"""
    debug = util.create_debug_logger(config_dict) if config_dict else util.create_debug_logger(enabled=False)
    is_verifyCode_editing = False
    is_form_submitted = False

    # Stage 7/9/10 fast path: when auto-submitting an OCR answer, check visibility,
    # fill via native input setter, verify ticket count + agreement + captcha, and
    # focus the input in ONE CDP round-trip before pressing Enter (replaces 17-21
    # round-trips of query_selector + click + char-by-char send_keys).
    if answer and auto_submit:
        debug.log("[TIXCRAFT CAPTCHA] Starting to fill in captcha...")
        try:
            ticket_number = str(config_dict.get("ticket_number", 2)) if config_dict else "2"
            allow_less_tickets = config_dict.get("tixcraft", {}).get("allow_less_tickets", False) if config_dict else False
            form_ready = await tab.evaluate(f'''
                (() => {{
                    {CONST_NATIVE_INPUT_SETTER_JS}
                    const answer = {json.dumps(str(answer))};
                    const verify = document.querySelector({json.dumps(CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR)});
                    if (!verify || verify.disabled || verify.offsetParent === null) {{
                        return {{ visible: false, ready: false }};
                    }}
                    setNativeInputValue(verify, answer);

                    const isTicketmaster = window.location.href.includes('ticketmaster');
                    const targetStr = {json.dumps(ticket_number)};
                    const target = parseInt(targetStr, 10);
                    const allowLess = {json.dumps(bool(allow_less_tickets))};
                    const selects = Array.from(document.querySelectorAll(
                        '.mobile-select, select[id*="TicketForm_ticketPrice_"]'
                    )).filter((s) => s && !s.disabled);

                    const findMatched = () => selects.find((s) => {{
                        if (s.value === '0' || s.value === '') return false;
                        const current = parseInt(s.value, 10);
                        if (isNaN(current) || isNaN(target)) return false;
                        return allowLess ? (current > 0 && current <= target) : (current === target);
                    }});

                    let matched = isTicketmaster ? true : findMatched();
                    if (!matched && !isTicketmaster) {{
                        for (const s of selects) {{
                            let opt = Array.from(s.options).find(
                                (o) => o.value === targetStr && !o.disabled
                            );
                            if (!opt && allowLess) {{
                                const cands = Array.from(s.options).filter((o) => {{
                                    const v = parseInt(o.value, 10);
                                    return !o.disabled && !isNaN(v) && v > 0 && v <= target;
                                }});
                                opt = cands.sort((a, b) => parseInt(b.value, 10) - parseInt(a.value, 10))[0];
                            }}
                            if (opt) {{
                                s.value = opt.value;
                                s.dispatchEvent(new Event('change', {{ bubbles: true }}));
                                break;
                            }}
                        }}
                        matched = findMatched();
                    }}

                    const agree = document.querySelector('#TicketForm_agree');
                    if (agree && !agree.checked) {{
                        agree.click();
                        if (!agree.checked) {{
                            agree.checked = true;
                            agree.dispatchEvent(new Event('change', {{ bubbles: true }}));
                        }}
                    }}

                    const ticketOk = isTicketmaster ? true : !!matched;
                    const verifyOk = !!(verify && verify.value.length === 4);
                    const agreeOk = !!(agree && agree.checked);
                    const ready = ticketOk && verifyOk && agreeOk;
                    if (ready && document.activeElement !== verify) {{
                        verify.focus();
                    }}
                    return {{
                        visible: true,
                        ticket: ticketOk,
                        ticket_select: (!isTicketmaster && matched) ? (matched.id || matched.name || matched.className || '') : '',
                        verify: verifyOk,
                        agree: agreeOk,
                        ready: ready,
                    }};
                }})()
            ''')
            if not isinstance(form_ready, dict) or not form_ready.get("visible"):
                return is_verifyCode_editing, is_form_submitted
            if form_ready.get("ready", False):
                await tab.send(cdp.input_.dispatch_key_event("keyDown", code="Enter", key="Enter", text="\r", windows_virtual_key_code=13))
                await tab.send(cdp.input_.dispatch_key_event("keyUp", code="Enter", key="Enter", text="\r", windows_virtual_key_code=13))
                is_verifyCode_editing = False
                is_form_submitted = True
                _state["captcha_submit_until"] = time.time() + 1.5
                _state["captcha_submit_url"] = tab.target.url if hasattr(tab, "target") and tab.target else ""
            else:
                debug.log(
                    f"[TIXCRAFT CAPTCHA] Form not ready - Ticket:{form_ready.get('ticket')} "
                    f"Select:{form_ready.get('ticket_select')} Captcha:{form_ready.get('verify')} Agreement:{form_ready.get('agree')}"
                )
        except Exception as exc:
            debug.log(f"[TIXCRAFT CAPTCHA] Failed to input captcha: {exc}")
        return is_verifyCode_editing, is_form_submitted

    # Stage 7: single JS probe for visibility and current value (avoids 3 round-trips)
    try:
        input_state = await tab.evaluate(f'''
            (() => {{
                const el = document.querySelector({json.dumps(CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR)});
                if (!el) return {{ exists: false, visible: false, value: '' }};
                return {{
                    exists: true,
                    visible: !el.disabled && el.offsetParent !== null,
                    value: el.value || '',
                }};
            }})()
        ''')
    except Exception:
        input_state = None

    if not isinstance(input_state, dict) or not input_state.get("visible"):
        return is_verifyCode_editing, is_form_submitted

    inputed_value = str(input_state.get("value") or "")
    form_verifyCode = await tab.query_selector(CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR)

    is_text_clicked = False
    if not inputed_value and not answer:
        # 聚焦到輸入框等待手動輸入
        try:
            if form_verifyCode:
                await form_verifyCode.click()
                is_text_clicked = True
                is_verifyCode_editing = True
        except Exception:
            debug.log("[TIXCRAFT CAPTCHA] Failed to click captcha input, trying JavaScript")
            try:
                await tab.evaluate(
                    f'(() => {{ const el = document.querySelector({json.dumps(CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR)}); if (el) el.focus(); }})()'
                )
                is_verifyCode_editing = True
            except Exception:
                pass

    if answer:
        debug.log("[TIXCRAFT CAPTCHA] Starting to fill in captcha...")
        try:
            if form_verifyCode:
                if not is_text_clicked:
                    await form_verifyCode.click()
                if inputed_value:
                    await _tixcraft_set_captcha_input_value(tab, "")
                await form_verifyCode.send_keys(answer)

            if auto_submit:
                # Stage 7/9/10: atomically verify captcha value (with native setter
                # fallback), ticket count (honoring allow_less_tickets), and agreement
                # checkbox in one CDP round-trip before pressing Enter.
                ticket_number = str(config_dict.get("ticket_number", 2)) if config_dict else "2"
                allow_less_tickets = config_dict.get("tixcraft", {}).get("allow_less_tickets", False) if config_dict else False
                form_ready = await tab.evaluate(f'''
                    (() => {{
                        {CONST_NATIVE_INPUT_SETTER_JS}
                        const answer = {json.dumps(str(answer))};
                        const verify = document.querySelector({json.dumps(CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR)});
                        if (verify && !verify.disabled && verify.value !== answer) {{
                            setNativeInputValue(verify, answer);
                        }}

                        const isTicketmaster = window.location.href.includes('ticketmaster');
                        const targetStr = {json.dumps(ticket_number)};
                        const target = parseInt(targetStr, 10);
                        const allowLess = {json.dumps(bool(allow_less_tickets))};
                        const selects = Array.from(document.querySelectorAll(
                            '.mobile-select, select[id*="TicketForm_ticketPrice_"]'
                        )).filter((s) => s && !s.disabled);

                        const findMatched = () => selects.find((s) => {{
                            if (s.value === '0' || s.value === '') return false;
                            const current = parseInt(s.value, 10);
                            if (isNaN(current) || isNaN(target)) return false;
                            return allowLess ? (current > 0 && current <= target) : (current === target);
                        }});

                        let matched = isTicketmaster ? true : findMatched();
                        if (!matched && !isTicketmaster) {{
                            for (const s of selects) {{
                                let opt = Array.from(s.options).find(
                                    (o) => o.value === targetStr && !o.disabled
                                );
                                if (!opt && allowLess) {{
                                    const cands = Array.from(s.options).filter((o) => {{
                                        const v = parseInt(o.value, 10);
                                        return !o.disabled && !isNaN(v) && v > 0 && v <= target;
                                    }});
                                    opt = cands.sort((a, b) => parseInt(b.value, 10) - parseInt(a.value, 10))[0];
                                }}
                                if (opt) {{
                                    s.value = opt.value;
                                    s.dispatchEvent(new Event('change', {{ bubbles: true }}));
                                    break;
                                }}
                            }}
                            matched = findMatched();
                        }}

                        const agree = document.querySelector('#TicketForm_agree');
                        if (agree && !agree.checked) {{
                            agree.click();
                            if (!agree.checked) {{
                                agree.checked = true;
                                agree.dispatchEvent(new Event('change', {{ bubbles: true }}));
                            }}
                        }}

                        const ticketOk = isTicketmaster ? true : !!matched;
                        const verifyOk = !!(verify && verify.value.length === 4);
                        const agreeOk = !!(agree && agree.checked);
                        const ready = ticketOk && verifyOk && agreeOk;
                        if (ready && verify && document.activeElement !== verify) {{
                            verify.focus();
                        }}
                        return {{
                            ticket: ticketOk,
                            ticket_select: (!isTicketmaster && matched) ? (matched.id || matched.name || matched.className || '') : '',
                            verify: verifyOk,
                            agree: agreeOk,
                            ready: ready,
                        }};
                    }})()
                ''')
                if isinstance(form_ready, dict) and form_ready.get('ready', False):
                    # 提交表單 (按 Enter) - 使用完整的鍵盤事件
                    await tab.send(cdp.input_.dispatch_key_event("keyDown", code="Enter", key="Enter", text="\r", windows_virtual_key_code=13))
                    await tab.send(cdp.input_.dispatch_key_event("keyUp", code="Enter", key="Enter", text="\r", windows_virtual_key_code=13))
                    is_verifyCode_editing = False
                    is_form_submitted = True
                    # Short submit-in-progress guard: stop the main loop from
                    # re-clicking the captcha input while navigation is pending.
                    _state["captcha_submit_until"] = time.time() + 1.5
                    _state["captcha_submit_url"] = tab.target.url if hasattr(tab, "target") and tab.target else ""
                else:
                    got = form_ready if isinstance(form_ready, dict) else {}
                    debug.log(
                        f"[TIXCRAFT CAPTCHA] Form not ready - Ticket:{got.get('ticket')} "
                        f"Select:{got.get('ticket_select')} Captcha:{got.get('verify')} Agreement:{got.get('agree')}"
                    )
            else:
                # Stage 7: verify send_keys landed; fall back to native setter if needed
                actual_value = await _tixcraft_read_captcha_input_value(tab)
                if actual_value != answer:
                    await _tixcraft_set_captcha_input_value(tab, answer)
                # 選取輸入框內容並顯示提示
                await tab.evaluate(
                    f'(() => {{ const el = document.querySelector({json.dumps(CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR)}); if (el) el.select(); }})()'
                )
                await nodriver_tixcraft_toast(tab, f"※ 按 Enter 如果答案是: {answer}")

        except Exception as exc:
            debug.log(f"[TIXCRAFT CAPTCHA] Failed to input captcha: {exc}")

    return is_verifyCode_editing, is_form_submitted

async def nodriver_tixcraft_toast(tab, message):
    """顯示提示訊息"""
    try:
        await tab.evaluate(f'''
            (() => {{
                const toast = document.querySelector('p.remark-word');
                if (toast) {{
                    toast.textContent = {json.dumps(str(message))};
                }}
            }})()
        ''')
    except Exception:
        pass

async def nodriver_get_yii_captcha_hash(tab):
    """Read Yii2 captcha hash1 from body data (stored after refresh).
    Returns hash1 (int) or 0 if not yet available (first page load)."""
    try:
        result = await tab.evaluate('''
            (() => {
                if (typeof jQuery === "undefined") return 0;
                const data = jQuery("body").data("yiiCaptcha/ticket/captcha");
                return (data && data[0]) ? data[0] : 0;
            })()
        ''')
        return int(result) if result else 0
    except Exception:
        return 0


async def nodriver_tixcraft_reload_captcha(tab, domain_name, config_dict=None):
    """Stage 7: trigger Yii2 captcha refresh and wait until the new image finishes loading."""
    debug = util.create_debug_logger(config_dict)
    try:
        res = await tab.evaluate(f'''
            (() => {{
                if (typeof jQuery === "undefined") return {{ ok: false, prevSrc: "" }};
                const $img = jQuery("#" + {json.dumps(CONST_TIXCRAFT_CAPTCHA_IMAGE_ID)});
                if (!$img.length || typeof $img.yiiCaptcha !== "function") {{
                    return {{ ok: false, prevSrc: "" }};
                }}
                const prevSrc = $img.attr("src") || "";
                $img.yiiCaptcha("refresh");
                return {{ ok: true, prevSrc: prevSrc }};
            }})()
        ''')
        if not isinstance(res, dict) or not res.get("ok"):
            return False
        prev_src = res.get("prevSrc", "")
        deadline = time.monotonic() + 2.5
        while time.monotonic() < deadline:
            if await asyncio_sleep_with_pause_check(CONST_TIXCRAFT_FAST_POLL_INTERVAL, config_dict):
                return False
            probe = await _tixcraft_probe_captcha_canvas(tab, image_id=CONST_TIXCRAFT_CAPTCHA_IMAGE_ID)
            if probe.get("status") == "ok" and (not prev_src or probe.get("src", "") != prev_src):
                return True
        return True
    except Exception as exc:
        debug.log(f"[TIXCRAFT OCR] reload_captcha failed: {exc}")
    return False

async def nodriver_tixcraft_get_ocr_answer(tab, ocr, ocr_captcha_image_source, Captcha_Browser, domain_name,
                                           config_dict=None, prefetched_img_bytes=None):
    """取得驗證碼圖片並進行 OCR 識別"""
    debug = util.create_debug_logger(config_dict) if config_dict else util.create_debug_logger(enabled=False)

    ocr_answer = None
    if ocr is not None:
        img_base64 = prefetched_img_bytes

        if img_base64 is None and ocr_captcha_image_source == CONST_OCR_CAPTCH_IMAGE_SOURCE_NON_BROWSER:
            if Captcha_Browser is not None:
                img_base64 = base64.b64decode(Captcha_Browser.request_captcha())

        if img_base64 is None and ocr_captcha_image_source == CONST_OCR_CAPTCH_IMAGE_SOURCE_CANVAS:
            try:
                # Stage 7: read lossless captcha PNG via <canvas> at natural dimensions
                img_base64 = await _tixcraft_read_captcha_canvas(
                    tab,
                    image_id=CONST_TIXCRAFT_CAPTCHA_IMAGE_ID,
                    config_dict=config_dict,
                )
                if img_base64 is None and Captcha_Browser is not None:
                    debug.log("[TIXCRAFT OCR] Failed to get image from canvas, using fallback: NonBrowser")
                    img_base64 = base64.b64decode(Captcha_Browser.request_captcha())
            except Exception as exc:
                debug.log("[TIXCRAFT OCR] Canvas error:", str(exc))

        # OCR 識別
        if img_base64 is not None:
            try:
                ocr_answer = ocr.classification(img_base64)
            except Exception as exc:
                debug.log("[TIXCRAFT OCR] Classification error:", str(exc))

    return ocr_answer

async def nodriver_tixcraft_auto_ocr(tab, config_dict, ocr, away_from_keyboard_enable,
                                     previous_answer, Captcha_Browser,
                                     ocr_captcha_image_source, domain_name,
                                     prefetched_captcha=None):
    """OCR 自動識別主邏輯"""
    debug = util.create_debug_logger(config_dict)

    is_need_redo_ocr = False
    is_form_submitted = False

    is_input_box_exist = False
    prefetched_img_bytes = None
    prefetched_hash = None
    if ocr is not None:
        if isinstance(prefetched_captcha, dict) and "inputExists" in prefetched_captcha:
            is_input_box_exist = bool(prefetched_captcha.get("inputExists"))
            if "yiiHash" in prefetched_captcha:
                prefetched_hash = int(prefetched_captcha.get("yiiHash") or 0)
            if (
                ocr_captcha_image_source == CONST_OCR_CAPTCH_IMAGE_SOURCE_CANVAS
                and prefetched_captcha.get("captchaStatus") == "ok"
            ):
                data_url = prefetched_captcha.get("captchaDataUrl") or ""
                if "," in data_url:
                    try:
                        prefetched_img_bytes = base64.b64decode(data_url.split(",", 1)[1])
                    except Exception:
                        prefetched_img_bytes = None
        else:
            try:
                # query_selector returns None when absent rather than raising, so
                # the flag must test the result: events with no image captcha
                # would otherwise burn the whole retry budget.
                form_verifyCode = await tab.query_selector(CONST_TIXCRAFT_CAPTCHA_INPUT_SELECTOR)
                is_input_box_exist = form_verifyCode is not None
            except Exception:
                pass
    else:
        debug.log("[TIXCRAFT OCR] ddddocr component unavailable, you may be running on ARM")

    if is_input_box_exist:
        debug.log("[TIXCRAFT OCR] away_from_keyboard_enable:", away_from_keyboard_enable)
        debug.log("[TIXCRAFT OCR] previous_answer:", previous_answer)
        debug.log("[TIXCRAFT OCR] ocr_captcha_image_source:", ocr_captcha_image_source)

        _state.pop("last_yii_captcha_hash", None)
        ocr_start_time = time.time()
        ocr_answer = await nodriver_tixcraft_get_ocr_answer(
            tab, ocr, ocr_captcha_image_source, Captcha_Browser, domain_name,
            config_dict=config_dict, prefetched_img_bytes=prefetched_img_bytes,
        )
        ocr_done_time = time.time()
        ocr_elapsed_time = ocr_done_time - ocr_start_time
        debug.log("[TIXCRAFT OCR] Processing time:", "{:.3f}".format(ocr_elapsed_time))

        if ocr_answer is None:
            if away_from_keyboard_enable:
                # 頁面尚未準備好，重試
                # PS: 通常發生在非同步腳本取得驗證碼圖片時
                is_need_redo_ocr = True
                await asyncio_sleep_with_pause_check(0.05, config_dict)
            else:
                await nodriver_tixcraft_keyin_captcha_code(tab, config_dict=config_dict)
        else:
            ocr_answer = ocr_answer.strip()
            debug.log("[TIXCRAFT OCR] Result:", ocr_answer)
            if len(ocr_answer) == 4 and ocr_answer.isalnum():
                # Yii2 hash pre-validation (hash available after first reload, 0 on first load)
                if away_from_keyboard_enable:
                    # Stage 7: reuse hash read alongside canvas capture to avoid an extra CDP call
                    cached_hash = _state.pop("last_yii_captcha_hash", None)
                    if cached_hash is not None:
                        hash1 = cached_hash
                    elif prefetched_hash is not None:
                        hash1 = prefetched_hash
                    else:
                        hash1 = await nodriver_get_yii_captcha_hash(tab)
                    if hash1 > 0:
                        if not util.yii_captcha_verify(ocr_answer, hash1):
                            candidates = util.yii_captcha_edit1(ocr_answer, hash1)
                            if candidates:
                                ocr_answer = candidates[0]
                                debug.log(f"[TIXCRAFT OCR] Hash edit1 corrected to: {ocr_answer}")
                            else:
                                debug.log("[TIXCRAFT OCR] Hash mismatch, no edit1 solution, reloading")
                                is_need_redo_ocr = True
                                await nodriver_tixcraft_reload_captcha(tab, domain_name, config_dict)
                                ocr_answer = None
                        else:
                            debug.log(f"[TIXCRAFT OCR] Hash verified ok: {ocr_answer}")
                if ocr_answer is not None:
                    who_care_var, is_form_submitted = await nodriver_tixcraft_keyin_captcha_code(
                        tab, answer=ocr_answer, auto_submit=away_from_keyboard_enable, config_dict=config_dict
                    )
            else:
                if not away_from_keyboard_enable:
                    await nodriver_tixcraft_keyin_captcha_code(tab, config_dict=config_dict)
                else:
                    # Stage 7: always request a fresh image on invalid length/chars
                    # so repeated identical bad reads never stall; reload_captcha
                    # already awaits the new image load (no extra blind sleep).
                    is_need_redo_ocr = True
                    previous_answer = ocr_answer
                    debug.log("[TIXCRAFT OCR] Invalid answer length/chars, reloading captcha")
                    await nodriver_tixcraft_reload_captcha(tab, domain_name, config_dict)
    else:
        debug.log("[TIXCRAFT OCR] Input box not found, exiting OCR...")

    return is_need_redo_ocr, previous_answer, is_form_submitted

async def nodriver_tixcraft_has_captcha(tab):
    """True when this ticket page actually shows an image captcha.

    Some events use invisible reCAPTCHA and have no #TicketForm_verifyCode,
    which every captcha path here assumes exists. A detection failure answers
    True: guessing False on a captcha page would submit an empty answer.
    """
    try:
        result = await tab.evaluate('''
            (function() {
                return !!(document.querySelector('#TicketForm_verifyCode') ||
                          document.querySelector('#TicketForm_verifyCode-image'));
            })();
        ''')
        return result is not False
    except Exception:
        return True


def _forget_ticket_assigned(current_url):
    """Drop the "ticket count already set" marks nodriver_tixcraft_ticket_main
    keeps for this URL, so the next pass assigns the count again."""
    prefix = f"ticket_assigned_{current_url}_"
    for key in [k for k in _state if k.startswith(prefix)]:
        del _state[key]


async def nodriver_tixcraft_submit_without_captcha(tab, config_dict):
    """Agree, confirm the ticket count, and submit a ticket page with no captcha.

    The captcha flow cannot submit here: it is gated on the input existing and
    its readiness check requires verify.value.length === 4.
    """
    debug = util.create_debug_logger(config_dict)

    await nodriver_check_checkbox_enhanced(tab, '#TicketForm_agree', config_dict)

    # nodriver_tixcraft_ticket_main has already assigned the count, so only
    # confirm it here rather than duplicate keyin_captcha_code's reset.
    ticket_number_js = json.dumps(str(config_dict.get("ticket_number", 2)))
    allow_less_js = json.dumps(bool(
        config_dict.get("tixcraft", {}).get("allow_less_tickets", False)))
    ready = await tab.evaluate(f'''
        (function() {{
            const target = parseInt({ticket_number_js});
            const allowLess = {allow_less_js};
            const agree = document.querySelector('#TicketForm_agree');
            const selects = Array.from(document.querySelectorAll(
                '.mobile-select, select[id*="TicketForm_ticketPrice_"]'
            )).filter(s => s && !s.disabled);
            const matched = selects.find(s => {{
                if (s.value === "0" || s.value === "") return false;
                const current = parseInt(s.value);
                if (isNaN(current) || isNaN(target)) return false;
                return allowLess ? (current > 0 && current <= target) : (current === target);
            }});
            return {{
                ticket: !!matched,
                agree: !!(agree && agree.checked),
                ready: !!matched && !!(agree && agree.checked)
            }};
        }})();
    ''')

    if not isinstance(ready, dict) or not ready.get('ready'):
        got = ready if isinstance(ready, dict) else {}
        debug.log("[TIXCRAFT] No captcha on this page, but the form is not ready "
                  f"- Ticket:{got.get('ticket')} Agreement:{got.get('agree')}")
        if got.get('ticket') is False:
            # The count went back to 0 (refused submit or back navigation on
            # the same URL); nodriver_tixcraft_ticket_main skips assignment
            # while the URL is marked done, so clear the mark.
            current_url, _ = await nodriver_current_url(tab)
            _forget_ticket_assigned(current_url)
            debug.log("[TIXCRAFT] Ticket count was reset, re-assigning next round")
        return False

    if not config_dict["ocr_captcha"]["force_submit"]:
        debug.log("[TIXCRAFT] No captcha on this page; agreement and ticket count "
                  "are set. Auto-submit is off, so the order is left for you.")
        return False

    # Click the button: Enter needs focus in the (absent) captcha input, and
    # form.submit() skips the page's handler that enforces agreement and quota.
    clicked = await tab.evaluate('''
        (function() {
            const form = document.querySelector('#form-ticket-ticket');
            if (!form) return false;
            const btn = form.querySelector('button[type="submit"], input[type="submit"]');
            if (!btn || btn.disabled) return false;
            btn.click();
            return true;
        })();
    ''')

    if clicked:
        debug.log("[TIXCRAFT] Submitted a page with no captcha")
        # Same guard the captcha path sets: keep the main loop from re-entering
        # this page while the POST is still navigating.
        _state["captcha_submit_until"] = time.time() + 1.5
        _state["captcha_submit_url"] = tab.target.url if hasattr(tab, "target") and tab.target else ""
    else:
        debug.log("[TIXCRAFT] No captcha on this page and no submit button found")
    return bool(clicked)


async def nodriver_tixcraft_ticket_main_ocr(tab, config_dict, ocr, Captcha_Browser, domain_name,
                                            current_url=None, prefetched_captcha=None):
    """票券頁面 OCR 處理主函數"""
    # 函數開始時檢查暫停
    if await check_and_handle_pause(config_dict):
        return False, "", False

    debug = util.create_debug_logger(config_dict)

    # Handle the no-captcha case before the ocr_captcha.enable split: with OCR
    # off the manual branch below only focuses the captcha input, so an event
    # without one reaches the same dead end by a different route.
    if isinstance(prefetched_captcha, dict) and "hasCaptcha" in prefetched_captcha:
        has_captcha = bool(prefetched_captcha.get("hasCaptcha"))
    else:
        has_captcha = await nodriver_tixcraft_has_captcha(tab)
    if not has_captcha:
        await nodriver_tixcraft_submit_without_captcha(tab, config_dict)
        return

    away_from_keyboard_enable = config_dict["ocr_captcha"]["force_submit"]
    if not config_dict["ocr_captcha"]["enable"]:
        away_from_keyboard_enable = False
    ocr_captcha_image_source = config_dict["ocr_captcha"]["image_source"]

    if not config_dict["ocr_captcha"]["enable"]:
        # 手動模式
        await nodriver_tixcraft_keyin_captcha_code(tab, config_dict=config_dict)
    else:
        # 自動 OCR 模式
        previous_answer = None
        if not current_url:
            current_url, _ = await nodriver_current_url(tab)
        fail_count = 0  # Track consecutive failures
        total_fail_count = 0  # Track total failures
        is_form_submitted = False

        for redo_ocr in range(5):
            # Only pass prefetched_captcha on the initial pass; retries read fresh state
            pass_prefetch = prefetched_captcha if redo_ocr == 0 else None
            is_need_redo_ocr, previous_answer, is_form_submitted = await nodriver_tixcraft_auto_ocr(
                tab, config_dict, ocr, away_from_keyboard_enable,
                previous_answer, Captcha_Browser, ocr_captcha_image_source, domain_name,
                prefetched_captcha=pass_prefetch,
            )

            if is_form_submitted:
                debug.log("[TIXCRAFT OCR] Form submitted")
                break

            if not away_from_keyboard_enable:
                break

            if not is_need_redo_ocr:
                break

            # Track failures; after 3 consecutive failures dismiss any alert and wait
            # (the captcha is not reloaded here)
            if is_need_redo_ocr:
                fail_count += 1
                total_fail_count += 1
                debug.log(f"[TIXCRAFT OCR] Fail count: {fail_count}, Total fails: {total_fail_count}")

                # Check if total failures reached 5, switch to manual input mode
                if total_fail_count >= 5:
                    print("[TIXCRAFT OCR] OCR failed 5 times. Please enter captcha manually.")
                    away_from_keyboard_enable = False
                    await nodriver_tixcraft_keyin_captcha_code(tab, config_dict=config_dict)
                    break

                if fail_count >= 3:
                    debug.log("[TIXCRAFT OCR] 3 consecutive failures reached, dismissing alert and reloading captcha")

                    # Try to dismiss any existing alert before continuing
                    try:
                        await tab.send(cdp.page.handle_java_script_dialog(accept=True))
                        debug.log("[TIXCRAFT OCR] Dismissed existing alert")
                    except Exception:
                        pass

                    # Stage 7: actively refresh and wait for new image load instead of
                    # a blind 2.5s sleep.
                    await nodriver_tixcraft_reload_captcha(tab, domain_name, config_dict)
                    fail_count = 0  # Reset consecutive counter after handling

            # 檢查是否還在同一頁面
            new_url, _ = await nodriver_current_url(tab)
            if new_url != current_url:
                break

            debug.log(f"[TIXCRAFT OCR] Retry {redo_ocr + 1}/5")

        # Mark OCR completed for this URL only when form was actually submitted
        if is_form_submitted:
            _state["ocr_completed_url"] = current_url

async def nodriver_ticketmaster_check_ip_block(tab, config_dict, current_url=""):
    """Detect PerimeterX EPS block page on tixcraft/ticketmaster domains.

    When blocked, waits 4-7 minutes (random) then navigates back to original URL.
    Returns True if blocked (caller should skip normal processing), False otherwise.
    """
    debug = util.create_debug_logger(config_dict)

    # Still within previous block wait period
    block_until = _state.get("ip_block_until", 0)
    if block_until > 0 and time.time() < block_until:
        remaining = int(block_until - time.time())
        debug.log(f"[EPS BLOCK] Still waiting for block to expire, {remaining}s remaining")
        await sleep_with_pause_check(tab, 5, config_dict)
        return True

    try:
        result_json = await tab.evaluate('''
            (function() {
                try {
                    if (typeof action !== "undefined" && action === "block" && typeof rr !== "undefined") {
                        return JSON.stringify({
                            blocked: true,
                            rr: rr || "",
                            client_ip: typeof client_ip !== "undefined" ? client_ip : ""
                        });
                    }
                } catch(e) {}
                return JSON.stringify({blocked: false, rr: "", client_ip: ""});
            })()
        ''')

        if not result_json:
            return False

        result = json.loads(result_json)
        if not result.get("blocked", False):
            return False

        original_url = result.get("rr", "")
        client_ip = result.get("client_ip", "unknown")
        scope_url = original_url or current_url
        wait_seconds, is_custom_delay = _resolve_soft_block_wait_seconds(config_dict, scope_url)

        if is_custom_delay:
            debug.log(
                f"[EPS BLOCK] IP blocked (IP: {client_ip}), using custom TixCraft soft-block delay: {wait_seconds}s"
            )
        else:
            debug.log(
                f"[EPS BLOCK] IP blocked (IP: {client_ip}), using default delay: {wait_seconds}s before retry"
            )
        _state["ip_block_until"] = time.time() + wait_seconds

        waited = 0
        while waited < wait_seconds:
            if await check_and_handle_pause(config_dict):
                return True
            chunk = min(10, wait_seconds - waited)
            await asyncio.sleep(chunk)
            waited += chunk
            remaining = wait_seconds - waited
            if remaining > 0 and waited % 60 == 0:
                debug.log(f"[EPS BLOCK] Waiting for block to expire, {remaining}s remaining")

        _state["ip_block_until"] = 0

        if original_url:
            debug.log(f"[EPS BLOCK] Block expired, navigating back to: {original_url}")
            try:
                await tab.get(original_url)
            except Exception:
                pass

        return True

    except Exception as exc:
        debug.log(f"[EPS BLOCK] Error checking block status: {exc}")
        return False


async def nodriver_tixcraft_main(tab, url, config_dict, ocr, Captcha_Browser):
    # 函數開始時檢查暫停
    if await check_and_handle_pause(config_dict):
        return False

    debug = util.create_debug_logger(config_dict)

    # Global alert handler - auto-dismiss all alerts (sold out, errors, etc.)
    # Handles alerts that appear after page navigation (e.g., area selection redirects)
    # Reference: KHAM platform implementation (platforms/kham.py)
    async def handle_global_alert(event):
        # Skip alert handling when bot is paused (let user handle manually)
        if os.path.exists(util.get_instance_state_path(CONST_MAXBOT_INT28_FILE)):
            return
        # IMPORTANT: Use tab.target.url (cached) instead of nodriver_current_url (js_dumps)
        # When alert dialog is open, JavaScript execution is blocked, causing js_dumps to hang
        current_url = tab.target.url if hasattr(tab, 'target') and tab.target else ""

        if _should_leave_dialog_to_user(current_url):
            debug.log(f"[GLOBAL ALERT] Alert on checkout page, NOT auto-dismissing: '{event.message}'")
            return

        debug.log(f"[GLOBAL ALERT] Alert detected: '{event.message}'")

        # Track captcha error alerts for retry logic (EN/ZH/JA)
        alert_message_lower = (event.message or "").lower()
        is_captcha_error = any(kw in alert_message_lower for kw in CONST_TIXCRAFT_CAPTCHA_ERROR_KEYWORDS)

        if is_captcha_error:
            _state["captcha_alert_detected"] = True
            # Wrong answer submitted: clear the submit guard so retry is immediate.
            _state["captcha_submit_until"] = 0
            _state["captcha_submit_url"] = ""
            debug.log("[GLOBAL ALERT] Captcha error detected, flagging for immediate retry")

        # Issue #188: Detect sold out alerts to add cooldown delay
        sold_out_keywords = ['售完', '已售完', '選購一空', 'sold out', 'no tickets']
        is_sold_out_alert = any(kw in alert_message_lower for kw in sold_out_keywords)

        # Dismiss the alert - try multiple times with small delays
        dismiss_success = False
        for attempt in range(3):
            try:
                await tab.send(cdp.page.handle_java_script_dialog(accept=True))
                dismiss_success = True
                debug.log(f"[GLOBAL ALERT] Alert dismissed (attempt {attempt + 1})")
                break
            except Exception as dismiss_exc:
                error_msg = str(dismiss_exc)
                # CDP -32602 means no dialog is showing (already dismissed by another handler or user)
                if "No dialog is showing" in error_msg or "-32602" in error_msg:
                    dismiss_success = True  # Consider it handled
                    debug.log("[GLOBAL ALERT] Dialog already dismissed")
                    break  # No need to retry
                if attempt < 2:
                    await asyncio.sleep(0.05)  # Small delay before retry
                else:
                    debug.log(f"[GLOBAL ALERT] Failed to dismiss alert: {dismiss_exc}")

        # Issue #188: Set cooldown timestamp instead of async sleep (event handler doesn't block main loop)
        if is_sold_out_alert and dismiss_success:
            interval = util.get_reload_interval(config_dict)
            if interval > 0:
                cooldown_until = time.time() + interval
                _state["sold_out_cooldown_until"] = cooldown_until
                debug.log(f"[GLOBAL ALERT] Sold out detected, setting cooldown for {interval}s")

    if not _state:
        _state.update({
            "fail_list": [],
            "fail_promo_list": [],
            "start_time": None,
            "done_time": None,
            "elapsed_time": None,
            "is_popup_checkout": False,
            "area_retry_count": 0,
            "played_sound_ticket": False,
            "played_sound_order": False,
            "alert_handler_registered": False,
            "captcha_alert_detected": False,
            "captcha_submit_until": 0,
            "captcha_submit_url": "",
            "ocr_completed_url": "",
            "last_homepage_redirect_time": 0,
            "sold_out_cooldown_until": 0,
            "printed_completed": False,
            "ticketmaster_phase": "area_select",
            "ticketmaster_captcha_processed_url": "",
            "ip_block_until": 0,
            "queue_it_enter_time": None,
        })

    # Register global alert handler (remains active throughout session)
    # Only register once to prevent infinite loop
    if not _state.get("alert_handler_registered", False):
        try:
            tab.add_handler(cdp.page.JavascriptDialogOpening, handle_global_alert)
            _state["alert_handler_registered"] = True
            debug.log(f"[GLOBAL ALERT] Global alert handler registered")
        except Exception as handler_exc:
            debug.log(f"[GLOBAL ALERT] Failed to register alert handler: {handler_exc}")

    # Queue-it virtual waiting room detection (TixCraft + Ticketmaster SG)
    # Pattern: ported from platforms/ibon.py — URL-based, customerId-agnostic.
    # Both family platforms route high-traffic users to *.queue-it.net before EPS evaluates.
    was_in_queue = _state.get("queue_it_enter_time") is not None
    should_pause, elapsed = _process_queue_it_state(url, _state, time.time())
    if should_pause:
        if not was_in_queue:
            debug.log("[TIXCRAFT] Queue-IT entered, waiting...")
        return False
    if elapsed is not None:
        debug.log(f"[TIXCRAFT] Queue-IT passed (waited {elapsed:.1f}s)")

    # EPS block detection for TixCraft family and Ticketmaster domains (Issue #289)
    if _is_tixcraft_soft_block_scope(url) or 'ticketmaster' in url:
        if await nodriver_ticketmaster_check_ip_block(tab, config_dict, current_url=url):
            return False

    # special case for same event re-open, redirect to user's homepage.
    # Add cooldown to prevent infinite redirect loop when area page is unavailable
    # Match homepage URLs: tixcraft.com, tixcraft.com/, tixcraft.com/activity
    is_tixcraft_home = url in ['https://tixcraft.com', 'https://tixcraft.com/', 'https://tixcraft.com/activity']
    if is_tixcraft_home:
        homepage = config_dict["homepage"]
        # Only redirect if homepage is not the platform root itself (avoid infinite loop)
        homepage_is_root = homepage.rstrip('/') in ['https://tixcraft.com', 'https://tixcraft.com/activity']
        if not homepage_is_root:
            current_time = time.time()
            last_redirect_time = _state.get("last_homepage_redirect_time", 0)
            # Use auto_reload_page_interval from settings, default to 3 seconds
            redirect_interval = config_dict["advanced"].get("auto_reload_page_interval", 3)
            if redirect_interval <= 0:
                redirect_interval = 3  # Minimum 3 seconds to prevent rapid loop

            if current_time - last_redirect_time > redirect_interval:
                try:
                    _state["last_homepage_redirect_time"] = current_time
                    await tab.get(homepage)
                except Exception:
                    pass

    # Ticketmaster embeds the date list (#gameList) directly in the detail page
    # and has no /activity/game/ URL at all, so the TixCraft detail->game
    # redirect can never fire there. The Ticketmaster date handler below claims
    # the detail page instead (issue #378).
    is_redirected = False
    if "/activity/detail/" in url and 'ticketmaster' not in url:
        _state["start_time"] = time.time()
        is_redirected = await nodriver_tixcraft_redirect(tab, url)
        # Stage 3 -> Stage 4 chain: immediately advance to date selection in the
        # same turn instead of bouncing through the 50ms main loop and extra checks.
        if is_redirected and not await check_and_handle_pause(config_dict):
            url = url.replace("/activity/detail/", "/activity/game/").split("#")[0]

    is_date_selected = False
    # Check if this is a Ticketmaster page before using TixCraft logic
    if "/activity/game/" in url and 'ticketmaster' not in url:
        if not is_redirected:
            _state["start_time"] = time.time()
        if config_dict["date_auto_select"]["enable"]:
            domain_name = url.split('/')[2]
            is_date_selected = await nodriver_tixcraft_date_auto_select(tab, url, config_dict, domain_name)
            chained_url = _state.pop("chained_next_url", "")
            if is_date_selected and chained_url and not await check_and_handle_pause(config_dict):
                url = chained_url

    # T010: Ticketmaster date selection integration (User Story 1)
    # Support both URL formats:
    # - /artist/{artist_id} (artist listing page)
    # - /activity/game/{event_id} (event date listing page from /activity/detail redirect)
    is_ticketmaster_date_page = (
        'ticketmaster' in url and
        (('/artist/' in url and len(url.split('/'))==6) or
         ('/activity/game/' in url) or
         ('/activity/detail/' in url))
    )

    if is_ticketmaster_date_page:
        _state["start_time"] = time.time()
        if config_dict["date_auto_select"]["enable"]:
            debug.log("[TICKETMASTER] Detected Ticketmaster date page, calling date auto select")
            domain_name = url.split('/')[2]
            # Call Ticketmaster date auto select
            is_date_selected = await nodriver_ticketmaster_date_auto_select(tab, config_dict)
            if debug.enabled:
                if is_date_selected:
                    debug.log("[TICKETMASTER] Date selection completed")
                else:
                    debug.log("[TICKETMASTER] Date selection failed or no match")

    # choose area
    if '/ticket/area/' in url:
        domain_name = url.split('/')[2]
        if config_dict["area_auto_select"]["enable"]:
            if not 'ticketmaster' in domain_name:
                # for tixcraft
                await nodriver_tixcraft_area_auto_select(tab, url, config_dict)
                chained_url = _state.pop("chained_next_url", "")
                if chained_url and not await check_and_handle_pause(config_dict):
                    url = chained_url

                _state["area_retry_count"]+=1
                #print("count:", _state["area_retry_count"])
                if _state["area_retry_count"] >= (60 * 15):
                    # Cool-down
                    _state["area_retry_count"] = 0
                    await asyncio_sleep_with_pause_check(5, config_dict)
            else:
                # T013+T017: Ticketmaster area + ticket number (phase-based state machine)
                # Ticketmaster uses AJAX on same URL: area selection -> ticketPriceList loads -> set ticket number
                # Phase: area_select -> wait_ticket -> done (reset when URL leaves /ticket/area/)
                phase = _state.get("ticketmaster_phase", "area_select")

                if phase == "area_select":
                    zone_info = await nodriver_ticketmaster_parse_zone_info(tab, config_dict)
                    if zone_info:
                        await nodriver_ticketmaster_area_auto_select(tab, config_dict, zone_info)
                        _state["ticketmaster_phase"] = "wait_ticket"
                        _state["area_retry_count"] = 0
                    else:
                        _state["area_retry_count"] += 1

                elif phase == "wait_ticket":
                    is_assigned = await nodriver_ticketmaster_assign_ticket_number(tab, config_dict)
                    if is_assigned:
                        _state["fail_promo_list"] = await nodriver_ticketmaster_promo(tab, config_dict, _state["fail_promo_list"])
                        _state["ticketmaster_phase"] = "done"
                        _state["area_retry_count"] = 0
                    else:
                        _state["area_retry_count"] += 1
                        if _state["area_retry_count"] >= 30:
                            # Either ticketPriceList never loaded, or the wanted
                            # ticket count is unavailable and allow_less_tickets
                            # is off. Re-selecting the area alone is not enough:
                            # with an empty area_keyword the area step matches
                            # everything and never reloads, so the phase machine
                            # would spin on a stale page forever and miss any
                            # returned ticket. Reload (throttled) like the
                            # TixCraft ticket page does (issue #378 / #174).
                            debug.log("[TICKETMASTER] Ticket assignment failed after 30 retries, reloading page")
                            _state["ticketmaster_phase"] = "area_select"
                            _state["area_retry_count"] = 0
                            try:
                                reload_interval = util.get_reload_interval(config_dict)
                                if reload_interval > 0:
                                    await sleep_with_pause_check(tab, reload_interval, config_dict)
                                await tab.reload()
                            except Exception:
                                pass

                # phase == "done": no-op, wait for POST navigation to /ticket/ticket/
    else:
        _state["fail_promo_list"] = []
        _state["area_retry_count"] = 0
        _state["ticketmaster_phase"] = "area_select"

    # T020: Ticketmaster captcha integration (User Story 4)
    # https://ticketmaster.sg/ticket/check-captcha/23_blackpink/954/5/75
    if '/ticket/check-captcha/' in url:
        domain_name = url.split('/')[2]
        if 'ticketmaster' in domain_name:
            # Check if we already processed this captcha page (avoid repeated execution)
            ticketmaster_captcha_processed = _state.get("ticketmaster_captcha_processed_url", "")
            if ticketmaster_captcha_processed != url:
                # Call Ticketmaster captcha handler
                await nodriver_ticketmaster_captcha(tab, config_dict, ocr, Captcha_Browser)
                # Mark this URL as processed
                _state["ticketmaster_captcha_processed_url"] = url
    else:
        # Reset captcha processed state when leaving captcha page
        _state["ticketmaster_captcha_processed_url"] = ""

    if '/ticket/verify/' in url:
        # Tixcraft verify handler (already implemented)
        _state["fail_list"] = await nodriver_tixcraft_verify(tab, config_dict, _state["fail_list"])
    else:
        _state["fail_list"] = []

    # main app, to select ticket number.
    if '/ticket/ticket/' in url:
        domain_name = url.split('/')[2]
        await nodriver_tixcraft_ticket_main(tab, config_dict, ocr, Captcha_Browser, domain_name, current_url=url)
        _state["done_time"] = time.time()

        if not _state["played_sound_ticket"]:
            if config_dict["advanced"]["play_sound"]["ticket"]:
                play_sound_while_ordering(config_dict)
        _state["played_sound_ticket"] = True
    else:
        _state["played_sound_ticket"] = False

    if '/ticket/order' in url:
        _state["done_time"] = time.time()

    is_quit_bot = False
    if '/ticket/checkout' in url:
        if not _state["start_time"] is None:
            if not _state["done_time"] is None:
                bot_elapsed_time = _state["done_time"] - _state["start_time"]
                if _state["elapsed_time"] != bot_elapsed_time:
                    print("bot elapsed time:", "{:.3f}".format(bot_elapsed_time))
                _state["elapsed_time"] = bot_elapsed_time

        # Always set is_quit_bot when checkout page is detected (not just in headless mode)
        if not _state["is_popup_checkout"]:
            is_quit_bot = True
            _state["is_popup_checkout"] = True

            # Issue #193: Move inside the block to execute only once on first checkout detection
            # Headless-specific behavior: open checkout URL in new browser window
            if config_dict["advanced"]["headless"]:
                domain_name = url.split('/')[2]
                checkout_url = "https://%s/ticket/checkout" % (domain_name)
                print("Ticket purchase successful, please check order at: %s" % (checkout_url))
                webbrowser.open_new(checkout_url)

        if not _state["played_sound_order"]:
            if config_dict["advanced"]["play_sound"]["order"]:
                play_sound_while_ordering(config_dict)
            send_discord_notification(config_dict, "order", "TixCraft")
            send_telegram_notification(config_dict, "order", "TixCraft")
        _state["played_sound_order"] = True
    else:
        _state["is_popup_checkout"] = False
        _state["played_sound_order"] = False
        _state["printed_completed"] = False

    # Approach B: handle printed_completed internally
    if is_quit_bot:
        if not _state.get("printed_completed", False):
            print("TixCraft ticket purchase completed")
            _state["printed_completed"] = True

    return is_quit_bot

