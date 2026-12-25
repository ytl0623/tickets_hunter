use super::native::{paused, rule, steps, Kind::*, Plan};
use crate::cdp_common::{CdpTab, CONST_NATIVE_INPUT_SETTER_JS};
use crate::util;
use anyhow::Result;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use url::Url;

const SEAT_ADJACENT_MAX_DX: f64 = 26.0;

#[derive(Deserialize, Default)]
#[serde(default)]
struct MelonSeatItem {
    sid: String,
    sbt: String,
    gd: String,
    gn: String,
    rn: String,
    snm: String,
    x: f64,
    y: f64,
    selected: bool,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MelonSeatSnapshot {
    loading: bool,
    has_paper: bool,
    selected_count: u64,
    seat_limit: u64,
    active_grade: String,
    seats: Vec<MelonSeatItem>,
}

#[derive(Default)]
pub(super) struct SeatState {
    submitted_at: Option<Instant>,
    delivery_done: bool,
}

impl SeatState {
    // Stage 5: pure-Rust seat selection on Melon #ez_canvas (ezCusPaper).
    pub(super) async fn advance_seat(
        &mut self,
        tab: &CdpTab,
        url: &Url,
        epoch: f64,
        cfg: &Value,
    ) -> Result<Option<&'static str>> {
        if cfg["area_auto_select"]["enable"] == false || paused() {
            return Ok(None);
        }
        if let Some(sent) = self.submitted_at {
            return Ok((sent.elapsed() >= Duration::from_secs(4))
                .then_some("已送出 Melon 選位，請確認頁面狀態。"));
        }
        let read_js = format!(
            r#"(() => {{
            if(location.href!=={url} || Math.trunc(performance.timeOrigin)!=={epoch}) return null;
            const frame = document.querySelector('#oneStopFrame');
            const frameWin = frame?.contentWindow || window;
            const doc = frame?.contentDocument || document;
            const canvas = doc.getElementById('ez_canvas');
            if(!canvas || !canvas.getClientRects().length) return null;
            const paper = frameWin.ezCusPaper;
            const hasPaper = !!(paper && typeof paper.forEach === 'function');
            const selMap = frameWin.SELECTED_SEAT || {{}};
            const parentWin = frameWin.parent || frameWin;
            const selectedCount = Number((parentWin.data && parentWin.data.selectedSeatCount) || Object.keys(selMap).length || 0);
            const seatLimit = Number((parentWin.data && parentWin.data.seatLimit) || 0);
            const activeGrade = String(frameWin.selectedGradeNo || '');
            const seats = [];
            if(hasPaper) {{
                paper.forEach(el => {{
                    if(!el || el.id==null || el.id==='') return;
                    const hasClick = Array.isArray(el.events) && el.events.some(ev => ev && ev.name==='click');
                    const hasData = typeof el.data === 'function';
                    const sbt = hasData ? (el.data('sbt')||'') : '';
                    const bid = hasData ? (el.data('bid')||'') : '';
                    if(!hasClick && !sbt && !bid) return;
                    const sid = String(el.id);
                    const attrs = el.attrs || {{}};
                    seats.push({{
                        sid,
                        sbt: String(sbt || (bid ? 'SE0003' : 'SE0001')),
                        gd: String(hasData ? (el.data('gd')||'') : ''),
                        gn: String(hasData ? (el.data('gn')||'') : ''),
                        rn: String(hasData ? (el.data('rn')||'') : ''),
                        snm: String(hasData ? (el.data('snm')||'') : ''),
                        x: Number(attrs.x || 0),
                        y: Number(attrs.y || 0),
                        selected: selMap[sid] !== undefined,
                    }});
                }});
            }}
            return {{
                loading: !!frameWin.paysync,
                has_paper: hasPaper,
                selected_count: selectedCount,
                seat_limit: seatLimit,
                active_grade: activeGrade,
                seats,
            }};
        }})()"#,
            url = json!(url.as_str())
        );
        let raw = tab.evaluate_with_timeout(&read_js, Duration::from_secs(2)).await?;
        if raw.is_null() {
            return Ok(None);
        }
        let snap: MelonSeatSnapshot = serde_json::from_value(raw)?;
        if snap.loading {
            return Ok(None);
        }
        if !snap.has_paper || snap.seats.is_empty() {
            return Ok(Some("Melon 座位圖尚未就緒或需手動選位，請檢查瀏覽器。"));
        }
        let mut need = cfg["ticket_number"].as_u64().unwrap_or(1) as usize;
        if snap.seat_limit > 0 {
            need = need.min(snap.seat_limit as usize);
        }
        if need == 0 {
            return Ok(None);
        }
        let picked = pick_seats(&snap.seats, need, &snap.active_grade, cfg);
        if picked.is_empty() {
            return Ok(Some("目前區域沒有符合條件的連續或可用座位，請手動確認。"));
        }
        if paused() {
            return Ok(None);
        }
        let click_js = format!(
            r#"(() => {{
            if(location.href!=={url} || Math.trunc(performance.timeOrigin)!=={epoch}) return null;
            const frame = document.querySelector('#oneStopFrame');
            const frameWin = frame?.contentWindow || window;
            const doc = frame?.contentDocument || document;
            const paper = frameWin.ezCusPaper;
            if(!paper || typeof paper.forEach !== 'function') return null;
            const targetIds = new Set({sids});
            let clicked = 0;
            paper.forEach(el => {{
                if(!el || el.id==null) return;
                const sid = String(el.id);
                if(!targetIds.has(sid)) return;
                if(frameWin.SELECTED_SEAT && frameWin.SELECTED_SEAT[sid] !== undefined) return;
                if(el.node) {{
                    const rect = el.node.getBoundingClientRect();
                    el.node.dispatchEvent(new frameWin.MouseEvent('click', {{
                        bubbles:true, cancelable:true, view:frameWin,
                        clientX:rect.left+rect.width/2, clientY:rect.top+rect.height/2,
                    }}));
                }}
                if(!frameWin.SELECTED_SEAT || frameWin.SELECTED_SEAT[sid] === undefined) {{
                    const ev = Array.isArray(el.events) ? el.events.find(x => x && x.name==='click' && typeof x.f==='function') : null;
                    if(ev) ev.f.call(el);
                }}
                clicked++;
            }});
            const parentWin = frameWin.parent || frameWin;
            const selMap = frameWin.SELECTED_SEAT || {{}};
            const count = Number((parentWin.data && parentWin.data.selectedSeatCount) || Object.keys(selMap).length || clicked);
            let nextClicked = false;
            if(count >= {need}) {{
                const nextBtn = doc.getElementById('nextTicketSelection');
                if(nextBtn && !nextBtn.disabled) {{
                    nextBtn.click();
                    nextClicked = true;
                }}
            }}
            return {{clicked, count, nextClicked}};
        }})()"#,
            url = json!(url.as_str()),
            sids = json!(picked),
            need = picked.len()
        );
        let res = tab.evaluate_with_timeout(&click_js, Duration::from_secs(2)).await?;
        if res["nextClicked"] == true {
            self.submitted_at = Some(Instant::now());
            return Ok(Some("已選擇 Melon 座位並點擊下一步。"));
        }
        Ok(None)
    }

    // Stage 8/9: fill mobile, International Credit Card + VISA, and agree to terms.
    // NEVER clicks the final payment submit button.
    pub(super) async fn advance_delivery(
        &mut self,
        tab: &CdpTab,
        url: &Url,
        epoch: f64,
        cfg: &Value,
    ) -> Result<Option<&'static str>> {
        if self.delivery_done || paused() {
            return Ok(None);
        }
        let phone = cfg["contact"]["phone"].as_str().unwrap_or("").trim();
        let js = format!(
            r#"(() => {{
            if(location.href!=={url} || Math.trunc(performance.timeOrigin)!=={epoch}) return null;
            const frame = document.querySelector('#oneStopFrame');
            const doc = frame?.contentDocument || document;
            {CONST_NATIVE_INPUT_SETTER_JS}
            const phone = {phone};
            const tel = doc.getElementById('tel');
            if(tel && !tel.value.trim() && phone) {{
                tel.focus();
                setNativeInputValue(tel, phone);
                tel.dispatchEvent(new Event('blur', {{bubbles:true}}));
            }}
            const pay = doc.getElementById('payMethodCode001');
            if(pay && !pay.disabled && !pay.checked) pay.click();
            const card = doc.getElementById('cardCode');
            if(card && !card.disabled && card.value !== 'FOREIGN_VISA') {{
                if(Array.from(card.options).some(o => o.value==='FOREIGN_VISA' && !o.disabled)) {{
                    card.value = 'FOREIGN_VISA';
                    card.dispatchEvent(new Event('change', {{bubbles:true}}));
                }}
            }}
            const master = doc.getElementById('chkAgreeAll');
            if(master && !master.disabled && !master.checked) master.click();
            for(const c of doc.querySelectorAll('input[name="chkAgree"]')) {{
                if(!c.disabled && !c.checked) c.click();
            }}
            return true;
        }})()"#,
            url = json!(url.as_str()),
            phone = json!(phone)
        );
        if tab.evaluate_with_timeout(&js, Duration::from_secs(2)).await? == true {
            self.delivery_done = true;
            return Ok(Some("已填寫 Melon 配送與條款欄位，請手動確認並完成付款。"));
        }
        Ok(None)
    }
}

