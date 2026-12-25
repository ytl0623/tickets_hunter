use super::native::{choose, login, paused, rule, steps, Kind::*, Plan, Row};
use crate::cdp_common::CdpTab;
use crate::util;
use anyhow::Result;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use url::Url;

const AREA_ROWS: &str =
    "table#salesTable tr.status_tr:not(.Soldout),table.status tr.status_tr:not(.Soldout)";

#[derive(Default)]
pub(super) struct AreaState {
    switches: u8,
    clicked_at: Option<Instant>,
    next_refresh: Option<Instant>,
}

impl AreaState {
    // 回傳固定提示文字，避免把頁面內容或網址參數寫進記錄。
    pub(super) async fn advance(
        &mut self,
        tab: &CdpTab,
        url: &Url,
        epoch: f64,
        rows: &mut [Row],
        cfg: &Value,
    ) -> Result<Option<&'static str>> {
        if cfg["area_auto_select"]["enable"] == false || paused() {
            return Ok(None);
        }
        if let Some(sent) = self.clicked_at {
            return Ok((sent.elapsed() >= Duration::from_secs(3))
                .then_some("點擊票區後仍未換頁，請檢查頁面提示。為避免重複操作，已停止點擊。"));
        }
        for row in rows.iter_mut() {
            // 寬宏的票價與空位都是數字，只讀最後一格，不從整列推算。
            row.max = row.button.trim().replace(',', "").parse().ok();
            row.disabled |= row.max == Some(0) || row.button.contains("售完");
        }
        let Some(row) = choose(Area, rows, cfg, true) else {
            // Stage 3: try in-place 更新票數 (refreshArea) at the configured interval when sold out.
            let interval = util::get_reload_interval(cfg, 0.0);
            if interval.is_finite() && interval > 0.0 {
                let delay = Duration::from_secs_f64(interval.clamp(0.5, 86400.0));
                let due = self.next_refresh.get_or_insert_with(|| Instant::now() + delay);
                if Instant::now() >= *due && !paused() {
                    let refresh_js = format!(
                        r#"(() => {{
                        if(location.href!=={url} || Math.trunc(performance.timeOrigin)!=={epoch}) return false;
                        if(typeof isClick!=='undefined' && isClick) return false;
                        const btn = document.querySelector('button[onclick*="refreshArea"],#refreshArea');
                        if(!btn || btn.disabled || !btn.getClientRects().length) return false;
                        btn.click();
                        return true;
                    }})()"#,
                        url = json!(url.as_str())
                    );
                    *due = Instant::now() + delay;
                    if tab
                        .evaluate_with_timeout(&refresh_js, Duration::from_secs(2))
                        .await?
                        == true
                    {
                        self.clicked_at = None;
                        return Ok(Some("已點擊更新票數，等待餘票更新。"));
                    }
                }
            }
            return Ok(Some("目前沒有符合張數及關鍵字的票區。"));
        };
        // 網站初始化會預選自行選位。只讀取網站的選位狀態，透過按鈕切換，
        // 下一輪確認成功後才能點票區。重新核對同一份文件、票區及點擊位置。
        let probe = format!(
            r#"(() => {{
            if(location.href!=={url} || Math.trunc(performance.timeOrigin)!=={epoch} ||
               document.readyState==='loading') return null;
            const row=document.querySelectorAll({selector})[{index}];
            if(!row || row.matches('.disabled,[aria-disabled=true]') ||
               row.innerText.trim().slice(0,1024)!=={label}) return null;
            const status=document.getElementById('action')?.textContent.trim();
            if(status) return 'notice';
            const auto=document.getElementById('BUY_TYPE_2');
            const manual=document.getElementById('BUY_TYPE_1');
            let target=row.querySelector('td[data-title^="票區"]') || row.cells[1];
            if(auto || manual) {{
                const ready=performance.getEntriesByType('navigation')[0]?.domContentLoadedEventEnd;
                if(typeof buyC==='undefined' && (!ready || performance.now()-ready<300)) return null;
                if(!auto) return 'manual';
                if(typeof buyC==='undefined' ? manual?.classList.contains('red') : String(buyC)!=='2') {{
                    if(auto.matches(':disabled,.disabled,[aria-disabled=true]')) return 'manual';
                    target=auto;
                }}
            }}
            if(!target || !target.getClientRects().length) return null;
            target.scrollIntoView({{block:'center',inline:'nearest',behavior:'instant'}});
            const box=target.getBoundingClientRect(), x=box.left+box.width/2, y=box.top+box.height/2;
            if(!target.contains(document.elementFromPoint(x,y))) return 'covered';
            return {{switchMode:target===auto,x,y}};
        }})()"#,
            url = json!(url.as_str()),
            selector = json!(AREA_ROWS),
            index = row.i,
            label = json!(row.label)
        );
        let result = tab
            .evaluate_with_timeout(&probe, Duration::from_secs(2))
            .await?;
        match result.as_str() {
            Some("manual") => return Ok(Some("電腦配位尚未開放，等待頁面更新。")),
            Some("notice") => return Ok(Some("場次有購票提示，請檢查網頁。")),
            Some("covered") => return Ok(Some("配位按鈕或票區被遮住，等待頁面更新。")),
            _ => {}
        }
        let (Some(x), Some(y)) = (result["x"].as_f64(), result["y"].as_f64()) else {
            return Ok(None);
        };
        if paused() {
            return Ok(None);
        }
        if result["switchMode"] == true {
            if self.switches >= 2 {
                return Ok(Some("無法確認電腦配位，已停止切換，請手動確認。"));
            }
            self.switches += 1;
            tab.click_at(x, y).await?;
            return Ok(Some("已點擊電腦配位，等待確認。"));
        }
        // 點擊後等候網址或文件變更，不重複點擊仍在載入的票區。
        self.clicked_at = Some(Instant::now());
        tab.click_at(x, y).await?;
        Ok(Some("已點擊票區，等待換頁。"))
    }
}

