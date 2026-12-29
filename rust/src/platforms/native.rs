//! 各平台共用的分頁狀態。每輪只做一個動作，下輪重新讀取 DOM 確認結果。
use super::router::{platform_for, Platform};
use crate::cdp_common::{
    check_and_handle_pause, check_and_handle_quit, CdpTab, CONST_NATIVE_INPUT_SETTER_JS,
};
use crate::util;
use anyhow::Result;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use url::Url;

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Continue,
    Deferred,
    Checkout,
    Switch(String),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Kind {
    Date,
    Time,
    Area,
    KhamArea,
    Quantity,
    Agree,
    SeatMode,
    Click,
    Next,
    Manual,
    Wait,
    Remove,
    Field,
    Delivery,
    HktConfirm,
    MelonSeat,
    MelonDelivery,
    ComingSoon,
    KktixCaptcha,
}
use Kind::*;

type Css = &'static str;

#[derive(Clone, Copy)]
pub(super) struct Rule {
    kind: Kind,
    row: Css,
    control: Css,
    plus: Css,
    minus: Css,
    labels: &'static [&'static str],
    detail: &'static str,
    field: Css,
    required: bool,
}

impl Rule {
    pub(super) fn new(kind: Kind, row: Css) -> Self {
        Self {
            kind,
            row,
            control: "",
            plus: "",
            minus: "",
            labels: &[],
            detail: "",
            field: "",
            required: false,
        }
    }
    pub(super) fn inside(mut self, selector: Css) -> Self {
        self.control = selector;
        self
    }
    pub(super) fn counter(mut self, plus: Css, minus: Css) -> Self {
        self.plus = plus;
        self.minus = minus;
        self
    }
    pub(super) fn named(mut self, labels: &'static [&'static str]) -> Self {
        self.labels = labels;
        self
    }
    pub(super) fn inspect(mut self, detail: &'static str) -> Self {
        self.detail = detail;
        self
    }
    pub(super) fn value(mut self, field: Css) -> Self {
        self.field = field;
        self
    }
    pub(super) fn required(mut self) -> Self {
        self.required = true;
        self
    }
}

pub(super) enum Plan {
    Idle,
    Checkout,
    Manual(&'static str),
    Login {
        account: Css,
        user: Css,
        password: Css,
    },
    Steps(Vec<Rule>),
}

pub(super) fn login(account: Css, user: Css, password: Css) -> Plan {
    Plan::Login {
        account,
        user,
        password,
    }
}

pub(super) fn steps(rules: impl IntoIterator<Item = Rule>) -> Plan {
    Plan::Steps(rules.into_iter().collect())
}

pub(super) fn rule(kind: Kind, row: Css) -> Rule {
    Rule::new(kind, row)
}

fn plan(site: Platform, url: &Url, config: &Value) -> Plan {
    use super::*;
    match site {
        Platform::Kktix => kktix::kktix_main(url, config),
        Platform::Famiticket => famiticket::famiticket_main(url),
        Platform::Ibon => ibon::ibon_main(url, config),
        Platform::Kham => kham::kham_main(url, config),
        Platform::Ticketplus => ticketplus::ticketplus_main(url, config),
        Platform::Cityline => cityline::cityline_main(url),
        Platform::Hkticketing => hkticketing::hkticketing_main(url),
        Platform::Funone => funone::funone_main(url),
        Platform::Fansigo | Platform::FansigoSignin => fansigo::fansigo_main(url),
        Platform::Melon => melon::melon_main(url),
        Platform::Facebook => facebook::facebook_main(),
        Platform::Tixcraft => Plan::Idle,
    }
}

// 登入後回到同一平台原先設定的活動。訂單、付款、外部與登入頁面不得當成返回目標。
fn return_to_event<'a>(site: Platform, url: &Url, cfg: &'a Value) -> Option<&'a str> {
    let home = cfg["homepage"].as_str()?;
    let target = Url::parse(home).ok()?;
    if platform_for(home) != Some(site) || target.port().is_some() || url == &target {
        return None;
    }
    let path = url.path().trim_end_matches('/').to_ascii_lowercase();
    let event = target.path().to_ascii_lowercase();
    let valid = match site {
        Platform::Famiticket => path == "/home" && event.starts_with("/home/activity/info/"),
        Platform::Cityline => {
            matches!(path.as_str(), "" | "/events.html")
                && (target.host_str()?.starts_with("shows.") || event.ends_with("/eventdetail"))
        }
        Platform::Kktix => {
            path.is_empty() && event.starts_with("/events/") && !event.contains("/registrations/")
        }
        Platform::Hkticketing => {
            matches!(path.as_str(), "" | "/default.aspx") && event.ends_with("/shows/show.aspx")
        }
        Platform::Ibon => {
            matches!(path.as_str(), "" | "/index/entertainment") && super::ibon::event(&target)
        }
        Platform::Kham => {
            url.host_str() == target.host_str()
                && (path.is_empty() || path.ends_with("utk0101_.aspx"))
                && event.contains("/utk02/utk0201_")
        }
        _ => false,
    };
    valid.then_some(home)
}

// 僅回傳可見標籤、選項和數量，不讀取登入、驗證或付款欄位的內容。
#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub(super) struct Row {
    pub(super) i: usize,
    pub(super) label: String,
    pub(super) button: String,
    pub(super) disabled: bool,
    pub(super) checked: bool,
    pub(super) value: String,
    pub(super) max: Option<u64>,
    pub(super) options: Vec<(String, String)>,
    pub(super) panel: Option<usize>,
    pub(super) remaining: Option<String>,
}
#[derive(Deserialize)]
struct Page {
    epoch: f64,
    ready: bool,
    groups: Vec<Vec<Row>>,
    challenge: Option<String>,
}

// 同一輪的選擇器共用 DOM 快照，瀏覽器只負責讀取屬性。規則、比對和狀態全部留在 Rust。
const RADIO_LABEL: &str = r#"
const radioLabel = e => Array.from(e.labels||[]).filter(l=>l.getClientRects().length && getComputedStyle(l).visibility!=='hidden')
    .map(l=>(l.innerText || l.textContent || '').trim()).join(' ') || e.getAttribute('aria-label') || '';