fn pick_seats(seats: &[MelonSeatItem], need: usize, active_grade: &str, cfg: &Value) -> Vec<String> {
    if need == 0 || seats.is_empty() {
        return Vec::new();
    }
    let mut available: Vec<&MelonSeatItem> = seats
        .iter()
        .filter(|s| {
            !s.selected
                && (s.gn.trim().is_empty()
                    || !util::reset_row_text_if_match_keyword_exclude(cfg, s.gn.trim()))
        })
        .collect();
    if available.is_empty() {
        return Vec::new();
    }
    if !active_grade.is_empty() {
        let matched: Vec<_> = available
            .iter()
            .copied()
            .filter(|s| s.gd == active_grade)
            .collect();
        if !matched.is_empty() {
            available = matched;
        }
    }
    if let Some(standing) = available.iter().find(|s| s.sbt == "SE0003") {
        return vec![standing.sid.clone()];
    }
    if available.len() < need {
        return Vec::new();
    }
    let mut by_row: HashMap<String, Vec<&MelonSeatItem>> = HashMap::new();
    for s in available {
        let rn = s.rn.trim();
        let key = if !rn.is_empty() {
            format!("r:{rn}")
        } else {
            format!("y:{}", (s.y / 8.0).round() as i64)
        };
        by_row.entry(key).or_default().push(s);
    }
    let mut rows: Vec<(f64, Vec<&MelonSeatItem>)> = by_row
        .into_values()
        .map(|mut list| {
            list.sort_by(|a, b| {
                a.x.total_cmp(&b.x).then_with(|| a.snm.cmp(&b.snm))
            });
            let avg_y = list.iter().map(|s| s.y).sum::<f64>() / list.len() as f64;
            (avg_y, list)
        })
        .collect();
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mode = cfg["area_auto_select"]["mode"]
        .as_str()
        .unwrap_or("from top to bottom");
    let allow_not_adjacent = cfg["advanced"]["disable_adjacent_seat"] == true;

    if need == 1 {
        let ordered: Vec<_> = rows.iter().flat_map(|(_, r)| r.iter().copied()).collect();
        return util::get_target_item_from_matched_list(&ordered, mode)
            .map(|s| vec![s.sid.clone()])
            .unwrap_or_default();
    }

    let mut runs: Vec<Vec<String>> = Vec::new();
    for (_, r_seats) in &rows {
        if r_seats.len() < need {
            continue;
        }
        for idx in 0..=(r_seats.len() - need) {
            let win = &r_seats[idx..idx + need];
            let adj = win.windows(2).all(|w| {
                let dx = w[1].x - w[0].x;
                dx > 0.0 && dx <= SEAT_ADJACENT_MAX_DX
            });
            if adj {
                runs.push(win.iter().map(|s| s.sid.clone()).collect());
            }
        }
    }
    if !runs.is_empty() {
        return util::get_target_item_from_matched_list(&runs, mode)
            .cloned()
            .unwrap_or_default();
    }
    if !allow_not_adjacent {
        return Vec::new();
    }
    let ordered: Vec<_> = rows.iter().flat_map(|(_, r)| r.iter().copied()).collect();
    match mode {
        "from bottom to top" => ordered[ordered.len() - need..]
            .iter()
            .map(|s| s.sid.clone())
            .collect(),
        "center" => {
            let start = (ordered.len() - need) / 2;
            ordered[start..start + need]
                .iter()
                .map(|s| s.sid.clone())
                .collect()
        }
        _ => ordered[..need].iter().map(|s| s.sid.clone()).collect(),
    }
}