pub(super) fn kham_main(url: &Url, cfg: &Value) -> Plan {
    let path = url.path().to_ascii_lowercase();
    let page = path.rsplit('/').next().unwrap_or("");
    if page == "utk1306_.aspx" {
        return match url.host_str() {
            Some("kham.com.tw" | "www.kham.com.tw") => {
                login("kham", "#ACCOUNT", "table.login input[type=password]")
            }
            Some("ticket.com.tw" | "www.ticket.com.tw") => login(
                "ticket",
                "#ctl00_ContentPlaceHolder1_M_ACCOUNT",
                "#ctl00_ContentPlaceHolder1_M_PASSWORD",
            ),
            _ => Plan::Manual("請在瀏覽器完成會員登入。"),
        };
    }
    if url.host_str() == Some("tickets.udnfunlife.com")
        && page == "utk0101_.aspx"
        && cfg["accounts"]["udn_account"]
            .as_str()
            .is_some_and(|a| !a.is_empty())
    {
        return login("udn", "#ID", "#password");
    }
    let rwd = matches!(url.host_str(), Some("tix.ctbcsports.com" | "tix.wdragons.com" | "guardians.fami.life" | "tix.fubonbraves.com"));
    let ticket = matches!(url.host_str(), Some("ticket.com.tw" | "www.ticket.com.tw"));
    if page == "utk0222_02.aspx" && url.host_str() == Some("tickets.udnfunlife.com") {
        return steps([
            rule(Manual, "#MASTER_ACCOUNT,#ID1"),
            rule(Quantity, ".yd_lightbox.active #QRY2,.yd_lightbox.active .yd_counterNum").inspect("udn"),
            rule(Next, ".yd_lightbox.active #f_btn,.yd_lightbox.active input[value='快速訂購'],.yd_lightbox.active button.yd_btn--primary"),
            rule(Wait, ".yd_lightbox.active"),
            rule(Date, "li.yd_datedBtn"),
            rule(Time, "div.sd-btn.bg--gray"),
            rule(Area, "table.yd_ticketsTable tr.main").inside(".yd_btn--link"),
            rule(ComingSoon, "body").inspect("cs:date-empty"),
        ]);
    }
    if (page.starts_with("utk0201") && !(rwd && page == "utk0201_001.aspx")) || page.starts_with("utk0203") || page.starts_with("utk0204") {
        let dates = if rwd {
            "#PerformanceListTable_popup table.ss tr,#PerformanceListTable table.ss tr,table.eventTABLE > tbody > tr,div.description table.itable tbody tr"
        } else {
            "table.eventTABLE > tbody > tr,div.description table.itable tbody tr,table.f1 tr.saleTr"
        };
        let mut rules = vec![
            rule(Manual,"#MASTER_ACCOUNT,.yd_lightbox.active,#ID1"),
            rule(Date,dates).inside("button,a.btn-order,input[type=button]"),
            rule(Date,"div.yd_session-block").inside("div.goNext"),
            rule(Date,"li.yd_datedBtn"),
        ];
        if ticket && cfg["area_auto_select"]["enable"] != false {
            rules.push(rule(Agree, "input[value=BUY_TYPE_2]:is([type=radio],[type=checkbox])"));
            rules.push(rule(Wait, "input[value=BUY_TYPE_2]:is(:disabled,.disabled,[aria-disabled=true]),button#BUY_TYPE_2:is(:disabled,.disabled,[aria-disabled=true])"));
            rules.push(rule(Click, "input[value=BUY_TYPE_2]:not([type=radio],[type=checkbox],[type=hidden]),button#BUY_TYPE_2"));
        }
        if rwd {
            rules.push(rule(Area,"table.f1 > tbody > tr.saleTr").inspect("availability"));
        }
        if matches!(url.host_str(), Some("kham.com.tw" | "www.kham.com.tw")) {
            rules.push(rule(KhamArea, AREA_ROWS).inside("td:last-child"));
            rules.push(rule(Area, "li.main,table.yd_ticketsTable tr.main"));
        } else {
            rules.push(rule(Area,"table#salesTable tr.status_tr,table.status tr.status_tr,li.main,table.yd_ticketsTable tr.main"));
        }
        rules.extend([
            rule(Manual,"#TBL,#locationChoice"),
            rule(Click,"div#content > p > a > button[onclick].red,div.row > div > a.btn.btn-order.btn-block,button[name=fastBuy],#buttonBuy"),
            rule(ComingSoon, "body").inspect("cs:date-empty"),
        ]);
        return steps(rules);
    }
    if page.starts_with("utk0202") || page.starts_with("utk0205") || (rwd && page == "utk0201_001.aspx") {
        let mut rules = vec![
            rule(Manual, "#MASTER_ACCOUNT,#ID1,#TBL,#locationChoice"),
            rule(Area, "select#PRICE,select[id$='_PRICE']"),
            rule(Click, "input#BUY_TYPE_2,input[value=BUY_TYPE_2]"),
        ];
        if rwd {
            let fixed = url.query_pairs().any(|(key,_)| key.eq_ignore_ascii_case("PERFORMANCE_PRICE_AREA_ID"));
            rules.push(rule(Quantity,"input#AMOUNT,input.yd_counterNum,select#AMOUNT").inspect(if fixed {"rwd-fixed"} else {"rwd"}));
        } else {
            rules.push(rule(Quantity, "#tablePriceTypeList tr,div.qty-select").inside("input[type=text]"));
            rules.push(rule(Quantity, "input#AMOUNT,input.yd_counterNum,select#AMOUNT"));
        }
        if cfg["advanced"]["disable_adjacent_seat"] == true {
            rules.push(rule(
                Agree,
                "table.eventTABLE td input[type=checkbox],div.panel > span > input[type=checkbox]",
            ))
        }
        rules.push(rule(Next,"#buttonNext,#addcart button.red,button[onclick*='addShoppingCart('],input[id$=AddShopingCart],button.sumitButton"));
        return steps(rules);
    }
    Plan::Idle
}
