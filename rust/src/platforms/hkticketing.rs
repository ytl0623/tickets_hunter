use super::native::{login, paused, rule, steps, Kind::*, Plan};
use crate::cdp_common::CdpTab;
use anyhow::Result;
use serde_json::json;
use std::time::Duration;
use url::Url;

pub(super) async fn advance_confirm_order(tab: &CdpTab, url: &Url, epoch: f64) -> Result<(bool, Option<&'static str>)> {
    if paused() {
        return Ok((false, None));
    }
    let script = format!(
        r#"(() => {{
        if(location.href!=={url} || Math.trunc(performance.timeOrigin)!=={epoch}) return {{status:'skip'}};
        const visible = e => !!(e && e.getClientRects().length && getComputedStyle(e).visibility!=='hidden');
        // Step 1: Select QRcode / e-ticket delivery method if present and not active.
        const methods = Array.from(document.querySelectorAll('.method-item,[class*="method"]')).filter(visible);
        for(const m of methods) {{
            const text = (m.textContent || m.innerText || '');
            if(text.includes('二維碼') || text.includes('QR') || text.includes('電子')) {{
                if(!m.classList.contains('method-active') && !/active/i.test(m.className||'')) {{
                    m.click();
                    return {{status:'progress', step:'delivery'}};
                }}
                break;
            }}
        }}
        // Step 2: Popup "同意" button if open.
        const modalBtns = Array.from(document.querySelectorAll('button.bui-btn-large.bui-btn-primary,button.mz-button')).filter(visible);
        for(const btn of modalBtns) {{
            const t = (btn.textContent || btn.innerText || '').trim();
            if((t==='同意' || t.includes('我同意') || t.includes('確認同意')) && !btn.disabled) {{
                btn.click();
                return {{status:'progress', step:'popup_agree'}};
            }}
        }}
        // Step 3: Agreement checkbox (SVG icon or native input).
        const getHref = u => u.getAttribute('xlink:href') || u.getAttribute('href') || u.href?.baseVal || '';
        const agBox = document.querySelector('[class*="agreements"],[class*="agreementCheckBox"]');
        if(agBox) {{
            for(const u of agBox.querySelectorAll('use')) {{
                if(getHref(u)==='#icon-weixuanzhong') {{
                    const t = u.closest('span[role="img"]') || u.closest('span') || u.closest('svg');
                    if(t) {{ t.click(); return {{status:'progress', step:'agree_svg'}}; }}
                }}
            }}
        }}
        for(const icon of document.querySelectorAll('span[class*="agreementIcon"]')) {{
            const cls = icon.className || '';
            if(cls.includes('agreementIcon') && !cls.includes('Selected') && visible(icon)) {{
                icon.click();
                return {{status:'progress', step:'agree_icon'}};
            }}
        }}
        for(const cb of document.querySelectorAll('input[type="checkbox"]:not(:checked)')) {{
            if(visible(cb) && !cb.disabled) {{
                cb.click();
                return {{status:'progress', step:'agree_cb'}};
            }}
        }}
        // Step 4: Submit / assign seats (NEVER click payment buttons).
        const payGuard = /付款|支付|pay now|complete payment|결제하기/i;
        const containerBtn = document.querySelector('[class*="confirmBtn"] button');
        if(containerBtn && visible(containerBtn) && !containerBtn.disabled && !payGuard.test(containerBtn.textContent||'')) {{
            containerBtn.click();
            return {{status:'submitted'}};
        }}
        const submitBtns = Array.from(document.querySelectorAll('button.mz-button,button.bui-btn-primary,button[type="button"]')).filter(visible);
        for(const btn of submitBtns) {{
            const t = (btn.textContent || btn.innerText || '').trim();
            if(payGuard.test(t) || btn.disabled) continue;
            if(t.includes('分配座位') || t.includes('確認訂單') || t.includes('提交訂單') || t.includes('確認購買') || /confirm order|assign seats/i.test(t)) {{
                btn.click();
                return {{status:'submitted'}};
            }}
        }}
        return {{status:'wait'}};
    }})()"#,
        url = json!(url.as_str())
    );
    let res = tab.evaluate_with_timeout(&script, Duration::from_secs(2)).await?;
    match res["status"].as_str() {
        Some("submitted") => Ok((true, Some("已確認取票與條款並送出，等待配位結果。"))),
        Some("progress") => Ok((false, None)),
        _ => Ok((false, None)),
    }
}