"#;
// KKTIX 的背景標章會常駐。僅辨認標章內的非互動框架，另開的驗證視窗仍需使用者處理。
const VALIDATION: &str = r#"
const visible = e => !!(e && e.getClientRects().length && getComputedStyle(e).visibility !== 'hidden');
const validation = () => {
    const controls = doc.querySelectorAll('img[alt=vCode],input[placeholder*="驗證碼"],input[autocomplete=one-time-code],input[name*="captcha" i],input[id*="captcha" i],input#CHK,input[id$="_CHK"],#authpopup,#pop_waiting,iframe[src*="challenges.cloudflare.com"],iframe[src*="recaptcha"],input[name*="verifyCode" i],.custom-captcha-inner input');
    for(const e of controls) {
        if(!visible(e)) continue;
        if(kktixForm && e.matches('.grecaptcha-badge iframe[src*="recaptcha"]')) {
            const url = new URL(e.src);
            if(url.pathname.endsWith('/anchor') && url.searchParams.get('size')==='invisible') continue;
        }
        if(kktixForm && (e.closest('.custom-captcha-inner, .custom-captcha') || e.matches('input[name="captcha_answer"]'))) {
            continue;
        }
        if(e.matches('iframe')) return 'frame';
        if(e.matches('input,img')) return 'field';
        return 'prompt';
    }
    return null;
};
"#;
// 快照與點擊前使用相同的標籤，避免重新排序後點錯票區。
const ROW_LABEL: &str = r#"
const text = e => (e?.innerText || e?.textContent || e?.getAttribute('aria-label') || '').trim().slice(0,1024);
const keyed = (e,suffix) => {
    const key=e.getAttribute('key');
    return key ? doc.getElementById(key+suffix)?.value || '' : '';
};
const rowLabel = (r,e,detail) => {
    if(detail==='price') return [text(r.querySelector('.price-degree')),text(r.querySelector('.price-num'))].join(' ').trim();
    if(detail==='panel') return text(e);
    if(detail==='rwd'||detail==='rwd-fixed')
        return [keyed(e,'_PRICE_AREA_NAME'),keyed(e,'_NAME')].join(' ').trim() || text(e.closest('tr')) || text(r);
    if(detail==='terms') return Array.from(e.labels||[]).map(text).join(' ') ||
        text(e.closest('.v-input,.checkbox_block,label')) || text(e.parentElement);
    return text(r)||r.title||'';
};
const blocked = e => !!e.closest(':disabled,[aria-disabled=true],.disabled,.disabledBtn,.v-btn--disabled,.sold-out,.soldout,.Soldout,.unavailable,.disbled') ||
    (e.matches('.yd_btn--link') && e.style?.cursor==='default') ||
    (kktixForm && e.matches('button.btn-disabled-alt'));
"#;
const READ: &str = r#"
const panels = spec.some(s=>s[4]==='panel') ? Array.from(doc.querySelectorAll(panelSelector)) : [];
const describe = (r,e,i,qty,detail) => {
    const sel=e.tagName==='SELECT', v=qty && !e.matches('input[type=password]') ? (e.value ?? text(e)) : '';
    const options=sel?Array.from(e.options).filter(o=>!o.disabled && !o.hidden && o.value!=='').map(o=>[o.value,o.text.trim()]):[];
    const item={i,label:rowLabel(r,e,detail),button:text(e)||(e.matches('input[type=submit],input[type=button]')?e.value:''),disabled:blocked(e)||blocked(r),checked:!!(e.checked||e.matches('.v-expansion-panel--active,.active,.selected,.on,[aria-selected=true],[aria-checked=true]')||r.matches('.v-expansion-panel--active,.active,.selected,.on,[aria-selected=true]')),
        value:sel?e.value:(qty?String(v).trim():''),max:e.max && +e.max>0?+e.max:null, options};
    if(detail==='terms') item.checked=e.matches('input') ? e.checked :
        e.matches('.checked,.active,[aria-checked=true]')||!!e.closest('.checkbox_block.active');
    if(detail==='non-realname' && doc.body.innerText.includes('實名制')) item.disabled=true;
    if(detail==='availability') item.remaining=text(r.querySelector('td[data-title^="空位"]') || (r.cells?.length>=4?r.cells[3]:null));
    if(detail==='rwd'||detail==='rwd-fixed') item.remaining=keyed(e,'_LAST_AMOUNT');
    if(detail==='udn' && +e.getAttribute('perflimit')>0) item.max=+e.getAttribute('perflimit');
    if(detail==='panel') item.checked=r.matches('.v-expansion-panel--active')||e.matches('[aria-expanded=true]');
    if(detail==='panel-quantity' && panels.length) {
        const index=panels.indexOf(r.closest(panelSelector));
        if(index>=0)item.panel=index;
    }
    return item;
};
const scan = ([rows,child,qty,seat,detail]) => {
    if(detail && detail.startsWith('cs:')) {
        if(doc.readyState!=='complete') return [];
        const body = (doc.body?.innerText || '').toLowerCase();
        const hasAny = arr => arr.some(t => body.includes(t));
        const csTexts = ['尚未開賣','未開賣','尚未開始','報名尚未開始','尚未開始報名','即將開賣','即將開售','尚未開放','未開售','not started','coming soon','not available','まだ発売'];
        const countdownTexts = ['開賣倒數','after the countdown'];
        const notEligTexts = ['not eligible yet','請先點擊上方'];
        const mode = detail.slice(3);
        let status = '';
        if(mode==='kktix-new') {
            const h1 = (doc.querySelector('main h1')?.innerText || '');
            if(h1.includes('目前網站人流眾多') || doc.querySelector('#cf-time,.queue-page')) return [];
            const appHtml = doc.querySelector('#registrationsNewApp')?.innerHTML || '';
            if(appHtml.includes('{{')) return [];
            const qtyInputs = Array.from(doc.querySelectorAll('div.display-table-row input,div.ticket-item input,.ticket-unit input')).filter(i=>!i.disabled && i.type!=='hidden' && visible(i) && !i.matches('.member-code,[name*=code]'));
            if(qtyInputs.length>0) return [];
            const units = Array.from(doc.querySelectorAll('.ticket-unit,div.display-table-row:not(.ticket-list-header),div.ticket-item'));
            if(units.length>0 || hasAny(csTexts)) status='reload';
        } else if(mode==='kktix-event') {
            const h1 = (doc.querySelector('main h1')?.innerText || '');
            if(h1.includes('目前網站人流眾多') || doc.querySelector('#cf-time,.queue-page')) return [];
            status='reload';
        } else if(mode==='fansigo-show') {
            if(hasAny(countdownTexts)) status='countdown';
            else if(Array.from(doc.querySelectorAll('li.list-none')).some(li=>notEligTexts.some(t=>(li.innerText||'').toLowerCase().includes(t)))) status='not_eligible';
            else {
                const hasHeading = hasAny(['選擇票券種類','select tickets']);
                const items = Array.from(doc.querySelectorAll('li.list-none'));
                const soTexts = ['已售完','你已太晚','sold out','late to the party'];
                const anyOnSale = items.some(li => {
                    const t = (li.innerText||'').toLowerCase();
                    return li.querySelectorAll('button').length>0 && !csTexts.some(w=>t.includes(w)) && !soTexts.some(w=>t.includes(w));
                });
                if(hasHeading && items.length>0 && !anyOnSale) status='reload';
            }
        } else if(mode==='fansigo-event') {
            if(hasAny(countdownTexts)) status='countdown';
            else if(hasAny(['請選擇活動場次進行購買','select a session to purchase.']) || hasAny(csTexts)) status='reload';
        } else if(mode==='ticketplus-activity') {
            const spinner = doc.querySelector('.v-progress-circular__info,.v-progress-circular');
            const bt = doc.querySelector('#buyTicket');
            if(!spinner && (bt || hasAny(csTexts))) status='ticketplus_refresh';
        } else if(mode==='fami-activity') {
            const btn = doc.querySelector('#buyWaiting');
            const modalOpen = !!doc.querySelector('#alertModal.show,#verifyModal.show,#verifyPrefModal.show,#queueModal.show');
            if(!modalOpen && (!btn || btn.disabled || !visible(btn) || csTexts.some(w=>(btn.innerText||'').toLowerCase().includes(w)))) status='reload';
        } else if(mode==='fami-sales') {
            const hasStep = !!doc.querySelector('.ticket,.area-list a.area,div > a.area,.purchase-detail');
            if(!hasStep) status='fami_home_or_reload';
        } else if(mode==='funone-activity') {
            if(hasAny(csTexts) || !doc.querySelector('.round_info button:not(:disabled),.round_info--js button:not(:disabled)')) status='reload';
        } else if(mode==='melon-perf') {
            if(!doc.querySelector('#pop_waiting,#authpopup')) status='reload';
        } else if(mode==='date-empty' || mode==='click-empty') {
            status='reload';
        }
        return status ? [{i:0,label:status,button:'',disabled:false,checked:false,value:'',max:null,options:[]}] : [];
    }
    return Array.from(doc.querySelectorAll(rows)).flatMap((r,i)=>{
        const e=child?r.querySelector(child):r;
        if(!e)return [];
        if(detail==='melon' && !/stepticket/i.test(doc.location.pathname) &&
           !e.matches("select[id*=ticket i],select[name*=ticket i],select[onchange*='sltTicket']"))return [];
        if(seat && e) {
            const button=radioLabel(e);
            if(!visible(e) && !Array.from(e.labels||[]).some(visible))return [];
            return [{...describe(r,e,i,false),checked:e.checked,button}];
        }
        const wrapped=detail==='terms' && (Array.from(e.labels||[]).some(visible)||visible(e.closest('.v-input,.checkbox_block')));
        return visible(e)||wrapped||visible(r)&&e.matches('input[type=radio],input[type=checkbox]') ? [describe(r,e,i,qty,detail)] : [];
    });
};
return {epoch:Math.trunc(performance.timeOrigin),ready:doc.readyState==='complete',challenge:validation(),groups:spec.map(scan)};
"#;

