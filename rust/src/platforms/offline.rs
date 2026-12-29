//! Isolated browser tests. Fetch serves every request locally; a closed loopback
//! proxy also prevents any unhandled browser request from reaching a real site.
use super::native::{Native, Outcome};
use crate::cdp_common::{CdpBrowser, CdpTab};
use crate::platforms::router::platform_for;
use crate::settings::get_default_config;
use anyhow::ensure;
use anyhow::{Context, Result};
use base64::Engine as _;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::{task::JoinHandle, time::timeout};

async fn mock_page(tab: &CdpTab) -> Result<JoinHandle<()>> {
    let mut events = tab.subscribe_events();
    tab.send(
        "Fetch.enable",
        json!({"patterns":[{"urlPattern":"*"}]}),
        Duration::from_secs(2),
    )
    .await?;
    let tab = tab.clone();
    let body = base64::engine::general_purpose::STANDARD.encode(
        r#"<!doctype html><html><body>
            <div id="fixture">offline</div>
        </body></html>"#,
    );
    Ok(tokio::spawn(async move {
        while let Ok(event) = events.recv().await {
            if event.method != "Fetch.requestPaused" {
                continue;
            }
            let _ = tab.send("Fetch.fulfillRequest", json!({
                "requestId":event.params["requestId"], "responseCode":200,
                "responseHeaders":[{"name":"Content-Type","value":"text/html"}], "body":body,
            }),Duration::from_secs(2)).await;
        }
    }))
}

