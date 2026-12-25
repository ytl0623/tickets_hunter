use super::native::{login, rule, steps, Kind::*, Plan};
use url::Url;

pub(super) fn fansigo_main(url: &Url) -> Plan {
    let path = url.path();
    if url.host_str() == Some("fansidev.auth.ap-southeast-1.amazoncognito.com") {
        return if matches!(path, "/login" | "/oauth2/authorize") {
            login("fansigo", "#signInFormUsername", "#signInFormPassword")
        } else {
            Plan::Idle
        };
    }
    if path == "/login" {
        return steps([rule(Click, "button").named(&[
            "其他方式",
            "Use another login method",
            "Another login method",
        ])]);
    }
    if path.starts_with("/events/") {
        return steps([
            rule(Date, "a[href*='/tickets/show/']"),
            rule(ComingSoon, "body").inspect("cs:fansigo-event"),
        ]);
    }
    if path.starts_with("/tickets/show/") {
        return steps([
            rule(ComingSoon, "body").inspect("cs:fansigo-show"),
            rule(Quantity, "li.list-none:has(h3)")
                .inside(".quantity-selector,button + span,button + div,input[type=number]")
                .counter("button:last-of-type", "button:first-of-type")
                .required(),
            rule(Next, "button:not(li.list-none button)").named(&[
                "Next",
                "Submit",
                "Buy",
                "Continue",
                "Get ticket",
                "取得訂單",
                "下一步",
                "購買",
                "Checkout",
                "結帳",
            ]),
        ]);
    }
    Plan::Idle
}