pub(super) fn hkticketing_main(url: &Url) -> Plan {
    let path = url.path().to_ascii_lowercase();
    let hash = url.fragment().unwrap_or("").split('?').next().unwrap_or("");
    if url.host_str() == Some("hkt.hkticketing.com") {
        if hash == "/login" {
            return login(
                "hkticketing",
                "input[name=userEmail]",
                "input[type=password][name=password]",
            );
        }
        if hash.starts_with("/allEvents/detail/selectTicket") {
            return steps([
                rule(Manual, ".bui-modal"),
                rule(Date, "div[class*='sessionList___']"),
                rule(Area, "div[class*='levelItem___']").required(),
                rule(Quantity, "div[class*='buyNum___']")
                    .inside(":scope > span:nth-of-type(2)")
                    .counter(
                        ":scope > span:nth-of-type(3)",
                        ":scope > span:first-of-type",
                    )
                    .required(),
                rule(
                    Next,
                    "[class*='btnWrapper___'] button,[class*='confirmWrap___'] button",
                )
                .named(&[
                    "下一步",
                    "確認",
                    "Next",
                    "Confirm",
                    "立即購買",
                    "立即购买",
                    "Buy Now",
                    "購買自行選位",
                    "购买自行选位",
                    "Select Seats to Purchase",
                ]),
                rule(
                    Next,
                    "button:not([class*='btnWrapper___'] button,[class*='confirmWrap___'] button)",
                )
                .named(&[
                    "下一步",
                    "Next",
                    "立即購買",
                    "立即购买",
                    "Buy Now",
                    "購買自行選位",
                    "购买自行选位",
                    "Select Seats to Purchase",
                ]),
            ]);
        }
        if hash.starts_with("/allEvents/detail/") {
            return steps([
                rule(Click, ".bui-modal button.defaultOkBtn"),
                rule(Click, ".bui-modal button").named(&[
                    "知悉並同意",
                    "知悉并同意",
                    "同意",
                    "我知道了",
                    "Agree",
                    "I Agree",
                    "Acknowledge and Agree",
                    "Got it",
                ]),
                rule(
                    Click,
                    "button.bui-btn-primary,button.mz-button,button[class*='buyBtn']",
                )
                .named(&["立即購票", "立即購買", "購票", "Buy Now", "Buy Tickets"]),
                rule(ComingSoon, "body").inspect("cs:click-empty"),
            ]);
        }
        if hash == "/confirmOrder" {
            return steps([rule(
                HktConfirm,
                ".method-item,[class*='method'],[class*='agreements'],[class*='confirmBtn'],button.mz-button,button.bui-btn-primary",
            )]);
        }
        return Plan::Idle;
    }
    if matches!(
        path.as_str(),
        "/secure/showlogin.aspx" | "/membership/login.aspx"
    ) && url.host_str() == Some("premier.hkticketing.com")
    {
        return login(
            "hkticketing",
            "input[name='ctl00$uiContent$Login1$tbLoginCode']",
            "input[name='ctl00$uiContent$Login1$tbPassword']",
        );
    }
    if path.ends_with("/shows/show.aspx") {
        return steps([
            rule(Click, "#closepolicy_new"),
            rule(Manual, "#entitlementPassword input"),
            rule(Date, "select#p"),
            rule(Click, "#buyButton > input"),
            rule(ComingSoon, "body").inspect("cs:date-empty"),
        ]);
    }
    if path.contains("/events/") && path.contains("/performances/") {
        if path.contains("/seatmap") {
            return Plan::Manual("請確認座位，並手動前往付款頁。");
        }
        if path.contains("/tickets") {
            return steps([
                rule(Area, "ul.seatarea > li,#ticketSelectorContainer > ul > li").inside("a"),
                rule(Quantity, "select.shortSelect").required(),
                rule(Delivery, "select#selectDeliveryType"),
                rule(Next, "#continueBar > div.chooseTicketsOfferDiv > button"),
            ]);
        }
    }
    Plan::Idle
}
