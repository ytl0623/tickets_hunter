use super::native::{login, rule, steps, Kind::*, Plan};
use serde_json::Value;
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
            rule(Quantity,".row.py-1.py-md-4:has(.count-button),.v-expansion-panel:has(.count-button):not(:has(.v-expansion-panel,.row.py-1.py-md-4))")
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

pub(super) fn terms_label(label: &str) -> bool {
    let text = label.to_lowercase();
    !["行銷","電子報","訂閱","推播","廣告","捐贈","加購","marketing","newsletter","subscribe","donat"]
        .iter().any(|word| text.contains(word))
        && ["同意","條款","規則","規定","須知","閱讀","詳閱","agree","terms"].iter().any(|word| text.contains(word))
}