async fn visit(tab: &CdpTab, url: &str) -> Result<()> {
    tab.navigate(url).await?;
    timeout(Duration::from_secs(4), async {
        loop {
            if tab
                .evaluate("document.getElementById('fixture') && location.href")
                .await
                .ok()
                .as_ref()
                == Some(&json!(url))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("fixture page did not load")
}

async fn fixture(tab: &CdpTab, url: &str, html: &str) -> Result<()> {
    visit(tab, url).await?;
    tab.evaluate(&format!(
        "(() => {{ document.body.innerHTML={}; }})()",
        json!(html)
    ))
    .await?;
    Ok(())
}

async fn check(
    tab: &CdpTab,
    native: &mut Native,
    cfg: &Value,
    url: &str,
    html: &str,
    expected: &str,
) -> Result<()> {
    fixture(tab, url, html).await?;
    let site = platform_for(url).context("unknown site")?;
    // 一般張數頁沒有驗證欄位，關閉 OCR 自動送出仍應前進，且只能點一次。
    if html.contains("data-step") {
        let mut disabled = cfg.clone();
        disabled["ocr_captcha"]["force_submit"] = json!(false);
        tab.evaluate("(() => {document.querySelector('[data-step]').addEventListener('click',()=>document.body.dataset.clicks=Number(document.body.dataset.clicks||0)+1)})()").await?;
        for _ in 0..12 {
            native.tick(site, url, tab, &disabled).await;
            tokio::time::sleep(Duration::from_millis(55)).await;
        }
        ensure!(tab.evaluate("document.body.dataset.clicks==='1'").await? == true, "{site:?} 一般張數頁未正確前進");
        eprintln!("PASS {site:?} 非驗證頁的下一步");
    }
    let test = format!("(() => Boolean({expected}))()");
    for _ in 0..14 {
        native.tick(site, url, tab, cfg).await;
        if tab.evaluate(&test).await? == true {
            for _ in 0..3 {
                native.tick(site, url, tab, cfg).await;
            }
            ensure!(tab.evaluate(&test).await? == true, "{site:?} 重複操作");
            eprintln!("PASS {site:?} {}", url.split('?').next().unwrap_or(""));
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(55)).await;
    }
    anyhow::bail!("{site:?} 未達預期頁面狀態")
}

async fn check_kktix_validation(tab: &CdpTab, cfg: &Value) -> Result<()> {
    let mut engine = Native::default();
    let url = "https://kktix.com/events/mock-dynamic/registrations/new";
    let site = platform_for(url).unwrap();
    // 模擬填完張數後才出現標章、按鈕晚一輪開放的頁面。所有框架都使用本機空白內容。
    const PAGE: &str = r#"
        <div class="ticket-item">Blue<input id=q type=number value=0></div>
        <div class="captcha"></div>
        <div class="register-new-next-button-area">
            <button class="vip-button" style="opacity:0;width:1px;height:1px" onclick="document.body.id='wrong'"></button>
            <button id=next disabled onclick="this.dataset.clicks=Number(this.dataset.clicks||0)+1">下一步</button>
        </div>"#;
    const BADGE: &str = r#"<div class="grecaptcha-badge"><iframe src="/recaptcha/enterprise/anchor?size=invisible" srcdoc="badge"></iframe></div>"#;
    fixture(tab, url, PAGE).await?;
    engine.tick(site, url, tab, cfg).await;
    ensure!(tab.evaluate("q.value==='2'").await? == true);
    tab.evaluate(&format!(
        "(() => {{document.body.insertAdjacentHTML('beforeend',{})}})()",
        json!(BADGE)
    ))
    .await?;
    engine.tick(site, url, tab, cfg).await;
    ensure!(
        tab.evaluate("!next.dataset.clicks && !document.body.id")
            .await?
            == true
    );
    tab.evaluate("(() => {next.disabled=false;next.className='btn-disabled-alt'})()")
        .await?;
    engine.tick(site, url, tab, cfg).await;
    ensure!(
        tab.evaluate("!next.dataset.clicks && !document.body.id")
            .await?
            == true
    );
    tab.evaluate("(() => {next.className=''})()").await?;
    for _ in 0..4 {
        engine.tick(site, url, tab, cfg).await;
    }
    ensure!(
        tab.evaluate("next.dataset.clicks==='1' && !document.body.id")
            .await?
            == true,
        "只有背景標章時，下一步開放後應點一次"
    );

    for (name, control) in [
        (
            "standalone",
            r#"<iframe src="/recaptcha/enterprise/anchor?size=invisible" srcdoc="other"></iframe>"#,
        ),
        (
            "dialog",
            r#"<iframe src="/recaptcha/enterprise/bframe" srcdoc="dialog"></iframe>"#,
        ),
        (
            "checkbox",
            r#"<iframe src="/recaptcha/api2/anchor?size=normal" srcdoc="checkbox"></iframe>"#,
        ),
        ("code", r#"<input autocomplete="one-time-code">"#),
    ] {
        let url = format!("https://kktix.com/events/mock-{name}/registrations/new");
        fixture(tab, &url, PAGE).await?;
        engine.tick(site, &url, tab, cfg).await;
        tab.evaluate(&format!(
            "(() => {{next.disabled=false;document.body.insertAdjacentHTML('beforeend',{})}})()",
            json!(format!("{BADGE}<div id='prompt'>{control}</div>"))
        ))
        .await?;
        for _ in 0..3 {
            engine.tick(site, &url, tab, cfg).await;
        }
        ensure!(
            tab.evaluate("q.value==='2' && !next.dataset.clicks && !document.body.id")
                .await?
                == true,
            "{name} 驗證尚未完成"
        );
        // 模擬網站在使用者完成驗證後自行收起提示。
        tab.evaluate("(() => {document.getElementById('prompt').remove()})()")
            .await?;
        for _ in 0..3 {
            engine.tick(site, &url, tab, cfg).await;
        }
        ensure!(
            tab.evaluate("next.dataset.clicks==='1' && !document.body.id")
                .await?
                == true,
            "{name} 驗證完成後未繼續"
        );
    }
    let url = "https://kktix.com/events/mock-vip-only/registrations/new";
    fixture(tab, url, PAGE).await?;
    tab.evaluate("(() => {next.remove()})()").await?;
    for _ in 0..3 {
        engine.tick(site, url, tab, cfg).await;
    }
    ensure!(
        tab.evaluate("q.value==='2' && !document.body.id").await? == true,
        "不可誤點透明 VIP 按鈕"
    );
    eprintln!("PASS KKTIX 背景標章、驗證視窗、驗證欄位及完成後繼續");
    Ok(())
}

async fn check_kktix(tab: &CdpTab, defaults: &Value) -> Result<()> {
    let mut cfg = defaults.clone();
    cfg["ocr_captcha"]["force_submit"] = json!(false);
    check_kktix_validation(tab, &cfg).await?;
    let mut engine = Native::default();
    let url = "https://kktix.com/events/mock-no-terms/registrations/new";
    let site = platform_for(url).unwrap();
    const FORM: &str = r#"
        <div class="ticket-item">Blue<input id="quantity" class="number-step-input-core" value="0"></div>
        <div class="register-new-next-button-area">
          <button onclick="document.body.id='wrong'">自行選位</button>
          <button onclick="this.dataset.clicks=Number(this.dataset.clicks||0)+1" id="computer">電腦選位</button>
        </div>"#;
    check(
        tab,
        &mut engine,
        &cfg,
        url,
        FORM,
        "quantity.value==='2' && computer.dataset.clicks==='1' && !document.body.id",
    )
    .await?;

    let url = "https://kktix.com/events/mock-delayed/registrations/new";
    let delayed = FORM.replace("id=\"computer\"", "id=\"computer\" disabled");
    fixture(tab, url, &delayed).await?;
    for _ in 0..4 {
        engine.tick(site, url, tab, &cfg).await;
    }
    ensure!(
        tab.evaluate("!document.body.id && !computer.dataset.clicks")
            .await?
            == true
    );
    tab.evaluate("(() => {computer.disabled=false})()").await?;
    for _ in 0..4 {
        engine.tick(site, url, tab, &cfg).await;
    }
    ensure!(
        tab.evaluate("!document.body.id && computer.dataset.clicks==='1'")
            .await?
            == true
    );

    let url = "https://kktix.com/events/mock-radio/registrations/new";
    check(
        tab,
        &mut engine,
        &cfg,
        url,
        r#"
        <div class="ticket-item">Blue<input id=q type="number" value="0"></div>
        <label><input type=radio name=mode checked>自行選位</label>
        <input type=radio name=mode id=assign><label for=assign>電腦配位</label>
        <div class="register-new-next-button-area">
            <button onclick="document.body.id=assign.checked?'ok':'wrong'">下一步</button>
        </div>"#,
        "q.value==='2' && document.body.id==='ok'",
    )
    .await?;
    let url = "https://kktix.com/events/mock-pending/registrations/new";
    fixture(
        tab,
        url,
        r#"
        <div class="ticket-item">Blue<input id=q type="number" value="0"></div>
        <input type="checkbox" id="person_agree_terms" disabled>
        <div class="register-new-next-button-area">
          <button onclick="document.body.id='wrong'">下一步</button>
        </div>"#,
    )
    .await?;
    for _ in 0..5 {
        engine.tick(site, url, tab, &cfg).await;
    }
    ensure!(
        tab.evaluate("!document.body.id && !person_agree_terms.checked")
            .await?
            == true
    );

    let url = "https://kktix.com/events/mock-standard/registrations/new";
    check(tab,&mut engine,&cfg,url,r#"
        <div class="ticket-item">Blue<input id=q type="number" value="0"></div>
        <label><input type="checkbox" id="person_agree_terms">同意條款</label>
        <div class="register-new-next-button-area">
            <button onclick="document.body.id='wrong'">返回</button>
            <button id=next onclick="if(person_agree_terms.checked)this.dataset.clicks=Number(this.dataset.clicks||0)+1">下一步</button>
        </div>"#, "next.dataset.clicks==='1' && !document.body.id").await?;

    // KKTIX 使用片段導覽。讓同一份文件從填表切換至選位。
    let booking = format!("{url}#/booking");
    tab.evaluate("(() => {location.hash='/booking'})()").await?;
    const SEAT: &str = r#"
        <div id="infoModal" class="modal in"><div class="modal-footer"><button onclick="document.getElementById('infoModal').remove()">知道了</button></div></div>
        <div class="btn-group-for-seat" id="group">
            <button class="dropdown-toggle" onclick="if(!document.getElementById('infoModal'))this.parentElement.classList.toggle('open')">確認座位</button>
            <a id="confirm" ng-click="done()" onclick="this.dataset.clicks=Number(this.dataset.clicks||0)+1">確認</a>
        </div>
        <a ng-click="done()" onclick="document.body.id='wrong'">其他</a>"#;
    tab.evaluate(&format!(
        "(() => {{document.body.innerHTML={}}})()",
        json!(SEAT)
    ))
    .await?;
    for _ in 0..7 {
        engine.tick(site, &booking, tab, &cfg).await;
    }
    ensure!(tab.evaluate("!document.body.id && group.classList.contains('open') && document.querySelector('#confirm').dataset.clicks==='1'").await?==true,
        "選位提醒、展開選單或確認座位失敗");

    cfg["kktix"]["auto_press_next_step_button"] = json!(false);
    cfg["ocr_captcha"]["force_submit"] = json!(true);
    let url = "https://kktix.com/events/mock-disabled/registrations/new";
    fixture(tab, url, FORM).await?;
    for _ in 0..5 {
        engine.tick(site, url, tab, &cfg).await;
    }
    ensure!(
        tab.evaluate("quantity.value==='2' && !computer.dataset.clicks && !document.body.id")
            .await?
            == true
    );
    eprintln!("PASS KKTIX 條款、電腦選位、延遲按鈕、同頁切換、獨立開關與防重送");
    Ok(())
}

async fn check_kham_area(tab: &CdpTab, defaults: &Value) -> Result<()> {
    let mut cfg = defaults.clone();
    cfg["area_auto_select"]["mode"] = json!("from top to bottom");
    let mut engine = Native::default();
    let url = "https://kham.com.tw/application/UTK02/UTK0201_000.aspx";
    let site = platform_for(url).unwrap();
    // 寬宏先預選自行選位，最後一欄是空位，票價含千分位。
    const CHOICE: &str = r#"<div id=choice>
        <button id=BUY_TYPE_1 class=red onclick="window.buyC=1">自行選位</button>
        <button id=BUY_TYPE_2 onclick="window.buyC=2;this.dataset.clicks=Number(this.dataset.clicks||0)+1">電腦配位</button>
    </div>"#;
    const TABLE: &str = r#"<div id=AREA_DIV style="height:90px;overflow:auto"><table id=salesTable class="status f1">
        <tr><td>顏色</td><td>票區</td><td>票價</td><td>空位</td></tr>
        <tr class="status_tr Soldout" onclick="document.body.id='wrong'"><td></td><td>Blue</td><td>6,980</td><td>已售完</td></tr>
        <tr class=status_tr onclick="document.body.id='wrong'"><td></td><td>Blue</td><td>5,980</td><td>0</td></tr>
        <tr class=status_tr onclick="document.body.id='short'"><td></td><td>Blue</td><td>5,980</td><td>1</td></tr>
        <tr class=status_tr onclick="document.body.id='wrong'"><td></td><td>Red</td><td>5,980</td><td>68</td></tr>
        <tr class=status_tr id=target onclick="if(event.target.tagName==='TD' && (!document.getElementById('choice') || window.buyC===2))this.dataset.clicks=Number(this.dataset.clicks||0)+1;else document.body.id='wrong'"><td></td><td>Blue</td><td>5,980</td><td data-title="空位：">4</td></tr>
    </table></div>"#;
    let page = format!("{CHOICE}{TABLE}");
    fixture(tab, url, &page).await?;
    tab.evaluate("(() => {BUY_TYPE_1.click()})()").await?;
    for _ in 0..5 {
        engine.tick(site, url, tab, &cfg).await;
    }
    ensure!(tab.evaluate("window.buyC===2 && BUY_TYPE_2.dataset.clicks==='1' && target.dataset.clicks==='1' && !document.body.id").await? == true, "寬宏未先切換電腦配位並點擊餘票足夠的票區");

    let url = format!("{url}?mode=unchanged");
    fixture(tab, &url, &page.replace("window.buyC=2;", "")).await?;
    tab.evaluate("(() => {BUY_TYPE_1.click()})()").await?;
    for _ in 0..6 {
        engine.tick(site, &url, tab, &cfg).await;
    }
    ensure!(
        tab.evaluate(
            "Number(BUY_TYPE_2.dataset.clicks)<=2 && !target.dataset.clicks && !document.body.id"
        )
        .await?
            == true,
        "尚未確認電腦配位就點了票區"
    );

    check(
        tab,
        &mut engine,
        &cfg,
        &format!("{url}&plain=1"),
        TABLE,
        "target.dataset.clicks==='1' && !document.body.id",
    )
    .await?;
    cfg["area_auto_select"]["enable"] = json!(false);
    let url = format!("{url}&disabled=1");
    fixture(tab, &url, &page).await?;
    tab.evaluate("(() => {BUY_TYPE_1.click()})()").await?;
    for _ in 0..3 {
        engine.tick(site, &url, tab, &cfg).await;
    }
    ensure!(tab.evaluate("window.buyC===1 && !BUY_TYPE_2.dataset.clicks && !target.dataset.clicks && !document.body.id").await? == true);
    eprintln!("PASS KHAM 電腦配位、空位、票區關鍵字、切換失敗、無選位按鈕與停用自動選區");
    Ok(())
}

// 與原始 50 項跨站檢查使用相同的頁面、張數、等待次數與判斷式。
async fn check_parity(tab: &CdpTab, defaults: &Value) -> Result<()> {
    let cases: Vec<Value> = serde_json::from_str(include_str!("parity_cases.json"))?;
    ensure!(cases.len()==50);
    let mut cfg=defaults.clone();
    cfg["date_auto_select"]["date_keyword"]=json!("\"night\"");
    cfg["area_auto_select"]["mode"]=json!("from top to bottom");
    cfg["area_auto_fallback"]=json!(false);
    cfg["ocr_captcha"]["force_submit"]=json!(true);
    let mut failures=Vec::new();
    for case in &cases {
        let mut engine=Native::default();
        let url=case["url"].as_str().unwrap();
        let site=platform_for(url).unwrap();
        let tag=case["tag"].as_str().unwrap();
        cfg["area_auto_select"]["area_keyword"]=case["keyword"].clone();
        fixture(tab,url,case["html"].as_str().unwrap()).await?;
        if site==super::router::Platform::Tixcraft {
            let mut state=super::tixcraft::TixcraftState::default();
            let mut conf=cfg.clone();
            conf["ocr_captcha"]["enable"]=json!(false);
            conf["ocr_captcha"]["force_submit"]=json!(false);
            if url.contains("/ticket/area/") {
                super::tixcraft::nodriver_tixcraft_area_auto_select(tab,url,&conf,&mut state).await;
            } else {
                super::tixcraft::nodriver_tixcraft_ticket_main(tab,url,&conf,&mut state).await;
            }
        } else {
            for _ in 0..case["ticks"].as_u64().unwrap() {
                engine.tick(site,url,tab,&cfg).await;
                tokio::time::sleep(Duration::from_millis(65)).await;
            }
        }
        let expected=case["expect"].as_str().unwrap();
        let pass=tab.evaluate(&format!("(() => Boolean({expected}))()")).await? == true;
        eprintln!("PARITY {tag} {pass}");
        if !pass { failures.push(tag); }
    }
    ensure!(failures.is_empty(),"跨站情境失敗 {failures:?}");
    Ok(())
}

async fn check_extended_parity(tab: &CdpTab, defaults: &Value) -> Result<()> {
    let mut cfg = defaults.clone();
    cfg["date_auto_select"]["date_keyword"] = json!("\"night\"");
    cfg["area_auto_select"]["mode"] = json!("from top to bottom");
    cfg["area_auto_select"]["area_keyword"] = json!("\"Blue\"");
    cfg["area_auto_fallback"] = json!(false);
    cfg["ocr_captcha"]["force_submit"] = json!(false);
    cfg["tixcraft"]["pass_date_is_sold_out"] = json!(true);
    cfg["contact"]["phone"] = json!("0912345678");
    cfg["contact"]["real_name"] = json!("Test User");
    cfg["contact"]["email"] = json!("test@example.com");
    cfg["advanced"]["discount_code"] = json!("VIP2026");

    // 1. Ticketmaster SG Date selection
    let tm_date_url = "https://ticketmaster.sg/activity/game/mock_show";
    fixture(
        tab,
        tm_date_url,
        r#"<table id=gameList><tbody>
            <tr><td>day Sold out</td><td><a onclick="document.body.id='wrong'">See Tickets</a></td></tr>
            <tr><td>night 20:00</td><td><a onclick="document.body.dataset.go=Number(document.body.dataset.go||0)+1">Find tickets</a></td></tr>
        </tbody></table>"#,
    )
    .await?;
    let mut tm_state = super::tixcraft::TixcraftState::default();
    for _ in 0..3 {
        super::tixcraft::nodriver_tixcraft_main(tab, tm_date_url, &cfg, &mut tm_state).await;
    }
    ensure!(
        tab.evaluate("document.body.dataset.go==='1' && !document.body.id")
            .await?
            == true,
        "Ticketmaster SG 日期選取失敗"
    );

    // 2. Ticketmaster SG Area + same-page ticket quantity + #autoMode
    let tm_area_url = "https://ticketmaster.sg/ticket/area/mock_show/1";
    fixture(tab, tm_area_url, r#"<div id=mapSelectArea></div>"#).await?;
    tab.evaluate(
        r#"(() => {
            window.zone = {
                z_sold: { groupName: 'Blue', description: 'Sold', areaStatus: 'UNAVAILABLE', price: [{ ticketPrice: '188' }] },
                z_red:  { groupName: 'Red',  description: 'Cat 2', areaStatus: 'AVAILABLE', price: [{ ticketPrice: '168' }] },
                z_blue: { groupName: 'Blue', description: 'Cat 1', areaStatus: 'AVAILABLE', price: [{ ticketPrice: '288' }] }
            };
            window.areaTicket = (id, mode) => {
                document.body.dataset.zone = id + ':' + mode;
                document.body.insertAdjacentHTML('beforeend',
                    '<div id=ticketPriceList><select id=tmQty><option value="0">0</option><option value="2">2</option></select>' +
                    '<button id=autoMode onclick="document.body.dataset.go=Number(document.body.dataset.go||0)+1">Next</button></div>'
                );
            };
        })()"#,
    )
    .await?;
    for _ in 0..4 {
        super::tixcraft::nodriver_tixcraft_main(tab, tm_area_url, &cfg, &mut tm_state).await;
    }
    ensure!(
        tab.evaluate("document.body.dataset.zone==='z_blue:map' && tmQty.value==='2' && document.body.dataset.go==='1'")
            .await?
            == true,
        "Ticketmaster SG 選區與張數流程失敗"
    );

    // 3. UDN UTK0222_02 full 4-step quick buy (Date -> Session -> Area -> Lightbox Qty + Submit)
    let mut engine = Native::default();
    let udn_url = "https://tickets.udnfunlife.com/application/UTK02/UTK0222_02.aspx?PRODUCT_ID=99";
    let udn_site = platform_for(udn_url).unwrap();
    fixture(
        tab,
        udn_url,
        r#"<ul><li class=yd_datedBtn onclick="this.classList.add('active');document.body.dataset.step='d'">night</li></ul>
           <div class="sd-btn bg--gray" onclick="this.classList.add('active');document.body.dataset.step='s'">19:30</div>
           <table class=yd_ticketsTable>
             <tr class=main><td></td><td>Blue</td><td>全票</td><td>1000</td><td><a class=yd_btn--link style="cursor:default" onclick="document.body.id='wrong'">售完</a></td></tr>
             <tr class=main><td></td><td>Blue</td><td>全票</td><td>1200</td><td><a class=yd_btn--link onclick="document.getElementById('lb').classList.add('active')">立即購票</a></td></tr>
           </table>
           <div id=lb class=yd_lightbox style="display:none">
             <input id=QRY2 class=yd_counterNum perflimit=4 value=0>
             <button id=f_btn onclick="document.body.dataset.go=Number(document.body.dataset.go||0)+1">快速訂購</button>
           </div>
           <style>.yd_lightbox.active{display:block !important;}</style>"#,
    )
    .await?;
    for _ in 0..12 {
        engine.tick(udn_site, udn_url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    ensure!(
        tab.evaluate("QRY2.value==='2' && document.body.dataset.go==='1' && !document.body.id")
            .await?
            == true,
        "UDN UTK0222_02 完整快速購票流程失敗"
    );

    // 4. HKTicketing #/confirmOrder (delivery -> SVG checkbox -> popup 同意 -> 分配座位, never payment)
    let hkt_url = "https://hkt.hkticketing.com/hant/#/confirmOrder";
    let hkt_site = platform_for(hkt_url).unwrap();
    fixture(
        tab,
        hkt_url,
        r#"<div class=method-item id=qr onclick="this.classList.add('method-active')">二維碼取票 QR</div>
           <div class=agreements___1><span class="agreementIcon___1" id=ag onclick="this.className='agreementIconSelected___1';document.getElementById('pop').style.display='block'">agree</span></div>
           <div id=pop style="display:none"><button class="bui-btn-large bui-btn-primary" onclick="this.parentElement.style.display='none';document.body.dataset.pop='1'">同意</button></div>
           <div class=confirmBtn___1><button onclick="document.body.dataset.go=Number(document.body.dataset.go||0)+1">分配座位</button></div>
           <button onclick="document.body.id='wrong'">立即付款</button>"#,
    )
    .await?;
    for _ in 0..8 {
        engine.tick(hkt_site, hkt_url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    ensure!(
        tab.evaluate("qr.classList.contains('method-active') && document.body.dataset.pop==='1' && document.body.dataset.go==='1' && !document.body.id")
            .await?
            == true,
        "HKTicketing confirmOrder 流程失敗"
    );

    // 5. KKTIX member code auto-fill from discount_code
    let kktix_url = "https://kktix.com/events/mock-member/registrations/new";
    let kktix_site = platform_for(kktix_url).unwrap();
    fixture(
        tab,
        kktix_url,
        r#"<div class="ticket-item">Blue<input id=q type=number value=0></div>
           <div class=code-input><input class=member-code id=mc type=text value=""></div>
           <label><input type=checkbox id=person_agree_terms>同意</label>
           <div class="register-new-next-button-area"><button id=next onclick="if(mc.value==='VIP2026'&&person_agree_terms.checked)this.dataset.clicks=Number(this.dataset.clicks||0)+1">電腦選位</button></div>"#,
    )
    .await?;
    for _ in 0..8 {
        engine.tick(kktix_site, kktix_url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    ensure!(
        tab.evaluate("q.value==='2' && mc.value==='VIP2026' && next.dataset.clicks==='1'")
            .await?
            == true,
        "KKTIX 會員代碼自動填寫失敗"
    );

    // 6. FunOne /purchase_fill_form/ contact fields + custom checkbox
    let funone_url = "https://tickets.funone.io/purchase_fill_form/demo";
    let funone_site = platform_for(funone_url).unwrap();
    fixture(
        tab,
        funone_url,
        r#"<form>
             <input id=ftel type=tel autocomplete=tel>
             <input id=fname autocomplete=name>
             <input id=fmail type=email autocomplete=email>
             <div class=checkbox_block><div id=fcb class=checkbox onclick="this.classList.add('checked')">同意購票條款</div></div>
           </form>"#,
    )
    .await?;
    for _ in 0..8 {
        engine.tick(funone_site, funone_url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    ensure!(
        tab.evaluate("ftel.value==='0912345678' && fname.value==='Test User' && fmail.value==='test@example.com' && fcb.classList.contains('checked')")
            .await?
            == true,
        "FunOne 表單自動填寫與自訂條款失敗"
    );

    // 7. Melon #ez_canvas adjacent seat selection + #nextTicketSelection
    let melon_seat_url = "https://tkglobal.melon.com/reservation/popup/stepSeat.htm";
    let melon_site = platform_for(melon_seat_url).unwrap();
    fixture(
        tab,
        melon_seat_url,
        r#"<div id=ez_canvas style="width:200px;height:100px"></div>
           <button id=nextTicketSelection onclick="document.body.dataset.go=Number(document.body.dataset.go||0)+1">Next</button>"#,
    )
    .await?;
    tab.evaluate(
        r#"(() => {
            window.SELECTED_SEAT = {};
            window.data = { selectedSeatCount: 0, seatLimit: 4 };
            const mk = (id, rn, x, y) => ({
                id,
                attrs: { x, y },
                data: k => ({ sbt: 'SE0001', gd: '1', gn: 'VIP', rn, snm: id }[k] || ''),
                events: [{ name: 'click', f: function() { window.SELECTED_SEAT[id] = true; window.data.selectedSeatCount = Object.keys(window.SELECTED_SEAT).length; } }],
            });
            const items = [mk('s_solo', 'A', 10, 10), mk('s_adj1', 'B', 10, 40), mk('s_adj2', 'B', 24, 40)];
            window.ezCusPaper = { forEach: fn => items.forEach(fn) };
        })()"#,
    )
    .await?;
    for _ in 0..4 {
        engine.tick(melon_site, melon_seat_url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    ensure!(
        tab.evaluate("window.SELECTED_SEAT.s_adj1 && window.SELECTED_SEAT.s_adj2 && !window.SELECTED_SEAT.s_solo && document.body.dataset.go==='1'")
            .await?
            == true,
        "Melon 座位圖連座選位失敗"
    );

    // 8. Melon delivery form auto-fill without auto-pay
    let melon_delvy_url = "https://tkglobal.melon.com/reservation/popup/stepDelivery.htm";
    fixture(
        tab,
        melon_delvy_url,
        r#"<input id=tel value="">
           <input type=radio id=payMethodCode001>
           <select id=cardCode><option value="">Select</option><option value="FOREIGN_VISA">VISA</option></select>
           <input type=checkbox id=chkAgreeAll>
           <input type=checkbox name=chkAgree id=a1>
           <button onclick="document.body.id='wrong'">결제하기</button>"#,
    )
    .await?;
    for _ in 0..4 {
        engine.tick(melon_site, melon_delvy_url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    ensure!(
        tab.evaluate("tel.value==='0912345678' && payMethodCode001.checked && cardCode.value==='FOREIGN_VISA' && chkAgreeAll.checked && a1.checked && !document.body.id")
            .await?
            == true,
        "Melon 配送與條款填寫失敗或誤觸付款"
    );

    // 9. KHAM 更新票數 in-place refresh when sold out
    let mut kham_cfg = cfg.clone();
    kham_cfg["advanced"]["auto_reload_page_interval"] = json!(0.5);
    let kham_url = "https://kham.com.tw/application/UTK02/UTK0201_000.aspx?refresh=1";
    let kham_site = platform_for(kham_url).unwrap();
    fixture(
        tab,
        kham_url,
        r#"<button id=refreshArea onclick="refreshArea()">更新票數</button>
           <table id=salesTable>
             <tr class=status_tr id=r1 onclick="document.body.dataset.go=Number(document.body.dataset.go||0)+1"><td></td><td>Blue</td><td>2,000</td><td id=rem>0</td></tr>
           </table>"#,
    )
    .await?;
    tab.evaluate(
        r#"(() => {
            window.isClick = false;
            window.refreshArea = () => {
                document.body.dataset.refreshed = '1';
                document.getElementById('rem').textContent = '5';
            };
        })()"#,
    )
    .await?;
    for _ in 0..14 {
        engine.tick(kham_site, kham_url, tab, &kham_cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("document.body.dataset.refreshed==='1' && document.body.dataset.go==='1'")
            .await?
            == true,
        "KHAM 售完更新票數後未點擊恢復票區"
    );

    // 10. TicketPlus SeatArea panel header remaining-count decrement & hot-sale -> remaining transition
    for (suffix, header_html, update_js) in [
        (
            "remain",
            r#"Blue <small id=rem>剩餘 15</small> NT.3,500"#,
            r#"rem.innerText='剩餘 '+(15-n);"#,
        ),
        (
            "hotsale",
            r#"Blue <span id=badge>熱賣中</span> NT.3,500"#,
            r#"badge.innerText='剩餘 '+(21-n);"#,
        ),
    ] {
        let tp_url = format!("https://ticketplus.com.tw/order/mock/{suffix}");
        let tp_site = platform_for(&tp_url).unwrap();
        let tp_html = format!(
            r#"<div class=seats-area><div class=v-expansion-panel>
                <button class=v-expansion-panel-header onclick="this.parentElement.classList.add('v-expansion-panel--active');content.style.display='block'">{header_html}</button>
                <div id=content class=v-expansion-panel-content style=display:none>
                  <div class="row no-gutters">VIP票 NT. 3,500
                    <div class=count-button>
                      <button><i class=mdi-minus></i></button>
                      <div id=amount>0</div>
                      <button onclick="const n=Number(amount.innerText)+1;amount.innerText=n;{update_js}next.disabled=false;next.classList.remove('disabledBtn')"><i class=mdi-plus>+</i></button>
                    </div>
                  </div>
                </div>
              </div></div>
              <div class=order-footer><button id=next class="nextBtn disabledBtn" disabled onclick="document.body.dataset.go=Number(document.body.dataset.go||0)+1">下一步</button></div>"#
        );
        fixture(tab, &tp_url, &tp_html).await?;
        for _ in 0..16 {
            engine.tick(tp_site, &tp_url, tab, &cfg).await;
            tokio::time::sleep(Duration::from_millis(65)).await;
        }
        ensure!(
            tab.evaluate("amount.innerText==='2' && document.body.dataset.go==='1'")
                .await?
                == true,
            "TicketPlus SeatArea 剩餘張數更新後未完成張數與下一步 ({suffix})"
        );
    }

    eprintln!("PASS 延伸驗證：Ticketmaster SG、UDN 快速購票、HKTicketing confirmOrder、KKTIX 會員代碼、FunOne 表單、Melon 座位圖與配送、KHAM 更新票數、TicketPlus 票區餘票變動");
    Ok(())
}

async fn check_coming_soon(tab: &CdpTab, defaults: &Value) -> Result<()> {
    let mut cfg = defaults.clone();
    cfg["tixcraft"]["auto_reload_coming_soon_page"] = json!(true);
    cfg["advanced"]["auto_reload_page_interval"] = json!(0.25);
    cfg["date_auto_select"]["enable"] = json!(true);
    cfg["date_auto_select"]["date_keyword"] = json!("");
    let mut engine = Native::default();

    // Helper: stamp window.__cs_marker before ticks; a real tab.reload() clears it.
    let expect_reload = |reloaded: bool| reloaded;

    // 1. KKTIX /registrations/new coming soon (scheduled time / no input yet) -> reloads
    let url = "https://kktix.com/events/cs-soon/registrations/new";
    let site = platform_for(url).unwrap();
    fixture(
        tab,
        url,
        r#"<div class=ticket-unit><div class=ticket-quantity>2026/12/31 12:00 開賣</div></div>"#,
    )
    .await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        expect_reload(tab.evaluate("window.__cs_marker === undefined").await? == true),
        "KKTIX /registrations/new 尚未開賣頁面應自動重新整理"
    );

    // 1b. KKTIX /events/<slug> coming soon (no buy button or 尚未開賣 button) -> never clicks, reloads
    let url = "https://demo.kktix.cc/events/cs-event-soon";
    fixture(
        tab,
        url,
        r#"<div class=tickets><a class=btn-point onclick="document.body.id='wrong'">報名尚未開始</a></div>"#,
    )
    .await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === undefined && !document.body.id").await? == true,
        "KKTIX 活動頁 報名尚未開始 應自動重新整理且不可誤點"
    );

    // 2. KKTIX /registrations/new queue -> MUST NOT reload
    let url = "https://kktix.com/events/cs-queue/registrations/new";
    fixture(
        tab,
        url,
        r#"<main><h1>目前網站人流眾多</h1></main><div class=ticket-unit><div class=ticket-quantity>尚未開賣</div></div>"#,
    )
    .await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === 1").await? == true,
        "KKTIX 排隊頁不可自動重新整理"
    );

    // 3. ERA TICKET / KHAM Issue #188 disabled 尚未開賣 button -> never clicks, DOES reload
    let url = "https://ticket.com.tw/application/UTK02/UTK0201_.aspx?PRODUCT_ID=cs1";
    let site = platform_for(url).unwrap();
    fixture(
        tab,
        url,
        r#"<table class=eventTABLE><tbody><tr><td>2026/12/31</td><td><button disabled onclick="document.body.id='wrong'">尚未開賣</button></td></tr></tbody></table>"#,
    )
    .await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === undefined && !document.body.id").await? == true,
        "年代售票 尚未開賣停用按鈕應重新整理且不可誤點"
    );

    // 4. TicketPlus /activity/ coming soon -> clicks in-page 重新整理 button (not full reload)
    let url = "https://ticketplus.com.tw/activity/cs-soon";
    let site = platform_for(url).unwrap();
    fixture(
        tab,
        url,
        r#"<div id=buyTicket><div class=sesstion-item>night<button class=disabledBtn onclick="document.body.id='wrong'">尚未開賣</button></div><button id=ref onclick="document.body.dataset.ref=Number(document.body.dataset.ref||0)+1">重新整理</button></div>"#,
    )
    .await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("Number(document.body.dataset.ref) >= 1 && !document.body.id").await? == true,
        "TicketPlus 尚未開賣應優先點擊頁內重新整理"
    );

    // 4b. TicketPlus /activity/ Vue spinner still loading -> MUST NOT reload
    let url = "https://ticketplus.com.tw/activity/cs-loading";
    fixture(
        tab,
        url,
        r#"<div id=buyTicket><div class=v-progress-circular__info></div></div>"#,
    )
    .await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === 1").await? == true,
        "TicketPlus Vue 載入轉圈時不可重整"
    );

    // 5. FANSI GO /tickets/show/ countdown -> MUST NOT reload
    let url = "https://go.fansi.me/tickets/show/cs-countdown";
    let site = platform_for(url).unwrap();
    fixture(
        tab,
        url,
        r#"<div>選擇票券種類</div><div>開賣倒數 00:01:30</div><ul><li class=list-none><h3>VIP</h3><span>尚未開賣</span></li></ul>"#,
    )
    .await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === 1").await? == true,
        "FANSI GO 開賣倒數中不可重新整理"
    );

    // 6. FANSI GO /tickets/show/ coming soon without countdown -> DOES reload
    let url = "https://go.fansi.me/tickets/show/cs-soon";
    fixture(
        tab,
        url,
        r#"<div>選擇票券種類</div><ul><li class=list-none><h3>VIP</h3><span>尚未開賣</span></li></ul>"#,
    )
    .await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === undefined").await? == true,
        "FANSI GO 尚未開賣（無倒數）應自動重新整理"
    );

    // 7. FamiTicket /Home/Activity/Info/ disabled #buyWaiting -> reloads; queueModal.show -> MUST NOT reload
    let url = "https://www.famiticket.com.tw/Home/Activity/Info/cs-soon";
    let site = platform_for(url).unwrap();
    fixture(tab, url, r#"<button id=buyWaiting disabled>尚未開賣</button>"#).await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === undefined").await? == true,
        "FamiTicket 活動頁尚未開賣時應自動重新整理"
    );
    let url = "https://www.famiticket.com.tw/Home/Activity/Info/cs-queue";
    fixture(tab, url, r#"<div id=queueModal class=show>排隊中</div><button id=buyWaiting disabled>尚未開賣</button>"#).await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === 1").await? == true,
        "FamiTicket 排隊彈窗開啟時不可重整"
    );

    // 7d. HKTicketing new detail page coming soon -> reloads (waitingRoom stays idle)
    let url = "https://hkt.hkticketing.com/hant/#/allEvents/detail/cs99";
    let site = platform_for(url).unwrap();
    fixture(tab, url, r#"<div>即將開售 Coming Soon</div>"#).await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === undefined").await? == true,
        "HKTicketing 新版活動頁尚未開賣應自動重新整理"
    );

    // 7e. Cityline shows.* coming soon -> reloads
    let url = "https://shows.cityline.com/tc/2026/cs-demo.html";
    let site = platform_for(url).unwrap();
    fixture(tab, url, r#"<div>Coming Soon</div>"#).await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === undefined").await? == true,
        "Cityline shows 活動頁尚未開賣應自動重新整理"
    );

    // 7f. ibon tour event detail coming soon -> reloads
    let url = "https://tour.ibon.com.tw/event/cs99";
    let site = platform_for(url).unwrap();
    fixture(tab, url, r#"<button disabled>尚未開賣</button>"#).await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === undefined").await? == true,
        "ibon 旅遊活動頁尚未開賣應自動重新整理"
    );

    let site = platform_for("https://www.famiticket.com.tw/Sales/Home/Index/cs-empty").unwrap();

    // 7b. FamiTicket /Sales/Home/Index/ empty date list -> returns to activity homepage (matches test)
    let mut fami_cfg = cfg.clone();
    let fami_home = "https://www.famiticket.com.tw/Home/Activity/Info/back-target";
    fami_cfg["homepage"] = json!(fami_home);
    let url = "https://www.famiticket.com.tw/Sales/Home/Index/cs-empty";
    fixture(tab, url, r#"<table class=session__list><tbody></tbody></table>"#).await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &fami_cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("location.href").await? == fami_home,
        "FamiTicket Sales 空場次表應返回活動頁"
    );

    // 7c. ibon area page all sold out -> reloads
    let url = "https://ticket.ibon.com.tw/Event/10/cs_sold";
    let site = platform_for(url).unwrap();
    fixture(
        tab,
        url,
        r#"<table class=table><tbody><tr><td></td><td><a>Blue</a></td><td>2000</td><td>已售完</td></tr></tbody></table>"#,
    )
    .await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === undefined").await? == true,
        "ibon 票區全售完應自動重新整理"
    );

    // 8. FunOne 即將開賣: reloads when enabled, does NOT reload when auto_reload_coming_soon_page is false
    let url = "https://tickets.funone.io/activity/activity_detail/cs-soon";
    let site = platform_for(url).unwrap();
    fixture(tab, url, r#"<div>活動即將開賣，敬請期待</div>"#).await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === undefined").await? == true,
        "FunOne 即將開賣應自動重新整理"
    );
    let mut no_reload = cfg.clone();
    no_reload["tixcraft"]["auto_reload_coming_soon_page"] = json!(false);
    let url = "https://tickets.funone.io/activity/activity_detail/cs-off";
    fixture(tab, url, r#"<div>活動即將開賣，敬請期待</div>"#).await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &no_reload).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === 1").await? == true,
        "關閉尚未開賣自動刷新時不可重新整理"
    );

    // 9. Melon /performance/index.htm empty #list_date -> reloads
    let url = "https://tkglobal.melon.com/performance/index.htm?prodId=cs1";
    let site = platform_for(url).unwrap();
    fixture(tab, url, r#"<ul id=list_date></ul>"#).await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    for _ in 0..8 {
        engine.tick(site, url, tab, &cfg).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === undefined").await? == true,
        "Melon 場次未開賣空清單應自動重新整理"
    );

    // 10. Ticketmaster SG empty #gameList -> reloads
    let url = "https://ticketmaster.sg/activity/game/cs_empty";
    fixture(tab, url, r#"<table id=gameList><tbody></tbody></table>"#).await?;
    tab.evaluate("(() => { window.__cs_marker = 1; })()").await?;
    let mut tm_state = super::tixcraft::TixcraftState::default();
    for _ in 0..4 {
        super::tixcraft::nodriver_tixcraft_main(tab, url, &cfg, &mut tm_state).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    ensure!(
        tab.evaluate("window.__cs_marker === undefined").await? == true,
        "Ticketmaster SG 空場次表應自動重新整理"
    );

    eprintln!("PASS 尚未開賣（Coming Soon）全平台離線驗證：KKTIX、年代/寬宏、TicketPlus、FANSI GO、FamiTicket、FunOne、Melon、Ticketmaster");
    Ok(())
}

async fn check_tixcraft_verify(
    tab: &CdpTab,
    base_cfg: &Value,
    state_dir: &std::path::Path,
) -> Result<()> {
    let mut tc_state = super::tixcraft::TixcraftState::default();

    // Helper: build a realistic TixCraft /ticket/verify/ HTML page that validates checkCode
    // via JS click handler (just like TixCraft's jQuery ajax submit) and navigates on match.
    let make_verify_html = |question: &str, expected: &str, next_url: &str| -> String {
        format!(
            r#"<div class="zone-verify">{question}</div>
            <form id="form-ticket-verify" onsubmit="return false">
              <input name="checkCode" id="checkCode" value="">
              <button type="button" class="btn btn-primary" id="submitBtn" onclick="
                window.__attempts = (window.__attempts || []);
                const v = document.getElementById('checkCode').value;
                window.__attempts.push(v);
                if (v === '{expected}') {{
                  window.__verified = v;
                  window.location.href = '{next_url}';
                }} else {{
                  alert('驗證失敗，請重新輸入');
                }}
              ">送出</button>
            </form>"#,
            question = question,
            expected = expected,
            next_url = next_url
        )
    };

    // 1. user_guess_string multi-answer retry (WRONG1 -> alert -> RIGHT2 -> area) + MAXBOT_QUESTION.txt
    let mut cfg1 = base_cfg.clone();
    cfg1["advanced"]["user_guess_string"] = json!("\"WRONG1\",\"RIGHT2\"");
    cfg1["advanced"]["auto_guess_options"] = json!(false);
    let url1 = "https://tixcraft.com/ticket/verify/26_demo/1001";
    let next1 = "https://tixcraft.com/ticket/area/26_demo/1001";
    fixture(tab, url1, &make_verify_html("請輸入活動專屬驗證答案", "RIGHT2", next1)).await?;
    for _ in 0..8 {
        let cur = tab.cached_url();
        super::tixcraft::nodriver_tixcraft_main(tab, &cur, &cfg1, &mut tc_state).await;
        if tab.cached_url().contains("/ticket/area/26_demo/1001") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.location.href").await? == next1,
        "TixCraft /ticket/verify/ user_guess_string 多組重試未成功進入選區頁"
    );
    let q_file = state_dir.join(crate::settings::CONST_MAXBOT_QUESTION_FILE);
    let saved_q = std::fs::read_to_string(&q_file).unwrap_or_default();
    ensure!(
        saved_q.contains("請輸入活動專屬驗證答案"),
        "TixCraft /ticket/verify/ 未將題目寫入 MAXBOT_QUESTION.txt"
    );
    // Tick once outside /ticket/verify/ to verify fail_list reset
    super::tixcraft::nodriver_tixcraft_main(tab, next1, &cfg1, &mut tc_state).await;

    // 2. auto_guess_options = true on quoted prompt
    let mut cfg2 = base_cfg.clone();
    cfg2["advanced"]["user_guess_string"] = json!("");
    cfg2["advanced"]["auto_guess_options"] = json!(true);
    let url2 = "https://tixcraft.com/ticket/verify/26_demo/1002";
    let next2 = "https://tixcraft.com/ticket/area/26_demo/1002";
    fixture(
        tab,
        url2,
        &make_verify_html("請在下方空白處輸入引號內文字：「DELIGHT」", "DELIGHT", next2),
    )
    .await?;
    for _ in 0..6 {
        let cur = tab.cached_url();
        super::tixcraft::nodriver_tixcraft_main(tab, &cur, &cfg2, &mut tc_state).await;
        if tab.cached_url().contains("/ticket/area/26_demo/1002") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.location.href").await? == next2,
        "TixCraft /ticket/verify/ auto_guess_options 引號題目未自動作答成功"
    );
    super::tixcraft::nodriver_tixcraft_main(tab, next2, &cfg2, &mut tc_state).await;

    // 3. auto_guess_options = true on multiple-choice options (A -> alert, B -> alert, C -> pass)
    let url3 = "https://tixcraft.com/ticket/verify/26_demo/1003";
    let next3 = "https://tixcraft.com/ticket/area/26_demo/1003";
    fixture(
        tab,
        url3,
        &make_verify_html(
            "請問本場演唱會場館為何？<br>(A) 小巨蛋<br>(B) 大巨蛋<br>(C) 流行音樂中心<br>(D) 體育館",
            "C",
            next3,
        ),
    )
    .await?;
    for _ in 0..10 {
        let cur = tab.cached_url();
        super::tixcraft::nodriver_tixcraft_main(tab, &cur, &cfg2, &mut tc_state).await;
        if tab.cached_url().contains("/ticket/area/26_demo/1003") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.location.href").await? == next3,
        "TixCraft /ticket/verify/ auto_guess_options 選擇題連續猜題未成功"
    );
    super::tixcraft::nodriver_tixcraft_main(tab, next3, &cfg2, &mut tc_state).await;

    // 4. discount_code fallback on member/serial prompt
    let mut cfg4 = base_cfg.clone();
    cfg4["advanced"]["user_guess_string"] = json!("");
    cfg4["advanced"]["auto_guess_options"] = json!(true);
    cfg4["advanced"]["discount_code"] = json!("WV998877");
    let url4 = "https://tixcraft.com/ticket/verify/26_demo/1004";
    let next4 = "https://tixcraft.com/ticket/area/26_demo/1004";
    fixture(
        tab,
        url4,
        &make_verify_html("請輸入 Weverse 會員序號進行優先購票驗證", "WV998877", next4),
    )
    .await?;
    for _ in 0..6 {
        let cur = tab.cached_url();
        super::tixcraft::nodriver_tixcraft_main(tab, &cur, &cfg4, &mut tc_state).await;
        if tab.cached_url().contains("/ticket/area/26_demo/1004") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    ensure!(
        tab.evaluate("window.location.href").await? == next4,
        "TixCraft /ticket/verify/ 會員序號題未套用 discount_code 回退"
    );
    super::tixcraft::nodriver_tixcraft_main(tab, next4, &cfg4, &mut tc_state).await;

    // 5. discount_code guard on non-serial trivia prompt: must NOT submit, must focus input
    let url5 = "https://tixcraft.com/ticket/verify/26_demo/1005";
    let next5 = "https://tixcraft.com/ticket/area/26_demo/1005";
    fixture(
        tab,
        url5,
        &make_verify_html("請問主唱的英文名字是？", "WV998877", next5),
    )
    .await?;
    for _ in 0..3 {
        super::tixcraft::nodriver_tixcraft_main(tab, url5, &cfg4, &mut tc_state).await;
    }
    ensure!(
        tab.evaluate(
            "window.location.href.includes('/ticket/verify/26_demo/1005') && document.getElementById('checkCode').value === '' && (!window.__attempts || window.__attempts.length === 0) && document.activeElement === document.getElementById('checkCode')"
        )
        .await?
            == true,
        "TixCraft /ticket/verify/ 非序號問答題不可誤填 discount_code 且應聚焦輸入框"
    );

    // 6. MAXBOT_ONLINE_ANSWER.txt file source
    let online_file = state_dir.join(crate::settings::CONST_MAXBOT_ANSWER_ONLINE_FILE);
    std::fs::write(&online_file, "\"ONLINE42\"")?;
    let mut cfg6 = base_cfg.clone();
    cfg6["advanced"]["user_guess_string"] = json!("");
    cfg6["advanced"]["auto_guess_options"] = json!(false);
    let url6 = "https://tixcraft.com/ticket/verify/26_demo/1006";
    let next6 = "https://tixcraft.com/ticket/area/26_demo/1006";
    fixture(
        tab,
        url6,
        &make_verify_html("請輸入即時線上答案", "ONLINE42", next6),
    )
    .await?;
    for _ in 0..6 {
        let cur = tab.cached_url();
        super::tixcraft::nodriver_tixcraft_main(tab, &cur, &cfg6, &mut tc_state).await;
        if tab.cached_url().contains("/ticket/area/26_demo/1006") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    let _ = std::fs::remove_file(&online_file);
    ensure!(
        tab.evaluate("window.location.href").await? == next6,
        "TixCraft /ticket/verify/ 未讀取 MAXBOT_ONLINE_ANSWER.txt 答案"
    );

    eprintln!("PASS TixCraft /ticket/verify/ 問答／會員序號驗證離線測試（6/6 場景）");
    Ok(())
}

async fn check_kktix_custom_captcha(
    tab: &CdpTab,
    base_cfg: &Value,
    state_dir: &std::path::Path,
) -> Result<()> {
    let mut engine = Native::default();
    let make_kktix_q_html =
        |question: &str, expected: &str, next_url: &str, extra_td: &str, disable_next_until_input: bool| -> String {
            let disabled_attr = if disable_next_until_input { "disabled" } else { "" };
            let oninput = if disable_next_until_input {
                "oninput=\"document.getElementById('nextBtn').disabled = !this.value.trim()\""
            } else {
                ""
            };
            format!(
                r#"<div id="registrationsNewApp">
                    <table><tr><td>活動時間</td><td>{extra_td}</td></tr></table>
                    <div class="display-table-row">Blue<input id="q" type="number" value="0"></div>
                    <input id="person_agree_terms" type="checkbox">
                    <div class="custom-captcha" id="capWrap">
                      <div class="custom-captcha-inner">
                        <p>{question}</p>
                        <div><div><input type="text" name="captcha_answer" id="capInput" value="" {oninput}></div></div>
                      </div>
                    </div>
                    <div class="register-new-next-button-area">
                      <button id="nextBtn" {disabled_attr} onclick="
                        const v = document.getElementById('capInput').value.trim();
                        window.__kktix_attempts = (window.__kktix_attempts || []);
                        window.__kktix_attempts.push(v);
                        if (v === '{expected}') {{
                          window.location.href = '{next_url}';
                        }} else {{
                          document.getElementById('capWrap').classList.add('error');
                        }}
                      ">電腦選位</button>
                    </div>
                  </div>"#,
                extra_td = extra_td,
                question = question,
                oninput = oninput,
                disabled_attr = disabled_attr,
                expected = expected,
                next_url = next_url,
            )
        };

    // 1. auto_guess_options = true + quoted question + MAXBOT_QUESTION.txt
    let mut cfg_auto = base_cfg.clone();
    cfg_auto["advanced"]["auto_guess_options"] = json!(true);
    cfg_auto["advanced"]["user_guess_string"] = json!("");
    let url1 = "https://kktix.com/events/mock-q1/registrations/new";
    let next1 = "https://kktix.com/events/mock-q1/registrations/abc-123";
    fixture(
        tab,
        url1,
        &make_kktix_q_html("請在下方空白處輸入引號內文字：「HELLO」", "HELLO", next1, "2026/05/09 19:30", false),
    )
    .await?;
    let site = platform_for(url1).unwrap();
    for _ in 0..8 {
        let cur = tab.cached_url();
        if engine.tick(site, &cur, tab, &cfg_auto).await == Outcome::Checkout {
            break;
        }
        if tab.cached_url() == next1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ensure!(
        tab.evaluate("window.location.href").await? == next1,
        "KKTIX auto_guess_options 引號驗證題未自動填答並前進"
    );
    let saved_q = std::fs::read_to_string(state_dir.join(crate::settings::CONST_MAXBOT_QUESTION_FILE))
        .unwrap_or_default();
    ensure!(
        saved_q.contains("HELLO"),
        "KKTIX 驗證題未寫入 MAXBOT_QUESTION.txt"
    );

    // 2. auto_guess_options = true + KKTIX event date question (from page td)
    let url2 = "https://kktix.com/events/mock-q2/registrations/new";
    let next2 = "https://kktix.com/events/mock-q2/registrations/abc-124";
    fixture(
        tab,
        url2,
        &make_kktix_q_html(
            "請問本場演出日期為何？請以4位半形數字輸入（如為2月30日，請輸入0230）",
            "0509",
            next2,
            "2026/05/09 19:30 (+0800)",
            false,
        ),
    )
    .await?;
    for _ in 0..8 {
        let cur = tab.cached_url();
        if engine.tick(site, &cur, tab, &cfg_auto).await == Outcome::Checkout {
            break;
        }
        if tab.cached_url() == next2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ensure!(
        tab.evaluate("window.location.href").await? == next2,
        "KKTIX auto_guess_options 演出日期題未自動擷取並前進"
    );

    // 3. auto_guess_options = true + multiple-choice retry on .custom-captcha.error (A fails -> B succeeds)
    let url3 = "https://kktix.com/events/mock-q3/registrations/new";
    let next3 = "https://kktix.com/events/mock-q3/registrations/abc-125";
    fixture(
        tab,
        url3,
        &make_kktix_q_html(
            "請問演出城市為何？<br>(A) 台北<br>(B) 台中<br>(C) 高雄<br>(D) 台南",
            "B",
            next3,
            "2026/05/09 19:30",
            false,
        ),
    )
    .await?;
    for _ in 0..10 {
        let cur = tab.cached_url();
        if engine.tick(site, &cur, tab, &cfg_auto).await == Outcome::Checkout {
            break;
        }
        if tab.cached_url() == next3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ensure!(
        tab.evaluate("window.location.href").await? == next3,
        "KKTIX auto_guess_options 選擇題答錯後未自動嘗試下一個選項"
    );

    // 4. auto_guess_options = true + ng-disabled Next button unlocked after filling input
    let url4 = "https://kktix.com/events/mock-q4/registrations/new";
    let next4 = "https://kktix.com/events/mock-q4/registrations/abc-126";
    fixture(
        tab,
        url4,
        &make_kktix_q_html("請在下方空白處輸入引號內文字：「UNLOCK」", "UNLOCK", next4, "2026/05/09 19:30", true),
    )
    .await?;
    for _ in 0..10 {
        let cur = tab.cached_url();
        if engine.tick(site, &cur, tab, &cfg_auto).await == Outcome::Checkout {
            break;
        }
        if tab.cached_url() == next4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ensure!(
        tab.evaluate("window.location.href").await? == next4,
        "KKTIX 驗證填答後解鎖下一步按鈕未順利送出"
    );

    // 5. user_guess_string + last-4-digits pattern extraction ("請輸入手機末四碼")
    let mut cfg_user = base_cfg.clone();
    cfg_user["advanced"]["auto_guess_options"] = json!(false);
    cfg_user["advanced"]["user_guess_string"] = json!("\"0912345678\"");
    let url5 = "https://kktix.com/events/mock-q5/registrations/new";
    let next5 = "https://kktix.com/events/mock-q5/registrations/abc-127";
    fixture(
        tab,
        url5,
        &make_kktix_q_html("請輸入會員手機末四碼", "5678", next5, "2026/05/09 19:30", false),
    )
    .await?;
    for _ in 0..8 {
        let cur = tab.cached_url();
        if engine.tick(site, &cur, tab, &cfg_user).await == Outcome::Checkout {
            break;
        }
        if tab.cached_url() == next5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ensure!(
        tab.evaluate("window.location.href").await? == next5,
        "KKTIX user_guess_string 末四碼擷取未成功送出"
    );

    // 6. auto_guess_options = false & empty user_guess_string -> fills qty & terms, focuses captcha input, does NOT click Next
    let mut cfg_manual = base_cfg.clone();
    cfg_manual["advanced"]["auto_guess_options"] = json!(false);
    cfg_manual["advanced"]["user_guess_string"] = json!("");
    let url6 = "https://kktix.com/events/mock-q6/registrations/new";
    let next6 = "https://kktix.com/events/mock-q6/registrations/abc-128";
    fixture(
        tab,
        url6,
        &make_kktix_q_html("請在下方空白處輸入引號內文字：「MANUAL」", "MANUAL", next6, "2026/05/09 19:30", false),
    )
    .await?;
    for _ in 0..5 {
        engine.tick(site, url6, tab, &cfg_manual).await;
    }
    ensure!(
        tab.evaluate(
            "window.location.href.includes('/events/mock-q6/registrations/new') && q.value==='2' && person_agree_terms.checked && capInput.value==='' && (!window.__kktix_attempts || window.__kktix_attempts.length===0) && document.activeElement===capInput"
        )
        .await?
            == true,
        "KKTIX 關閉自動猜題時應先填好張數與條款、聚焦驗證輸入框且不點下一步"
    );

    eprintln!("PASS KKTIX 驗證問答自動猜題／填答離線測試（6/6 場景）");
    Ok(())
}

#[tokio::test]
#[ignore = "需要本機 Chrome，使用隔離模擬頁面"]
async fn offline_platforms() -> Result<()> {
    ensure!(crate::chrome_downloader::find_system_chrome().is_some());
    let mut cfg = get_default_config();
    cfg["homepage"] = json!("about:blank");
    cfg["advanced"]["headless"] = json!(true);
    cfg["advanced"]["proxy_server_port"] = json!("http://127.0.0.1:1");
    cfg["advanced"]["play_sound"] = json!({"ticket":false,"order":false});
    cfg["date_auto_select"]["mode"] = json!("from top to bottom");
    cfg["date_auto_select"]["date_keyword"] = json!("night");
    cfg["area_auto_select"]["area_keyword"] = json!("Blue");
    cfg["keyword_exclude"] = json!("\"limited\"");
    cfg["ticket_number"] = json!(2);
    let mut browser = CdpBrowser::start(&cfg, None).await?;
    let tab = &browser.main_tab;
    let mock = mock_page(tab).await?;
    let mut engine = Native::default();
    let state = tempfile::tempdir()?;
    crate::util::set_app_root_override(Some(state.path().to_owned()));
    let result=async{
        check_parity(tab,&cfg).await?;
        check_extended_parity(tab,&cfg).await?;
        check_coming_soon(tab,&cfg).await?;
        check_tixcraft_verify(tab,&cfg,state.path()).await?;
        check_kktix_custom_captcha(tab,&cfg,state.path()).await?;
        check_kham_area(tab,&cfg).await?;
        check_kktix(tab,&cfg).await?;
        let cases=[
          ("https://kktix.com/events/mock/registrations/new",
           r#"<div class="display-table-row">Blue limited<input type=number value=0></div>
              <div class="display-table-row">Blue<input id=q type=number value=0></div><input id=person_agree_terms type=checkbox>
              <div class=register-new-next-button-area><button onclick="this.textContent=Number(this.textContent)+1">0</button></div>"#,
           "q.value==='2' && person_agree_terms.checked && document.querySelector('button').textContent==='1'"),
          ("https://www.famiticket.com.tw/Sales/Home/Index/mock",
           r#"<div class=ticket>Blue<select id=q><option>0</option><option>2</option></select></div>
              <input class=ts-note__check type=checkbox><input class=ts-note__check type=checkbox>
              <button id=done class=ts-opts__auto data-step onclick="this.innerText=Number(this.innerText)+1">0</button>"#,
           "q.value==='2' && document.querySelectorAll(':checked[type=checkbox]').length===2 && done.innerText==='1'"),
          ("https://ticket.ibon.com.tw/application/UTK02/UTK0202_.aspx",
           r#"<table class=rwdtable><tr><td>Blue</td><td><select class=form-control-sm id=q><option>0</option><option>2</option></select></td></tr></table><a id=AddShopingCart data-step onclick="document.body.dataset.steps=Number(document.body.dataset.steps||0)+1">下一步</a>"#,"q.value==='2' && document.body.dataset.steps==='1'"),
          ("https://kham.com.tw/application/UTK02/UTK0202_.aspx",
           r#"<select id=PRICE><option value="-1">Choose</option><option value=B>Blue</option></select><input type=number id=AMOUNT value=0><button id=buttonNext data-step onclick="document.body.dataset.steps=Number(document.body.dataset.steps||0)+1">Next</button>"#,
           "PRICE.value==='B' && AMOUNT.value==='2' && document.body.dataset.steps==='1'"),
          ("https://ticketplus.com.tw/activity/mock",
           r#"<div id=buyTicket><div class=sesstion-item>day<button>buy</button></div><div class=sesstion-item>night<button onclick="this.innerText='done'" id=act>buy</button></div></div>"#,"act.innerText==='done'"),
          ("https://www.cityline.com/Events.html",
           r#"<div class=advertisement></div><div class=advertisement><button id=buyTicketBtn>keep</button></div><button class=cookie-accept onclick="this.remove()">OK</button>"#,
           "!!document.querySelector('#buyTicketBtn') && document.querySelectorAll('.advertisement,.cookie-accept').length===1"),
          ("https://hkt.hkticketing.com/hant/#/allEvents/detail/selectTicket",
           r#"<div class=levelItem___rPZ55 onclick="this.classList.add('selected')">Blue</div><div class=buyNum___a5xrK><span>-</span><span id=count>0</span><span onclick="count.innerText=Number(count.innerText)+1">+</span></div><div class=btnWrapper___mock><button data-step onclick="document.body.dataset.steps=Number(document.body.dataset.steps||0)+1">Next</button></div>"#,
           "!!document.querySelector('.selected') && count.innerText==='2' && document.body.dataset.steps==='1'"),
          ("https://tickets.funone.io/activity/activity_detail/mock",
           r#"<div class=round_info>night<button id=f onclick="this.innerText='ok'">next</button></div>"#,"f.innerText==='ok'"),
          ("https://go.fansi.me/tickets/show/42",
           r#"<li class=list-none><h3>Blue</h3><div><button>-</button><span id=q>0</span><button onclick="q.innerText=Number(q.innerText)+1">+</button></div></li><button data-step onclick="document.body.dataset.steps=Number(document.body.dataset.steps||0)+1">Next</button>"#,"q.innerText==='2' && document.body.dataset.steps==='1'"),
          ("https://tkglobal.melon.com/performance/index.htm?prodId=0",
           r#"<ul id=list_date><li>night<button onclick="this.id='day'">choose</button></li></ul><ul id=list_time><li><button onclick="this.id='hour'">18:30</button></li></ul><button class=reservationBtn onclick="this.id='selected'">Get Tickets</button>"#,
           "['day','hour','selected'].every(id=>document.getElementById(id))"),
        ];
        for (url,html,expected) in cases{check(tab,&mut engine,&cfg,url,html,expected).await?;}
        let extra=[
            ("https://tkglobal.melon.com/reservation/popup/stepTicket.htm",
             r#"<select id=ticketQty><option>0</option><option>2</option></select><button id=nextPayment data-step onclick="this.dataset.clicks=Number(this.dataset.clicks||0)+1">Next</button>"#,
             "ticketQty.value==='2' && nextPayment.dataset.clicks==='1'"),
            ("https://ticketplus.com.tw/order/demo/one",
             r#"<div class="row py-1 py-md-4">Blue<div class=count-button><button><i class=mdi-minus></i></button><span id=amount>0</span><button onclick="amount.innerText=Number(amount.innerText)+1"><i class=mdi-plus>+</i></button></div></div><button id=next class=nextBtn data-step onclick="this.innerText='done'">Next</button>"#,
             "amount.innerText==='2' && next.innerText==='done'"),
            ("https://venue.cityline.com.hk/utsvInternet/mock/performance?perfId=1",
             r#"<div class=form-check><span class=price-num>Blue</span><input type=radio id=price></div><select id=num class=select-num><option>0</option><option>2</option></select><button id=expressPurchaseBtn data-step onclick="this.innerText='done'">Next</button>"#,
             "price.checked && num.value==='2' && expressPurchaseBtn.innerText==='done'"),
            ("https://tickets.funone.io/purchase_choose_ticket_no_map/mock",
             r#"<div class=ticket_info>Blue<button>-</button><input type=text id=n value=0><button onclick="n.value=Number(n.value)+1">+</button></div><button id=ok data-step onclick="this.innerText='done'">Next</button>"#,
             "n.value==='2' && ok.innerText==='done'"),
            ("https://premier.ticketek.com.au/events/demo/performances/1/tickets",
             r#"<ul class=seatarea><li><a onclick="this.id='selected'">Blue</a></li></ul><select id=q class=shortSelect><option>0</option><option>2</option></select><select id=selectDeliveryType><option>0</option><option>1</option></select><div id=continueBar><div class=chooseTicketsOfferDiv><button data-step onclick="document.body.dataset.steps=Number(document.body.dataset.steps||0)+1">Next</button></div></div>"#,
             "!!document.getElementById('selected') && q.value==='2' && selectDeliveryType.value==='1' && document.body.dataset.steps==='1'"),
        ];
        for (url,html,expected) in extra{check(tab,&mut engine,&cfg,url,html,expected).await?;}
        // 不可推進的情況。使用合成欄位，不啟用外部通知。
        for (url,html) in [
            ("https://www.famiticket.com.tw/Sales/Home/Index/empty",r#"<div class=ticket>Blue<select><option>0</option><option>1</option></select></div><button class=ts-opts__auto onclick="document.body.id=1">Next</button>"#),
            ("https://tickets.funone.io/activity/activity_detail/challenge",r#"<input autocomplete=one-time-code><div class=round_info>night<button onclick="document.body.id=1">next</button></div>"#),
            ("https://tickets.funone.io/activity/activity_detail/missing",r#"<div class=round_info>day<button onclick="document.body.id=1">next</button></div>"#),
            ("https://tickets.funone.io/activity/activity_detail/disabled",r#"<div class=round_info>night<button onclick="document.body.id=1">next</button></div>"#),
            ("https://www.famiticket.com.tw/Payment/test",r#"<button id=buyWaiting onclick="document.body.id=1">pay</button>"#),
        ]{
            cfg["date_auto_select"]["enable"]=json!(!url.ends_with("disabled"));
            fixture(tab,url,html).await?;
            for _ in 0..4{engine.tick(platform_for(url).unwrap(),url,tab,&cfg).await;}
            ensure!(tab.evaluate("document.body.id==='' && (!document.querySelector('select') || document.querySelector('select').value==='0')").await?==true,"意外操作 {url}");
        }
        for (url,site,user,pass) in [
            ("https://www.facebook.com/login.php?next=offline","facebook","email","pass"),
            ("https://fansidev.auth.ap-southeast-1.amazoncognito.com/login","fansigo","signInFormUsername","signInFormPassword"),
        ]{
            cfg["accounts"][format!("{site}_account")]=json!("mock");
            cfg["accounts"][format!("{site}_password")]=json!("test-only");
            let html=format!("<form onsubmit='return false'><input id='{user}'><input id='{pass}' type=password></form>");
            check(tab,&mut engine,&cfg,url,&html,"document.forms[0][0].value==='mock' && document.forms[0][1].value.length>0").await?;
        }
        let url="https://ticket.ibon.com.tw/ActivityInfo/Details/offline";
        fixture(tab,url,"<div id=host></div>").await?;
        tab.evaluate(r#"(() => {document.querySelector('#host').attachShadow({mode:'closed'}).innerHTML='<table><tr><td>night</td><td><button class=btn-buy onclick="document.body.id=1">Buy</button></td></tr></table>'})()"#).await?;
        let site=platform_for(url).unwrap();
        engine.tick(site,url,tab,&cfg).await;
        ensure!(tab.evaluate("document.body.id").await?=="1","封閉式 Shadow DOM 場次");
        let url="https://tickets.funone.io/activity/activity_detail/guard";
        fixture(tab,url,r#"<div class=round_info>night<button onclick="this.innerText='done'">next</button></div>"#).await?;
        let site=platform_for(url).unwrap();
        let pause=state.path().join(crate::settings::CONST_MAXBOT_INT28_FILE);
        std::fs::write(&pause,"")?;
        ensure!(engine.tick(site,url,tab,&cfg).await==Outcome::Deferred);
        std::fs::remove_file(&pause)?;
        ensure!(engine.tick(site,"https://tickets.funone.io/activity/activity_detail/old",tab,&cfg).await==Outcome::Deferred);
        ensure!(tab.evaluate("document.querySelector('button').innerText").await?=="next");
        engine.tick(site,url,tab,&cfg).await;
        ensure!(tab.evaluate("document.querySelector('button').innerText").await?=="done");
        let main="https://tkglobal.melon.com/performance/index.htm?prodId=1";
        visit(tab,main).await?;
        tab.send("Runtime.evaluate",json!({"expression":"(() => {window.open('about:blank');})()","userGesture":true}),Duration::from_secs(2)).await?;
        let targets=tab.send("Target.getTargets",json!({}),Duration::from_secs(2)).await?;
        let next=targets["targetInfos"].as_array().unwrap().iter().find(|t|t["openerId"]==tab.target_id()).context("找不到彈出分頁")?["targetId"].as_str().unwrap();
        let popup=browser.page_by_id(next).await?;
        let popup_mock=mock_page(&popup).await?;
        visit(&popup,"https://tkglobal.melon.com/reservation/popup/onestop.htm").await?;
        ensure!(engine.tick(platform_for(main).unwrap(),main,tab,&cfg).await==Outcome::Switch(next.into()));
        tab.send("Target.closeTarget",json!({"targetId":next}),Duration::from_secs(2)).await?;
        popup_mock.abort();
        ensure!(tab.evaluate("location.href").await?==main);
        let url="https://ticketplus.com.tw/confirm/mock/one";
        visit(tab,url).await?;
        ensure!(engine.tick(platform_for(url).unwrap(),url,tab,&cfg).await==Outcome::Checkout);
        eprintln!("PASS 暫停、恢復、網址核對、Melon 分頁、TicketPlus 確認頁");
        Ok(())
    }.await;
    mock.abort();
    browser.stop().await;
    crate::util::set_app_root_override(None);
    result
}