pub(super) fn performance(url: &Url) -> bool {
    url.path().eq_ignore_ascii_case("/performance/index.htm")
}

pub(super) fn booking(url: &Url) -> bool {
    let path = url.path().to_lowercase();
    path.starts_with("/reservation/")
        && [
            "/popup/",
            "onestop",
            "stepticket",
            "stepdelvy",
            "stepdelivery",
            "steppay",
            "stepseat",
            "stepblock",
            "stepfinish",
        ]
        .iter()
        .any(|s| path.contains(s))
}

// 只切換到這個活動分頁開出的訂票視窗，不接管其他實例或使用者的分頁。
pub(super) async fn popup(tab: &CdpTab, url: &Url) -> Result<Option<String>> {
    let targets = tab
        .send("Target.getTargets", json!({}), Duration::from_secs(2))
        .await?;
    let parent = tab.target_id();
    for t in targets["targetInfos"].as_array().into_iter().flatten() {
        if t["type"] != "page" || t["openerId"] != parent {
            continue;
        }
        if let Ok(other) = Url::parse(t["url"].as_str().unwrap_or_default()) {
            if other.origin() == url.origin() && booking(&other) {
                return Ok(t["targetId"].as_str().map(str::to_owned));
            }
        }
    }
    Ok(None)
}