fn kktix_form(url: &Url) -> bool {
    url.path()
        .trim_end_matches('/')
        .ends_with("/registrations/new")
        && platform_for(url.as_str()) == Some(Platform::Kktix)
}

fn context(url: &Url, frame: bool) -> String {
    let doc = if frame {
        "document.querySelector('#oneStopFrame')?.contentDocument || document"
    } else {
        "document"
    };
    format!(
        "if(location.href!=={})return null;const doc={doc};",
        json!(url.as_str())
    )
}

async fn read(tab: &CdpTab, url: &Url, frame: bool, rules: &[Rule]) -> Result<Option<Page>> {
    let spec: Vec<_> = rules
        .iter()
        .map(|r| (r.row, r.control, matches!(r.kind, Quantity | Field), r.kind == SeatMode, r.detail))
        .collect();
    let js = format!(
        "(() => {{{}const kktixForm={},panelSelector={},spec={};{VALIDATION}{ROW_LABEL}{RADIO_LABEL}{READ}}})()",
        context(url, frame),
        kktix_form(url),
        json!(super::ticketplus::PANELS),
        json!(spec)
    );
    let data = tab
        .evaluate_with_timeout(&js, Duration::from_secs(2))
        .await?;
    Ok(serde_json::from_value(data)?)
}

fn sold(label: &str) -> bool {
    let lower = label.to_lowercase();
    [
        "已售完",
        "售罄",
        "選購一空",
        "銷售一空",
        "尚未開賣",
        "未開賣",
        "尚未開始",
        "報名尚未開始",
        "尚未開始報名",
        "即將開賣",
        "即將開售",
        "尚未開放",
        "未開售",
        "not started",
        "sold out",
        "soldout",
        "not available",
        "coming soon",
        "매진",
        "完売",
        "まだ発売",
    ]
    .iter()
    .any(|s| lower.contains(s))
}

fn quantity(config: &Value) -> u64 {
    config["ticket_number"].as_u64().unwrap_or(0)
}

// 只接受明確的下一步文字或數量後綴，不因包含 Buy、Next 就誤點其他操作。
fn next_label_matches(label: &str, expected: &str) -> bool {
    let label = label.trim();
    if label.eq_ignore_ascii_case(expected) {
        return true;
    }
    let Some((base, count)) = label.split_once(['(', '（']) else { return false; };
    base.trim().eq_ignore_ascii_case(expected)
        && count.strip_suffix([')', '）']).is_some_and(|v| v.trim().parse::<u32>().is_ok())
}

fn option_count(value: &str, text: &str, melon: bool) -> Option<u64> {
    value.trim().parse().ok().or_else(|| if melon {text.trim().parse().ok()} else {None})
}

// 先找可提供足額的票種，避免只查第一列套票。Melon 依原站流程優先選足額，否則選最大可用張數。
fn quantity_options(rows: &mut [Row], target: u64, site: Platform, allow_less: bool) {
    let melon = site == Platform::Melon;
    let best = |row: &Row| row.options.iter()
        .filter_map(|(v,t)| option_count(v,t,melon))
        .filter(|n| *n>0 && *n<=target)
        .max();
    let largest = rows.iter().filter(|r| !r.disabled && !sold(&r.label)).filter_map(best).max();
    for row in rows.iter_mut().filter(|r| !r.options.is_empty()) {
        let exact = best(row)==Some(target);
        row.disabled |= !exact && (site==Platform::Famiticket || (!melon && !allow_less) || best(row)!=largest);
    }
}

