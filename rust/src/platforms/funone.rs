use super::native::{rule, steps, Kind::*, Plan};
use url::Url;

pub(super) fn funone_main(url: &Url) -> Plan {
    let path = url.path();
    if path.starts_with("/login") {
        return Plan::Manual("請手動登入 FunOne。");
    }
    if path.starts_with("/activity/activity_detail/") {
        return steps([
            rule(Manual, ".activity_aged_18_limit_modal"),
            rule(Date, ".round_info,.round_info--js").inside("button"),
            rule(ComingSoon, "body").inspect("cs:funone-activity"),
        ]);
    }
    if path.starts_with("/purchase_choose_ticket") {
        return steps([
            rule(Manual,".modal_action"),
            rule(Area,".zone_box:has(.zone_name)"),
            rule(Quantity,".ticket_info,.ticket-type,div:has(>button + input + button):not(.ticket_info *,.ticket-type *)")
                .inside("input[type=text],input[type=number]").counter("input + button","button:has(+ input)").required(),
            rule(Agree,".checkbox_block input[type=checkbox],.checkbox_block:not(:has(input[type=checkbox])) .checkbox").inspect("terms"),
            rule(Next,"button,input[type=submit]").named(&["下一步","確認","立即購買","送出","Next","Submit","Confirm","提交","確定","購買"]),
        ]);
    }
    if path.starts_with("/purchase_fill_form/") {
        return steps([
            rule(Field, "input[type=tel][autocomplete=tel]").value("/contact/phone"),
            rule(Field, "input[autocomplete=name]").value("/contact/real_name"),
            rule(Field, "input[type=email][autocomplete=email]").value("/contact/email"),
            rule(Agree, ".checkbox_block input[type=checkbox],.checkbox_block:not(:has(input[type=checkbox])) .checkbox").inspect("terms"),
            rule(Manual, "form"),
        ]);
    }
    Plan::Idle
}