pub(super) fn melon_main(url: &Url) -> Plan {
    if url.path().to_lowercase().contains("login") {
        return Plan::Manual("請手動完成 Melon 登入。");
    }
    if performance(url) {
        return steps([
            rule(Wait, "#pop_waiting"),
            rule(Date, "#list_date > li:has(button)").inside("button"),
            rule(Date, "#list_date > li:not(:has(button))"),
            rule(Time, "#list_time > li:has(button)").inside("button"),
            rule(Time, "#list_time > li:not(:has(button))"),
            rule(Click, "button.reservationBtn"),
            rule(ComingSoon, "body").inspect("cs:melon-perf"),
        ]);
    }
    if booking(url) {
        if url.path().to_lowercase().contains("stepfinish") {
            return Plan::Checkout;
        }
        return steps([
            rule(MelonDelivery, "#payMethodCode001,#chkAgreeAll,#tel"),
            rule(Area, "#divGradeSummary > tr[id^=gd]"),
            rule(Area, ".list_area ul > li[id^=li]"),
            rule(MelonSeat, "#ez_canvas"),
            rule(Manual, ".seat_block"),
            rule(Quantity, "select").inspect("melon"),
            rule(Next, "#nextPayment"),
            rule(Next, "button,a,input[type=button],input[type=submit]").named(&["Next","다음","次へ","下一步"]),
        ]);
    }
    Plan::Idle
}
