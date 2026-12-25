use super::native::{choose, paused, rule, steps, Kind::*, Plan, Row};
use crate::cdp_common::CdpTab;
use anyhow::Result;
use serde_json::{json, Value};
use std::time::Duration;
use url::Url;

pub(super) fn event(url: &Url) -> bool {
    let p = url.path().to_ascii_lowercase();
    p.starts_with("/activityinfo/details/")
        || p.starts_with("/event/") && url.host_str() == Some("ticket.ibon.com.tw")
}

fn event_area(url: &Url) -> bool {
    url.host_str() == Some("ticket.ibon.com.tw")
        && url.path().to_ascii_lowercase().starts_with("/event/")
        && url.path().trim_matches('/').split('/').count() >= 3
}

fn area_rule() -> super::native::Rule {
    rule(Area,"table.table tbody tr:has(td a):not(:has(select)),table[class*=area] tbody tr:has(a):not(:has(select))")
        .inside("td a").inspect("availability")
}

pub(super) fn ibon_main(url: &Url, cfg: &Value) -> Plan {
    let path = url.path().to_ascii_lowercase();
    if path.contains("loginhuiwan") || path.contains("/vaildate/") {
        return Plan::Manual("請手動完成會員或資格驗證。");
    }
    if url.host_str() == Some("tour.ibon.com.tw") && path.starts_with("/event/") {
        if path.ends_with("/options") {
            return steps([
                rule(Quantity, "select#input-qty,select[id*=qty]").required(),
                rule(Next, "button").named(&["加入訂購"]),
            ]);
        }
        if path.ends_with("/checkout") {
            return Plan::Checkout;
        }
        return steps([
            rule(Click, "button").named(&["立即購票", "搶票", "購票", "Buy"]),
            rule(ComingSoon, "body").inspect("cs:click-empty"),
        ]);
    }
    if event_area(url) {
        return steps([
            rule(Manual, "#content div.form-group input[type=text]"),
            area_rule(),
            rule(Area, "table.table tr:has(td:nth-child(4)):not(:has(a,select,button))").inspect("availability"),
            rule(Date, "tr:has(button.btn-buy),.tr:has(button.btn-buy)").inside("button.btn-buy"),
        ]);
    }
    if event(url) {
        return steps([
            rule(Date, "tr:has(button.btn-buy),.tr:has(button.btn-buy)").inside("button.btn-buy")
        ]);
    }
    if path.contains("/utk02/utk0203_") {
        return steps([
            rule(Agree, "input#agreen").required(),
            rule(Click, "a.btn.btn-pink.continue").named(&["繼續","下一步","Continue","Next"]).inspect("non-realname"),
        ]);
    }
    if path.contains("utk0207_") {
        return steps([
            rule(Agree, "input#agreen").required(),
            rule(Manual, "a.btn.btn-pink.continue"),
        ]);
    }
    if path.contains("/utk02/utk0201_")
        || path.contains("/utk02/utk0202_")
        || path.starts_with("/eventbuy/")
    {
        let mut rules=vec![
            rule(Manual,"#content div.form-group input[type=text]"),
            rule(Date,"tr:has(button.btn-buy),.tr:has(button.btn-buy)").inside("button.btn-buy"),
            area_rule(),
            rule(Quantity,"table.rwdtable tbody tr,table.table tbody tr").inside("select.form-control-sm,select[name*=AMOUNT_DDL]"),
        ];
        if cfg["advanced"]["disable_adjacent_seat"] == true {
            rules.push(rule(
                Agree,
                "div.not-consecutive .custom-control input[type=checkbox]",
            ));
        }
        rules.push(rule(Agree, ".asp-checkbox > input[type=checkbox]"));
        rules.push(
            rule(Next, "a[id*=AddShopingCart],a.btn.btn-primary.btn-block,#ctl00_ContentPlaceHolder1_A2,#ticket-wrap > a.btn,#ticket-wrap > a[onclick]")
                .named(&["下一步", "加入購物車"]),
        );
        return steps(rules);
    }
    Plan::Idle
}

fn attr<'a>(node: &'a Value, key: &str) -> Option<&'a str> {
    node["attributes"]
        .as_array()?
        .as_chunks::<2>()
        .0
        .iter()
        .find(|pair| pair[0] == key)?
        .get(1)?
        .as_str()
}

fn gather(node: &Value, shadow: bool, rows: &mut Vec<Row>) {
    if shadow
        && (node["nodeName"] == "TR"
            || attr(node, "class").is_some_and(|v| v.split_whitespace().any(|c| c == "tr")))
    {
        let mut queue = vec![node];
        let mut label = String::new();
        let mut button = None;
        while let Some(n) = queue.pop() {
            if n["nodeName"] == "#text" {
                label.push_str(n["nodeValue"].as_str().unwrap_or(""));
                label.push(' ')
            }
            if n["nodeName"] == "BUTTON"
                && attr(n, "class").is_some_and(|s| s.split_whitespace().any(|c| c == "btn-buy"))
                && attr(n, "disabled").is_none()
            {
                button = n["nodeId"].as_u64();
            }
            if let Some(children) = n["children"].as_array() {
                queue.extend(children.iter().rev())
            }
        }
        if let Some(i) = button {
            rows.push(Row {
                i: i as usize,
                label,
                ..Default::default()
            })
        }
    }
    for key in ["children", "shadowRoots"] {
        for child in node[key].as_array().into_iter().flatten() {
            gather(child, shadow || key == "shadowRoots", rows)
        }
    }
}

// 封閉式 Shadow DOM 由 CDP 原生取得，點擊前再次確認網址與暫停旗標。
pub(super) async fn shadow_date_auto_select(tab: &CdpTab, url: &Url, cfg: &Value) -> Result<bool> {
    if cfg["date_auto_select"]["enable"] != true {
        return Ok(false);
    }
    let wait = Duration::from_secs(2);
    let doc = tab
        .send("DOM.getDocument", json!({"depth":-1,"pierce":true}), wait)
        .await?;
    let mut rows = vec![];
    gather(&doc["root"], false, &mut rows);
    let Some(row) = choose(Date, &rows, cfg, true) else {
        return Ok(false);
    };
    tab.send("DOM.scrollIntoViewIfNeeded", json!({"nodeId":row.i}), wait)
        .await?;
    if paused() || tab.evaluate("(() => location.href)()").await? != url.as_str() {
        return Ok(false);
    }
    tab.click_node(row.i as i64).await?;
    Ok(true)
}
