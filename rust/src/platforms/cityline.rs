use super::native::{login, rule, steps, Kind::*, Plan};
use url::Url;

pub(super) fn cityline_main(url: &Url) -> Plan {
    let path = url.path().to_ascii_lowercase();
    let host = url.host_str().unwrap_or("");
    if path == "/login.html" && matches!(host, "www.cityline.com" | "www.cityline.com.hk") {
        return login(
            "cityline",
            "input[type=email].ant-input,input[type=text].ant-input",
            "input.ant-input[type=password]",
        );
    }
    if path == "/events.html" {
        return steps([
            rule(Click,"button.cookie-accept"),
            rule(Remove,"div.advertisement:not(:has(.buyTicketBox,#buyTicketBtn)), div.ad-banner:not(:has(.buyTicketBox,#buyTicketBtn))"),
        ]);
    }
    if host.starts_with("shows.") {
        return steps([
            rule(Click, "button#buyTicketBtn"),
            rule(ComingSoon, "body").inspect("cs:click-empty"),
        ]);
    }
    if host.starts_with("venue.") && path.ends_with("/eventdetail") {
        return steps([
            rule(Manual, "div.modal-content button.btn-login"),
            rule(Date, "button.date-time-position"),
            rule(Click, "button.btn-outline-primary.purchase-btn"),
            rule(ComingSoon, "body").inspect("cs:date-empty"),
        ]);
    }
    if host.starts_with("venue.") && path.ends_with("/performance") {
        return steps([
            rule(Area,"div.form-check:has(.price-degree,.price-num):not(:has(.price-limited [data-i18n*='soldout']))").inside("input[type=radio]").inspect("price").required(),
            rule(Quantity,"select.select-num").required(),
            rule(Next,"button#expressPurchaseBtn,button.btn-express-purchase"),
            rule(Next,"button.btn-next,button[onclick*='expressPurchaseCallBack']").named(&["Next","下一步","立即購買","快速購票","Express Purchase"]),
        ]);
    }
    Plan::Idle
}