pub(super) fn choose<'a>(
    kind: Kind,
    rows: &'a [Row],
    cfg: &Value,
    filter: bool,
) -> Option<&'a Row> {
    let date = matches!(kind, Date | Time);
    let (group, key, fallback) = if date {
        ("date_auto_select", "date_keyword", "date_auto_fallback")
    } else {
        ("area_auto_select", "area_keyword", "area_auto_fallback")
    };
    let setting = &cfg[group];
    let keyword = setting[key].as_str().unwrap_or("").trim();
    let candidates: Vec<_> = rows
        .iter()
        .filter(|r| {
            if r.disabled || sold(&r.label) || (r.label.is_empty() && kind != Quantity) {
                return false;
            }
            if (kind != Quantity || filter)
                && !r.label.is_empty()
                && util::reset_row_text_if_match_keyword_exclude(cfg, &r.label)
            {
                return false;
            }
            if !date && cfg["tixcraft"]["allow_less_tickets"] != true {
                if r.max.is_some_and(|max| max < quantity(cfg)) {
                    return false;
                }
                for token in ["剩餘", "剩下", "剩余", "剩 "] {
                    if let Some((_, rest)) = r.label.split_once(token) {
                        let digits: String = rest
                            .trim_start()
                            .chars()
                            .take_while(|c| c.is_ascii_digit())
                            .collect();
                        if digits.parse::<u64>().is_ok_and(|n| n < quantity(cfg)) {
                            return false;
                        }
                    }
                }
            }
            true
        })
        .collect();
    let mut eligible = candidates.clone();
    if filter && !keyword.is_empty() {
        let mut groups = util::parse_keyword_string_to_array(keyword);
        if groups.is_empty() {
            groups.push(keyword.to_owned());
        }
        for term in groups {
            eligible = candidates
                .iter()
                .copied()
                .filter(|r| !r.label.is_empty() && util::is_text_match_keyword(&term, &r.label))
                .collect();
            if !eligible.is_empty() {
                break;
            }
        }
        if eligible.is_empty() && cfg[fallback] == true {
            eligible = candidates
        }
    }
    if let Some(existing) = eligible.iter().find(|r| r.checked) {
        return Some(existing);
    }
    let index = util::get_target_index_by_mode(
        eligible.len(),
        setting["mode"].as_str().unwrap_or_default(),
    )?;
    eligible.get(index).copied()
}

#[derive(Default)]
pub struct Native {
    kham_area: super::kham::AreaState,
    melon_seat: super::melon::SeatState,
    address: String,
    target: String,
    epoch: f64,
    done: HashSet<usize>,
    settle_until: Option<Instant>,
    attempts: HashMap<(usize, usize, String), u8>,
    selected: HashMap<usize, usize>,
    selected_labels: HashMap<usize, String>,
    notices: HashSet<&'static str>,
    submitted: bool,
    saw_verification: bool,
    notified: bool,
    popup_check: Option<Instant>,
    shadow_check: Option<Instant>,
    reload_after: Option<Instant>,
    last_return: Option<Instant>,
    kktix_captcha: super::kktix::KktixCaptchaState,
}

pub(super) fn paused() -> bool {
    check_and_handle_pause() || check_and_handle_quit()
}

impl Native {
    fn notice(&mut self, site: Platform, message: &'static str) {
        if self.notices.insert(message) {
            util::log_line(&format!("[{site:?}] {message}"))
        }
    }

