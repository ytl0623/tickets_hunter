use super::native::{login, rule, steps, Kind::*, Plan};
use url::Url;

pub(super) fn famiticket_main(url: &Url) -> Plan {
    let path = url.path().to_ascii_lowercase();
    if path.ends_with("/home/user/signin") && url.host_str() == Some("www.famiticket.com.tw") {
        return login("fami", "#usr_act", "#usr_pwd");
    }
    if path.starts_with("/home/activity/info/") {
        return steps([
            rule(Wait, "#queueModal.show"),
            rule(Manual, "#alertModal.show,#verifyModal.show,#verifyPrefModal.show,.verify-question"),
            rule(Click, "#buyWaiting"),
            rule(ComingSoon, "body").inspect("cs:fami-activity"),
        ]);
    }
    if path.starts_with("/sales/home/index/") {
        return steps([
            rule(Click, ".purchase-detail .purchase-detail__next").named(&[
                "下一步",
                "Next",
                "確認訂單",
            ]),
            rule(Manual, "#alertModal,.purchase-detail"),
            rule(Quantity, ".ticket").inside("select"),
            rule(
                Agree,
                "input.ts-note__check,.ts-note__check input[type=checkbox]",
            ),
            rule(Next, ".ts-opts__auto"),
            rule(Area, ".area-list a.area,div > a.area"),
            rule(Date, ".session__list > tbody > tr").inside("button"),
            rule(ComingSoon, "body").inspect("cs:fami-sales"),
        ]);
    }
    Plan::Idle
}
