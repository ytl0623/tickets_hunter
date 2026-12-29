use super::native::{login, rule, steps, Kind::*, Plan};
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;
use url::Url;

pub(super) fn ticketplus_main(url: &Url, cfg: &Value) -> Plan {
    let path = url.path().to_ascii_lowercase();
    if path == "/"
        && url.host_str() == Some("ticketplus.com.tw")
        && cfg["accounts"]["ticketplus_account"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    {
        return login(
            "ticketplus",
            "input[placeholder='手機號碼 *']",
            "input[type=password]",
        );
    }
    if path.starts_with("/activity/") {
        return steps([
            rule(Manual,".v-dialog--active"),
            rule(Date,"div#buyTicket .sesstion-item,div#buyTicket .eventClass:not(.sesstion-item .eventClass)").inside("button.nextBtn,button"),
            rule(ComingSoon, "body").inspect("cs:ticketplus-activity"),
        ]);
    }
    if path.starts_with("/order/") {
        return steps([
            rule(Manual,".v-dialog--active,.exclusive-code"),
            rule(Area, PANELS).inside(".v-expansion-panel-header").inspect("panel"),
            rule(Quantity,".row.py-1.py-md-4:has(.count-button),.v-expansion-panel-content .row:has(.count-button),.v-expansion-panel:has(.count-button):not(:has(.v-expansion-panel,.row.py-1.py-md-4,.v-expansion-panel-content .row))")
                .inside(".count-button input,.count-button button + span,.count-button button + div,.count-button .count,.count-button > span:not(.mdi),.count-button:not(:has(input,span:not(.mdi),button + div))")
                .counter(".count-button .mdi-plus",".count-button .mdi-minus").inspect("panel-quantity").required(),
            rule(Agree,"input[type=checkbox]").inspect("terms"),
            rule(Next,"div.order-footer button.nextBtn,button.nextBtn"),
            rule(Next,"button:not(.nextBtn)").named(&["下一步", "Next"]),
        ]);
    }
    if (path.starts_with("/confirm/") || path.starts_with("/confirmseat/"))
        && path.trim_end_matches('/').split('/').count() == 4
    {
        return Plan::Checkout;
    }
    Plan::Idle
}

pub(super) const PANELS: &str = ".seats-area .v-expansion-panel:not(:has(.seats-area))";

// TicketPlus addCount() mutates currentArea.count in place, updating the panel
// header text from "剩餘 15" -> "剩餘 14" or "熱賣中" -> "剩餘 20". Strip those
// dynamic availability tokens so identity checks keep tracking the same panel
// while still distinguishing areas by name and price.
pub(super) fn stable_panel_label(label: &str) -> String {
    static DYNAMIC: OnceLock<Regex> = OnceLock::new();
    let re = DYNAMIC.get_or_init(|| {
        Regex::new(
            r"(?i)(?:剩餘|剩下|剩余|remaining|available|left)\s*[:：]?\s*\d+|\b\d+\s*left\b|熱賣中|熱售中|hot\s*sale",
        )
        .expect("valid ticketplus dynamic label regex")
    });
    re.replace_all(label, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn terms_label(label: &str) -> bool {
    let text = label.to_lowercase();
    !["行銷","電子報","訂閱","推播","廣告","捐贈","加購","marketing","newsletter","subscribe","donat"]
        .iter().any(|word| text.contains(word))
        && ["同意","條款","規則","規定","須知","閱讀","詳閱","agree","terms"].iter().any(|word| text.contains(word))
}

#[cfg(test)]
mod tests {
    use super::stable_panel_label;

    #[test]
    fn panel_label_ignores_dynamic_remaining_and_hot_sale() {
        assert_eq!(
            stable_panel_label("全區 剩餘 15 NT.3,500"),
            stable_panel_label("全區 剩餘 14 NT.3,500")
        );
        assert_eq!(
            stable_panel_label("全區 熱賣中 NT.3,500"),
            stable_panel_label("全區 剩餘 20 NT.3,500")
        );
        assert_eq!(
            stable_panel_label("全區 剩餘 1 NT.3,500"),
            stable_panel_label("全區 剩餘 0 NT.3,500")
        );
        assert_ne!(
            stable_panel_label("全區 剩餘 15 NT.3,500"),
            stable_panel_label("全區 剩餘 15 NT.1,800")
        );
        assert_ne!(
            stable_panel_label("A區 剩餘 15 NT.3,500"),
            stable_panel_label("B區 剩餘 15 NT.3,500")
        );
    }
}