    async fn try_coming_soon_reload(
        &mut self,
        site: Platform,
        url: &Url,
        tab: &CdpTab,
        cfg: &Value,
        mode: &str,
    ) -> Result<()> {
        if cfg["tixcraft"]["auto_reload_coming_soon_page"] != true || !self.done.is_empty() || paused() {
            return Ok(());
        }
        let interval = util::get_reload_interval(cfg, 5.0);
        if !interval.is_finite() || interval <= 0.0 {
            return Ok(());
        }
        let delay = Duration::from_secs_f64(interval.clamp(0.2, 86400.0));
        let due = self.reload_after.get_or_insert_with(|| Instant::now() + delay);
        if Instant::now() < *due {
            return Ok(());
        }
        if tab.evaluate("(() => location.href)()").await? != url.as_str() {
            return Ok(());
        }
        *due = Instant::now() + delay;
        if mode == "ticketplus_refresh" {
            let spinner_active = tab
                .evaluate_with_timeout(
                    "(() => !!document.querySelector('#buyTicket .v-progress-circular__info, #buyTicket .v-progress-circular'))()",
                    Duration::from_secs(1),
                )
                .await
                .ok()
                == Some(Value::Bool(true));
            if spinner_active {
                return Ok(());
            }
            let refreshed = tab
                .evaluate_with_timeout(
                    r#"(() => {
                        const btns = Array.from(document.querySelectorAll('button'));
                        for (const b of btns) {
                            if (b.disabled || b.classList.contains('v-btn--disabled') || !b.getClientRects().length) continue;
                            const t = (b.innerText || b.textContent || '').trim().toLowerCase();
                            if (t.includes('重新整理') || t.includes('refresh') || b.querySelector('.mdi-refresh')) {
                                b.click();
                                return true;
                            }
                        }
                        return false;
                    })()"#,
                    Duration::from_secs(2),
                )
                .await
                .ok()
                == Some(Value::Bool(true));
            if refreshed {
                util::create_debug_logger(Some(cfg))
                    .log("[Ticketplus] 尚未開賣／暫無場次，已點擊頁內重新整理");
                return Ok(());
            }
        }
        if mode == "fami_home_or_reload" {
            if let Some(home) = cfg["homepage"].as_str() {
                if platform_for(home) == Some(Platform::Famiticket)
                    && home.to_ascii_lowercase().contains("/home/activity/info/")
                    && home != url.as_str()
                {
                    util::create_debug_logger(Some(cfg))
                        .log("[Famiticket] 場次尚未開賣，返回活動頁重新檢查");
                    tab.navigate(home).await?;
                    return Ok(());
                }
            }
        }
        util::create_debug_logger(Some(cfg))
            .log(&format!("[{site:?}] 尚未開賣／暫無可選場次，自動重新整理頁面"));
        tab.reload().await?;
        Ok(())
    }

    pub async fn tick(
        &mut self,
        site: Platform,
        address: &str,
        tab: &CdpTab,
        cfg: &Value,
    ) -> Outcome {
        if paused() || platform_for(address) != Some(site) {
            return Outcome::Deferred;
        }
        let Ok(url) = Url::parse(address) else {
            return Outcome::Deferred;
        };
        if tab
            .evaluate_with_timeout("(() => location.href)()", Duration::from_millis(500))
            .await
            .ok()
            .as_ref()
            .and_then(Value::as_str)
            != Some(address)
        {
            return Outcome::Deferred;
        }
        if self.address != address || self.target != tab.target_id() {
            *self = Self {
                address: address.into(),
                target: tab.target_id(),
                last_return: self.last_return,
                ..Default::default()
            };
            util::create_debug_logger(Some(cfg))
                .log(&format!("[PLATFORM] {site:?} 原生 Rust 模組已就緒"));
        }
        match self.dispatch(site, &url, tab, cfg).await {
            Ok(result) => result,
            Err(_) => {
                self.notice(site, "無法確認目前頁面，請檢查分頁狀態。");
                Outcome::Deferred
            }
        }
    }

    async fn dispatch(
        &mut self,
        site: Platform,
        url: &Url,
        tab: &CdpTab,
        cfg: &Value,
    ) -> Result<Outcome> {
        if site.manual_checkout(url.as_str()) {
            return Ok(Outcome::Checkout);
        }
        if self.submitted && site != Platform::Famiticket {
            return Ok(Outcome::Continue);
        }
        if site == Platform::Melon
            && super::melon::performance(url)
            && self
                .popup_check
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(250))
        {
            self.popup_check = Some(Instant::now());
            if let Some(target) = super::melon::popup(tab, url).await? {
                return Ok(Outcome::Switch(target));
            }
        }
        if self.settle_until.is_some_and(|t| t > Instant::now()) {
            return Ok(Outcome::Deferred);
        }
        if let Some(target) = return_to_event(site, url, cfg) {
            if self
                .last_return
                .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
            {
                return Ok(Outcome::Deferred);
            }
            if !paused() {
                self.last_return = Some(Instant::now());
                self.submitted = true;
                tab.navigate(target).await?;
            }
            return Ok(Outcome::Continue);
        }
        let rules = match plan(site, url, cfg) {
            Plan::Idle => return Ok(Outcome::Continue),
            Plan::Manual(message) => {
                self.notice(site, message);
                return Ok(Outcome::Continue);
            }
            Plan::Checkout => return Ok(Outcome::Checkout),
            Plan::Login {
                account,
                user,
                password,
            } => {
                if !self.submitted && !paused() {
                    self.notice(site, "請在瀏覽器確認並完成登入。");
                    let fields = &cfg["accounts"];
                    let id = fields[format!("{account}_account")].as_str().unwrap_or("");
                    let pass = fields[format!("{account}_password")].as_str().unwrap_or("");
                    if id.is_empty() || pass.is_empty() || url.port().is_some() {
                        self.submitted = true;
                    } else {
                        let script = format!(
                            r#"(() => {{
                            {ctx} {CONST_NATIVE_INPUT_SETTER_JS}
                            const a=doc.querySelectorAll({user}),p=doc.querySelectorAll({password});
                            if(a.length!==1||p.length!==1||p[0].type!=='password'||!a[0].matches('input[type=text],input[type=email],input[type=tel],input:not([type])')||!a[0].getClientRects().length||!p[0].getClientRects().length)return false;
                            if(a[0].value||p[0].value||a[0].form!==p[0].form)return true;
                            if(a[0].form&&new URL(a[0].form.action,location.href).origin!==location.origin)return true;
                            if(setNativeInputValue(a[0],{id})&&p[0].isConnected)setNativeInputValue(p[0],{pass});
                            return true;
                        }})()"#,
                            ctx = context(url, false),
                            user = json!(user),
                            password = json!(password),
                            id = json!(id),
                            pass = json!(pass)
                        );
                        self.submitted = true;
                        if tab.evaluate(&script).await? == false {
                            self.submitted = false;
                            return Ok(Outcome::Deferred);
                        }
                    }
                }
                return Ok(Outcome::Continue);
            }
            Plan::Steps(rules) => rules,
        };
        let frame = site == Platform::Melon && super::melon::booking(url);
        let Some(mut page) = read(tab, url, frame, &rules).await? else {
            return Ok(Outcome::Deferred);
        };
        if page.epoch != self.epoch {
            self.epoch = page.epoch;
            self.kham_area = Default::default();
            self.melon_seat = Default::default();
            self.kktix_captcha = Default::default();
            self.done.clear();
            self.selected.clear();
            self.selected_labels.clear();
            self.attempts.clear();
            self.saw_verification = false;
        }
        if let Some(reason) = page.challenge.as_deref() {
            self.saw_verification = true;
            let message = match (site, reason) {
                (Platform::Kktix, "frame") => {
                    "偵測到驗證視窗，請手動完成驗證。視窗關閉後會繼續檢查。"
                }
                (Platform::Kktix, "field") => "偵測到驗證欄位，請手動完成頁面驗證。",
                _ => "請手動完成頁面驗證。",
            };
            self.notice(site, message);
            return Ok(Outcome::Deferred);
        }
        if self.submitted {
            // 全網在相同網址由選票切換至購物車。只允許新出現的購物車按鈕。
            if site != Platform::Famiticket
                || page.groups.first().is_none_or(Vec::is_empty)
                || self.done.contains(&0)
            {
                return Ok(Outcome::Continue);
            }
        }
        if site == Platform::Ibon
            && super::ibon::event(url)
            && page.groups.iter().all(Vec::is_empty)
        {
            let checked = if self
                .shadow_check
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(400))
            {
                self.shadow_check = Some(Instant::now());
                self.submitted = super::ibon::shadow_date_auto_select(tab, url, cfg).await?;
                true
            } else {
                false
            };
            if self.submitted {
                return Ok(Outcome::Continue);
            }
            if checked && page.ready && cfg["date_auto_select"]["enable"] != false {
                self.try_coming_soon_reload(site, url, tab, cfg, "reload")
                    .await?;
            }
            return Ok(Outcome::Continue);
        }
        let mut number_ready = false;
        let mut area_ready = false;
        let mut active_panel = None;
        let mut kktix_captcha_submit: Option<(String, bool)> = None;
        for (idx, (r, rows)) in rules.iter().zip(&mut page.groups).enumerate() {
            if r.detail == "panel-quantity" {
                if let Some(panel) = active_panel {
                    rows.retain(|row| row.panel == Some(panel));
                } else if rows.iter().any(|row| row.panel.is_some()) {
                    return Ok(Outcome::Deferred);
                }
            }
            if r.detail == "panel" && rows.is_empty() && self.selected.contains_key(&idx) {
                return Ok(Outcome::Deferred);
            }
            if rows.is_empty() {
                if r.required && !self.done.contains(&idx) {
                    return Ok(Outcome::Deferred);
                }
                continue;
            }
            if r.kind == Wait {
                return Ok(Outcome::Deferred);
            }
            if r.kind == Manual {
                self.notice(site, "此步驟需要手動確認，請檢查瀏覽器。");
                return Ok(Outcome::Deferred);
            }
            if r.kind == KktixCaptcha {
                if !number_ready {
                    return Ok(Outcome::Deferred);
                }
                let auto_next = cfg["kktix"]["auto_press_next_step_button"]
                    .as_bool()
                    .unwrap_or(true);
                match super::kktix::handle_custom_captcha(
                    tab,
                    cfg,
                    &mut self.kktix_captcha,
                    auto_next,
                )
                .await
                {
                    super::kktix::KktixCaptchaOutcome::NoQuestion => continue,
                    super::kktix::KktixCaptchaOutcome::Waiting => return Ok(Outcome::Deferred),
                    super::kktix::KktixCaptchaOutcome::FilledNoSubmit => {
                        return Ok(Outcome::Continue);
                    }
                    super::kktix::KktixCaptchaOutcome::ManualRequired => {
                        self.saw_verification = true;
                        self.notice(site, "偵測到驗證欄位，請手動完成頁面驗證。");
                        return Ok(Outcome::Deferred);
                    }
                    super::kktix::KktixCaptchaOutcome::FilledReadyToSubmit {
                        answer,
                        had_error_before,
                    } => {
                        kktix_captcha_submit = Some((answer, had_error_before));
                        continue;
                    }
                }
            }
            let allow_less_rem = site != Platform::Famiticket && cfg["tixcraft"]["allow_less_tickets"] == true;
            for row in &mut *rows {
                if let Some(left) = &row.remaining {
                    if let Ok(count) = left.trim().replace(',', "").parse::<u64>() {
                        row.max = Some(row.max.map_or(count, |m| m.min(count)));
                        row.disabled |= count == 0 || (!allow_less_rem && count < quantity(cfg));
                    }
                    row.disabled |= left.contains("售完");
                }
            }
            if site==Platform::Hkticketing && r.kind==Area && r.control=="a" {
                let best = |row:&Row| {
                    let label=row.label.to_lowercase();
                    label.contains("best avail") || label.contains("最佳")
                };
                if rows.iter().any(|row| !best(row) && !row.disabled && !sold(&row.label))
                    || cfg["area_auto_select"]["area_keyword"].as_str().is_some_and(|k| !k.trim().is_empty()) {
                    rows.retain(|row| !best(row));
                    if rows.is_empty(){return Ok(Outcome::Deferred);}
                }
            }
            if self.done.contains(&idx) {
                if r.kind == Area {
                    area_ready = true
                }
                continue;
            }
            let mut value = String::new();
            let mut op = "click";
            let options: Vec<Row>;
            let row = match r.kind {
                KhamArea => {
                    if let Some(message) = self
                        .kham_area
                        .advance(tab, url, page.epoch, rows, cfg)
                        .await?
                    {
                        self.notice(site, message);
                    }
                    return Ok(Outcome::Deferred);
                }
                HktConfirm => {
                    let (done, message) =
                        super::hkticketing::advance_confirm_order(tab, url, page.epoch).await?;
                    if done {
                        self.submitted = true;
                    }
                    if let Some(message) = message {
                        self.notice(site, message);
                    }
                    return Ok(Outcome::Continue);
                }
                MelonSeat => {
                    if let Some(message) = self
                        .melon_seat
                        .advance_seat(tab, url, page.epoch, cfg)
                        .await?
                    {
                        self.notice(site, message);
                    }
                    return Ok(Outcome::Deferred);
                }
                MelonDelivery => {
                    if let Some(message) = self
                        .melon_seat
                        .advance_delivery(tab, url, page.epoch, cfg)
                        .await?
                    {
                        self.notice(site, message);
                    }
                    return Ok(Outcome::Deferred);
                }
                ComingSoon => {
                    let status = rows[0].label.as_str();
                    match status {
                        "countdown" => {
                            self.notice(site, "偵測到開賣倒數，等待頁面自動更新，不重新整理。");
                            return Ok(Outcome::Deferred);
                        }
                        "not_eligible" => {
                            self.notice(site, "此活動需先填寫必填資料，請於頁面點擊「立即填寫」。");
                            return Ok(Outcome::Deferred);
                        }
                        mode => {
                            let need_date_enabled = !matches!(
                                r.detail,
                                "cs:kktix-new"
                                    | "cs:kktix-event"
                                    | "cs:fansigo-show"
                                    | "cs:fami-activity"
                                    | "cs:click-empty"
                            );
                            if need_date_enabled && cfg["date_auto_select"]["enable"] == false {
                                return Ok(Outcome::Deferred);
                            }
                            self.try_coming_soon_reload(site, url, tab, cfg, mode)
                                .await?;
                            return Ok(Outcome::Deferred);
                        }
                    }
                }
                Date | Area | Time => {
                    let setting = if r.kind == Area {
                        "area_auto_select"
                    } else {
                        "date_auto_select"
                    };
                    if cfg[setting]["enable"] == false {
                        return Ok(Outcome::Deferred);
                    }
                    options = rows[0]
                        .options
                        .iter()
                        .enumerate()
                        .filter(|(_, (id, _))| !matches!(id.as_str(), "-1" | "0"))
                        .map(|(i, (id, label))| Row {
                            i,
                            label: label.clone(),
                            value: id.clone(),
                            ..Default::default()
                        })
                        .collect();
                    let list = if rows[0].options.is_empty() {
                        rows.as_slice()
                    } else {
                        &options
                    };
                    let candidate = if let Some(i) = self.selected.get(&idx) {
                        list.iter().find(|row| row.i == *i)
                    } else {
                        choose(r.kind, list, cfg, r.kind != Time)
                    };
                    let Some(candidate) = candidate else {
                        if (r.kind == Date || (r.kind == Area && site == Platform::Ibon))
                            && list.iter().all(|r| r.disabled || sold(&r.label))
                        {
                            if site == Platform::Fansigo {
                                continue;
                            }
                            let mode = if site == Platform::Ticketplus {
                                "ticketplus_refresh"
                            } else if site == Platform::Famiticket {
                                "fami_home_or_reload"
                            } else {
                                "reload"
                            };
                            self.try_coming_soon_reload(site, url, tab, cfg, mode)
                                .await?;
                        }
                        return Ok(Outcome::Deferred);
                    };
                    if r.detail=="panel" {
                        let stable = super::ticketplus::stable_panel_label(&candidate.label);
                        if candidate.disabled || self.selected_labels.get(&idx).is_some_and(|name| name!=&stable) {
                            return Ok(Outcome::Deferred);
                        }
                        let pending=self.selected.insert(idx,candidate.i).is_some();
                        self.selected_labels.entry(idx).or_insert(stable);
                        if candidate.checked {
                            area_ready=true;
                            active_panel=Some(candidate.i);
                            continue;
                        }
                        if pending {
                            self.notice(site,"等待指定票區展開，尚未填寫張數。");
                            return Ok(Outcome::Deferred);
                        }
                        candidate
                    } else if !rows[0].options.is_empty() {
                        self.selected.insert(idx, candidate.i);
                        value = candidate.value.clone();
                        if rows[0].value == value {
                            self.done.insert(idx);
                            area_ready |= r.kind == Area;
                            continue;
                        }
                        op = "set";
                        &rows[0]
                    } else if candidate.checked {
                        self.done.insert(idx);
                        area_ready |= r.kind == Area;
                        continue;
                    } else {
                        candidate
                    }
                }
                Quantity => {
                    let target = quantity(cfg);
                    if target == 0 || number_ready || cfg["area_auto_select"]["enable"] == false {
                        return Ok(Outcome::Deferred);
                    }
                    let melon=site==Platform::Melon;
                    let allow_less = melon || (site!=Platform::Famiticket && cfg["tixcraft"]["allow_less_tickets"] == true);
                    quantity_options(rows,target,site,allow_less);
                    let chosen = if let Some(index) = self.selected.get(&idx) {
                        rows.iter().find(|row| row.i == *index)
                    } else {
                        choose(
                            Quantity,
                            rows,
                            cfg,
                            !area_ready && !melon && r.detail!="rwd-fixed" && (rows.len() > 1 || !r.control.is_empty()),
                        )
                    };
                    let Some(row) = chosen else {
                        return Ok(Outcome::Deferred);
                    };
                    if !r.control.is_empty() || r.detail.starts_with("rwd") {
                        // 票種重新排序時不沿用舊索引。
                        let source = if r.detail == "panel-quantity" {
                            std::borrow::Cow::Owned(super::ticketplus::stable_panel_label(&row.label))
                        } else {
                            std::borrow::Cow::Borrowed(row.label.as_str())
                        };
                        let stable = source
                            .chars()
                            .filter(|c| !c.is_ascii_digit() && !c.is_whitespace())
                            .collect::<String>();
                        if self.selected_labels.get(&idx).is_some_and(|s| s != &stable) {
                            return Ok(Outcome::Deferred);
                        }
                        self.selected_labels.entry(idx).or_insert(stable);
                    }
                    if row.disabled
                        || rows.iter().any(|other| {
                            other.i != row.i && other.value.parse::<u64>().is_ok_and(|v| v > 0)
                        })
                    {
                        self.notice(site, "票種已變動或有其他票種的數量，請手動確認。");
                        return Ok(Outcome::Deferred);
                    }
                    self.selected.insert(idx, row.i);
                    let mut count = target.min(row.max.unwrap_or(target));
                    if count == 0
                        || (count != target && !allow_less)
                    {
                        return Ok(Outcome::Deferred);
                    }
                    let mut desired=count.to_string();
                    if !row.options.is_empty() {
                        let Some((best,id)) = row.options.iter()
                            .filter_map(|(id,text)| Some((option_count(id,text,melon)?,id)))
                            .filter(|(n,_)| *n>0 && *n<=target)
                            .max_by_key(|(n,_)| *n) else {
                            return Ok(Outcome::Deferred);
                        };
                        if best < target && !allow_less {
                            return Ok(Outcome::Deferred);
                        }
                        count = best;
                        desired=id.clone();
                        if melon && count<target {
                            self.notice(site,"Melon 指定張數不足，依可用上限選擇較少張數。");
                        }
                    }
                    if row.value == desired || (row.options.is_empty() && row.value.parse::<u64>().ok()==Some(count)) {
                        number_ready = true;
                        if !self.notified {
                            self.notified = true;
                            crate::cdp_common::send_discord_notification(
                                cfg,
                                "ticket",
                                &format!("{site:?}"),
                            );
                            crate::cdp_common::send_telegram_notification(
                                cfg,
                                "ticket",
                                &format!("{site:?}"),
                            );
                        }
                        continue;
                    }
                    if !r.plus.is_empty() {
                        let Ok(current) = row.value.parse::<u64>() else {
                            return Ok(Outcome::Deferred);
                        };
                        op = if current < count { "plus" } else { "minus" };
                    } else {
                        value = desired;
                        op = "set";
                    }
                    row
                }
                Delivery => {
                    if rows[0].value == "1" {
                        continue;
                    }
                    if !rows[0].options.iter().any(|(v, _)| v == "1") {
                        return Ok(Outcome::Deferred);
                    }
                    value = "1".into();
                    op = "set";
                    &rows[0]
                }
                SeatMode => {
                    let Some(row) = super::kktix::seat_radio(rows) else {
                        if super::kktix::has_manual_seat(rows) {
                            self.notice(site, "目前只有自行選位，請手動確認。");
                            return Ok(Outcome::Deferred);
                        }
                        continue;
                    };
                    if row.checked {
                        continue;
                    }
                    if row.disabled {
                        return Ok(Outcome::Deferred);
                    }
                    row
                }
                Agree => {
                    let Some(row) = rows.iter().find(|row| !row.checked &&
                        (r.detail!="terms" || super::ticketplus::terms_label(&row.label))) else {
                        continue;
                    };
                    if row.disabled {
                        return Ok(Outcome::Deferred);
                    }
                    row
                }
                Field => {
                    if !rows[0].value.trim().is_empty() {
                        continue;
                    }
                    let Some(text) = cfg
                        .pointer(r.field)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    value = text.to_owned();
                    op = "fill";
                    &rows[0]
                }
                Next if site == Platform::Kktix => {
                    // KKTIX 有獨立的下一步開關，與圖片驗證碼設定無關。
                    if !number_ready {
                        return Ok(Outcome::Deferred);
                    }
                    let Some(row) = super::kktix::next_button(rows) else {
                        self.notice(site, "等待可用的下一步或電腦選位按鈕。");
                        return Ok(Outcome::Deferred);
                    };
                    row
                }
                Click | Remove | Next => {
                    // 一般票數頁的下一步獨立於 OCR。出現過驗證欄位才套用驗證後的自動送出選項。
                    if r.kind == Next
                        && (!number_ready || (self.saw_verification && cfg["ocr_captcha"]["force_submit"] != true))
                    {
                        return Ok(Outcome::Deferred);
                    }
                    let Some(row) = rows.iter().find(|row| {
                        !row.disabled
                            && (r.kind != Click || !sold(&row.button))
                            && (r.labels.is_empty()
                                || r.labels.iter().any(|s| if r.kind==Next {next_label_matches(&row.button,s)} else {row.button.eq_ignore_ascii_case(s)}))
                    }) else {
                        if r.required {
                            return Ok(Outcome::Deferred);
                        }
                        continue;
                    };
                    if r.kind == Remove {
                        op = "remove"
                    }
                    row
                }
                _ => unreachable!(),
            };
            if paused() {
                return Ok(Outcome::Deferred);
            }
            if r.kind == Next && site == Platform::Kktix {
                if let Some((answer, had_error_before)) = kktix_captcha_submit.take() {
                    let clicked =
                        match act(tab, url, frame, page.epoch, r, row, (op, &value)).await {
                            Ok(ok) => ok,
                            Err(_) => {
                                self.notice(
                                    site,
                                    "操作未收到回應，請手動確認頁面，避免重複送出。",
                                );
                                return Ok(Outcome::Deferred);
                            }
                        };
                    if !clicked {
                        return Ok(Outcome::Deferred);
                    }
                    self.kktix_captcha.record_sent(answer, had_error_before);
                    util::create_debug_logger(Some(cfg))
                        .log("[Kktix] 已填答驗證問題並點擊下一步");
                    return Ok(Outcome::Continue);
                }
            }
            if self.attempts.len() >= 128 && r.kind != Remove {
                self.notice(site, "頁面持續變動，請手動確認。");
                return Ok(Outcome::Deferred);
            }
            let count = self
                .attempts
                .entry((idx, row.i, row.value.clone()))
                .or_default();
            if r.kind != Remove && *count >= (if r.plus.is_empty() { 2 } else { 1 }) {
                self.notice(site, "無法確認操作結果，已停止重試，請手動確認。");
                return Ok(Outcome::Deferred);
            }
            *count = count.saturating_add(1);
            // 導覽與送出可能在收到 CDP 回應前完成，先鎖定，避免逾時後重送。
            if r.kind == Next {
                self.submitted = true
            }
            if matches!(r.kind, Click | Date | Area | Time | Field)
                && op != "set"
                && r.detail != "panel"
                && r.detail != "price"
                && r.control != "input[type=radio]"
            {
                self.done.insert(idx);
            }
            let result = match act(tab, url, frame, page.epoch, r, row, (op, &value)).await {
                Ok(result) => result,
                Err(_) => {
                    self.submitted = true;
                    self.notice(site, "操作未收到回應，請手動確認頁面，避免重複送出。");
                    return Ok(Outcome::Deferred);
                }
            };
            if !result {
                self.done.remove(&idx);
                if r.detail=="panel" {
                    self.selected.remove(&idx);
                    self.selected_labels.remove(&idx);
                }
                self.submitted = false;
                return Ok(Outcome::Deferred);
            }
            if !r.plus.is_empty() {
                self.settle_until = Some(Instant::now() + Duration::from_millis(150))
            }
            util::create_debug_logger(Some(cfg)).log(&format!("[{site:?}] 已執行 {:?}", r.kind));
            return Ok(Outcome::Continue);
        }
        Ok(Outcome::Continue)
    }
}

async fn act(
    tab: &CdpTab,
    url: &Url,
    frame: bool,
    epoch: f64,
    r: &Rule,
    row: &Row,
    action: (&str, &str),
) -> Result<bool> {
    let (op, value) = action;
    let lookup = format!(
        r#"
        {ctx}
        if(Math.trunc(performance.timeOrigin)!=={epoch})return false;
        const r=doc.querySelectorAll({selector})[{index}], e={child}?r?.querySelector({child}):r;
        const kktixForm={kktix};
        {ROW_LABEL}
        if(!e||blocked(e)||blocked(r)||rowLabel(r,e,{detail})!=={label})return false;
        if({detail}==='non-realname' && doc.body.innerText.includes('實名制'))return false;
    "#,
        ctx = context(url, frame),
        selector = json!(r.row),
        child = json!(r.control),
        detail = json!(r.detail),
        kktix = kktix_form(url),
        index = row.i,
        label = json!(row.label)
    );
    let lookup = if r.kind == Next {
        // 讀取張數到點擊之間，網站可能才顯示驗證視窗或停用下一步。
        format!("{lookup}{VALIDATION}if(validation()||!visible(e))return false;")
    } else if r.kind == SeatMode {
        // 單選欄位的文字在關聯的 label，重繪後須重新確認選項。
        format!(
            "{lookup}{RADIO_LABEL}if(radioLabel(e)!=={})return false;",
            json!(row.button)
        )
    } else {
        lookup
    };
    let action=match op{
        "remove"=>"if(r.querySelector('#buyTicketBtn,.buyTicketBox'))return false;r.remove();return !r.isConnected;".to_string(),
        "plus"|"minus"=>format!(r#"const b=r.querySelector({});if(!b||b.closest(':disabled,[aria-disabled=true],.disabled'))return false;
            if(String(e.value??e.innerText).trim()!=={})return false;b.click();return true;"#,json!(if op=="plus"{r.plus}else{r.minus}),json!(row.value)),
        "set"|"fill"=>format!(r#"{CONST_NATIVE_INPUT_SETTER_JS}
            const value={};if(e.tagName==='SELECT'){{
                if(!Array.from(e.options).some(o=>o.value===value&&!o.disabled))return false;
                e.value=value;for(const name of ['input','change'])e.dispatchEvent(new Event(name,{{bubbles:true}}));
                return e.value===value;
            }}
            if(e.tagName!=='INPUT'||e.readOnly||e.type==='password')return false;
            if({}&&e.value)return true;
            const ok=setNativeInputValue(e,value);
            if(ok && {}) {{
                e.dispatchEvent(new Event('blur',{{bubbles:true}}));
                if(window.angular){{try{{const s=window.angular.element(e).scope();if(s)s.$apply();}}catch(_){{}}}}
            }}
            return ok;"#,json!(value),op=="fill",op=="fill"),
        _=>r#"if(e.checked)return true;
            if(e.matches('a[href]')&&!/^(https:|javascript:)/.test(e.href))return false;
            if(e.matches('[type=submit],button,a')&&/付款|支付|pay now|complete payment|결제하기/i.test(e.innerText||e.value||''))return false;
            e.click();return true;"#.to_string()
    };
    let script = format!("(() => {{{lookup}{action}}})()");
    Ok(tab
        .evaluate_with_timeout(&script, Duration::from_secs(2))
        .await?
        .as_bool()
        .unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::get_default_config;

    #[test]
    fn priority_capacity_keywords_and_fallback() {
        let mut cfg = get_default_config();
        cfg["area_auto_select"] = json!({"enable":true,"mode":"from bottom to top","area_keyword":"\"first red\",\"blue\""});
        cfg["keyword_exclude"] = json!("\"limited\"");
        cfg["ticket_number"] = json!(2);
        let rows = [
            "blue",
            "限量 first red",
            "blue second",
            "first red limited",
            "first red 剩餘 1",
            "first red 已售完",
            "",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, label)| Row {
            i,
            label: label.into(),
            ..Default::default()
        })
        .collect::<Vec<_>>();
        assert_eq!(choose(Area, &rows, &cfg, true).unwrap().i, 1);
        cfg["area_auto_select"]["area_keyword"] = json!("blue");
        assert_eq!(choose(Area, &rows, &cfg, true).unwrap().i, 2);
        cfg["area_auto_select"]["area_keyword"] = json!("other");
        assert!(choose(Area, &rows, &cfg, true).is_none());
        cfg["area_auto_fallback"] = json!(true);
        assert_eq!(choose(Area, &rows, &cfg, true).unwrap().i, 2);
    }

    #[test]
    fn safe_return_destination() {
        let url = Url::parse("https://www.famiticket.com.tw/Home/").unwrap();
        for home in [
            "https://other.invalid/Home/Activity/Info/test",
            "https://www.famiticket.com.tw/Payment/test",
            "https://www.famiticket.com.tw/Home/User/SignIn",
        ] {
            assert_eq!(
                return_to_event(Platform::Famiticket, &url, &json!({"homepage":home})),
                None
            );
        }
        let home = "https://www.famiticket.com.tw/Home/Activity/Info/demo";
        assert_eq!(
            return_to_event(Platform::Famiticket, &url, &json!({"homepage":home})),
            Some(home)
        );
    }
    #[test]
    fn checkout_is_not_an_order_action() {
        let cfg = get_default_config();
        for address in [
            "https://kktix.com/events/a/registrations/user-1",
            "https://ticketplus.com.tw/confirm/mock/order",
            "https://tkglobal.melon.com/reservation/popup/stepFinish.htm",
        ] {
            let url = Url::parse(address).unwrap();
            assert!(matches!(
                plan(platform_for(address).unwrap(), &url, &cfg),
                Plan::Checkout
            ))
        }
        for address in [
            "https://ticketplus.com.tw/order/1/2?back=/confirm/a/b",
            "https://kktix.com/events/k-id/registrations/new",
            "https://hkt.hkticketing.com/hant/#/waitingRoom",
        ] {
            let url = Url::parse(address).unwrap();
            assert!(!matches!(
                plan(platform_for(address).unwrap(), &url, &cfg),
                Plan::Checkout
            ))
        }
    }
}
