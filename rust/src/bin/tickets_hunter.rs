//! Tickets Hunter main bot entry point (`tickets-hunter`), ported from `src/nodriver_tixcraft.py`.
//!
//! Coordinates:
//! - CLI argument parsing & config loading/hot-reload
//! - Chrome launch & native CDP WebSocket connection
//! - Heartbeat writer & per-instance pause/stop file handling
//! - `refresh_datetime` countdown gate
//! - Host-based routing to native platform handlers

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use chrono::{Local, NaiveDateTime, NaiveTime};
use clap::Parser;
use serde_json::Value;

use tickets_hunter::cdp_common::{
    check_and_handle_pause, check_and_handle_quit, detect_cloudflare_challenge,
    nodriver_current_url, resolve_config_path, send_discord_notification, send_telegram_notification,
    write_last_url_to_file, CdpBrowser, CdpTab,
};
use tickets_hunter::platforms::native::{Native, Outcome};
use tickets_hunter::platforms::router::{platform_for, start_url, Platform, TicketplusGuard};
use tickets_hunter::platforms::tixcraft::{nodriver_tixcraft_main, TixcraftState};
use tickets_hunter::settings::{
    cleanup_orphan_instance, get_default_config, migrate_config,
    CONST_HEARTBEAT_FILE, CONST_MAXBOT_INT28_QUIT_FILE,
};
use tickets_hunter::util;

const CONST_HEARTBEAT_INTERVAL_SEC: u64 = 5;

#[derive(Parser, Debug)]
#[command(name = "tickets-hunter", about = "Tickets Hunter Automation Engine (Rust)")]
struct CliArgs {
    /// Config JSON file path
    #[arg(long)]
    input: Option<String>,

    /// Instance name for multi-instance isolation
    #[arg(long)]
    instance: Option<String>,

    /// Override homepage setting
    #[arg(long)]
    homepage: Option<String>,

    /// Override ticket_number setting
    #[arg(long)]
    ticket_number: Option<u64>,

    /// Headless mode ("true"/"false")
    #[arg(long)]
    headless: Option<String>,

    /// Browser choice
    #[arg(long)]
    browser: Option<String>,

    /// Window size ("width,height")
    #[arg(long)]
    window_size: Option<String>,

    /// Proxy server ("ip:port")
    #[arg(long)]
    proxy_server: Option<String>,

    /// Override date_auto_select mode
    #[arg(long)]
    date_auto_select_mode: Option<String>,

    /// Override date_auto_select date_keyword
    #[arg(long)]
    date_keyword: Option<String>,

    /// Override area_auto_select mode
    #[arg(long)]
    area_auto_select_mode: Option<String>,

    /// Override area_auto_select area_keyword
    #[arg(long)]
    area_keyword: Option<String>,

    /// Enable MCP debug mode (prints CDP port)
    #[arg(long)]
    mcp_debug: Option<Option<u16>>,

    /// Connect to existing Chrome on specified CDP port
    #[arg(long)]
    mcp_connect: Option<u16>,

    /// Override app root directory
    #[arg(long)]
    app_root: Option<PathBuf>,

    /// Exit cleanly right after checkout is detected (useful for automated runs/benchmarks)
    #[arg(long, default_value_t = false)]
    exit_on_checkout: bool,
}

fn load_and_apply_cli(args: &CliArgs, config_path: &Path) -> Value {
    let base = if config_path.is_file() {
        fs::read_to_string(config_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .map(migrate_config)
            .unwrap_or_else(get_default_config)
    } else {
        get_default_config()
    };

    let mut cfg = base;
    if let Some(ref hp) = args.homepage {
        cfg["homepage"] = Value::String(hp.clone());
    }
    if let Some(tn) = args.ticket_number {
        cfg["ticket_number"] = Value::from(tn);
    }
    if let Some(ref hl) = args.headless {
        cfg["advanced"]["headless"] = Value::Bool(util::t_or_f(hl));
    }
    if let Some(ref br) = args.browser {
        cfg["browser"] = Value::String(br.clone());
    }
    if let Some(ref ws) = args.window_size {
        cfg["advanced"]["window_size"] = Value::String(ws.clone());
    }
    if let Some(ref proxy) = args.proxy_server {
        cfg["advanced"]["proxy_server_port"] = Value::String(proxy.clone());
    }
    if let Some(ref dm) = args.date_auto_select_mode {
        cfg["date_auto_select"]["mode"] = Value::String(dm.clone());
    }
    if let Some(ref dk) = args.date_keyword {
        cfg["date_auto_select"]["date_keyword"] = Value::String(dk.clone());
    }
    if let Some(ref am) = args.area_auto_select_mode {
        cfg["area_auto_select"]["mode"] = Value::String(am.clone());
    }
    if let Some(ref ak) = args.area_keyword {
        cfg["area_auto_select"]["area_keyword"] = Value::String(ak.clone());
    }
    cfg
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

async fn reload_config_if_changed(
    config: &mut Value,
    last_mtime: &mut Option<SystemTime>,
    config_path: &Path,
) {
    let Some(cur_mtime) = file_mtime(config_path) else {
        return;
    };
    if *last_mtime == Some(cur_mtime) {
        return;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let Ok(raw) = fs::read_to_string(config_path) else {
        return;
    };
    let Ok(new_cfg) = serde_json::from_str::<Value>(&raw) else {
        return;
    };
    let top_fields = [
        "ticket_number",
        "date_auto_select",
        "area_auto_select",
        "keyword_exclude",
        "ocr_captcha",
        "tixcraft",
        "kktix",
        "cityline",
        "refresh_datetime",
        "contact",
        "date_auto_fallback",
        "area_auto_fallback",
    ];
    for field in top_fields {
        if let Some(v) = new_cfg.get(field) {
            config[field] = v.clone();
        }
    }
    if let Some(new_adv) = new_cfg.get("advanced").and_then(Value::as_object) {
        let adv_fields = [
            "play_sound",
            "disable_adjacent_seat",
            "hide_some_image",
            "block_facebook_network",
            "auto_guess_options",
            "user_guess_string",
            "auto_reload_page_interval",
            "auto_reload_page_interval_range",
            "auto_reload_page_interval_max",
            "verbose",
            "tixcraft_soft_block_delay",
            "idle_keyword",
            "resume_keyword",
            "idle_keyword_second",
            "resume_keyword_second",
            "discord_webhook_url",
            "discord_message",
            "telegram_bot_token",
            "telegram_chat_id",
            "telegram_message",
            "discount_code",
        ];
        if let Some(cur_adv) = config.get_mut("advanced").and_then(Value::as_object_mut) {
            for f in adv_fields {
                if let Some(v) = new_adv.get(f) {
                    cur_adv.insert(f.to_string(), v.clone());
                }
            }
        }
    }
    *last_mtime = Some(cur_mtime);
    if let Some(name) = config_path.file_name().and_then(|n| n.to_str()) {
        util::log_line(&format!("Configuration reloaded from {}", name));
    }
}

fn parse_refresh_datetime(target_str: &str) -> Option<NaiveDateTime> {
    let trimmed = target_str.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('/') {
        NaiveDateTime::parse_from_str(trimmed, "%Y/%m/%d %H:%M:%S").ok()
    } else {
        let time = NaiveTime::parse_from_str(trimmed, "%H:%M:%S").ok()?;
        let today = Local::now().date_naive();
        Some(today.and_time(time))
    }
}

#[derive(Default)]
struct RefreshGateState {
    target_str: String,
    reached: bool,
    last_print_epoch: i64,
}

async fn check_refresh_datetime_gate(
    tab: &CdpTab,
    config: &Value,
    state: &mut RefreshGateState,
) -> bool {
    let current_str = config
        .get("refresh_datetime")
        .and_then(Value::as_str)
        .unwrap_or("");
    if current_str != state.target_str {
        state.target_str = current_str.to_string();
        state.reached = false;
        state.last_print_epoch = 0;
    }
    if state.reached {
        return false;
    }
    let Some(target_dt) = parse_refresh_datetime(current_str) else {
        state.reached = true;
        return false;
    };
    let now_dt = Local::now().naive_local();
    if now_dt >= target_dt {
        state.reached = true;
        let _ = tab.reload().await;
        util::log_line(&format!(
            "[REFRESH] Target time reached, starting: {}",
            target_dt.format("%Y/%m/%d %H:%M:%S")
        ));
        return false;
    }

    let remaining = (target_dt - now_dt).num_milliseconds() as f64 / 1000.0;
    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let interval = if remaining <= 60.0 { 1 } else { 10 };
    if now_sec - state.last_print_epoch >= interval {
        util::log_line(&format!(
            "[WAIT] Target: {} | Remaining: {:.1}s",
            current_str, remaining
        ));
        state.last_print_epoch = now_sec;
    }
    if remaining <= 2.0 {
        if remaining > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(remaining)).await;
        }
        state.reached = true;
        let _ = tab.reload().await;
        return false;
    }
    true
}

fn network_options(config: &Value) -> (bool, bool) {
    let advanced = &config["advanced"];
    (
        advanced["hide_some_image"].as_bool().unwrap_or(false),
        advanced["block_facebook_network"].as_bool().unwrap_or(false),
    )
}

fn blocked_urls((hide_images, block_facebook): (bool, bool)) -> Vec<String> {
    let mut patterns = Vec::new();
    if hide_images {
        // Keep unrelated images (including verification images and seat maps) available.
        patterns.extend([
            "*.woff", "*.woff2", "*.ttf", "*.otf", "*.ico",
            "*fonts.googleapis.com/earlyaccess/*", "*/ajax/libs/font-awesome/*",
            "*ticketimg2.azureedge.net/image/ActivityImage/*",
            "*static.tixcraft.com/images/activity/*",
            "*static.ticketmaster.sg/images/activity/*",
            "*static.ticketmaster.ph/images/activity/*",
            "*static.ticketmaster.com/images/activity/*",
            "*.azureedge.net/QWARE_TICKET//images/*",
            "https://t.kfs.io/assets/logo_*.png",
            "https://t.kfs.io/assets/icon-*.png",
            "https://t.kfs.io/upload_images/*.jpg",
        ]);
    }
    if block_facebook {
        patterns.extend(["*facebook.com/*", "*.fbcdn.net/*"]);
    }
    patterns.into_iter().map(String::from).collect()
}

async fn apply_blocked_urls(tab: &CdpTab, config: &Value) {
    // An empty list clears the previous rules after disabling both options.
    if let Err(error) = tab.set_blocked_urls(&blocked_urls(network_options(config))).await {
        util::create_debug_logger(Some(config)).log(&format!("[NETWORK] 無法更新封鎖規則 {error}"));
    }
}

fn display_url(address: &str) -> String {
    let Ok(mut url) = url::Url::parse(address) else { return String::new() };
    if !matches!(url.scheme(), "https" | "http") {
        return format!("{}:", url.scheme());
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.into()
}

async fn wait_for_stop() {
    while !check_and_handle_quit() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = CliArgs::parse();

    if let Some(ref root) = args.app_root {
        util::set_app_root_override(Some(root.clone()));
    }

    // Multi-instance isolation
    let derived_instance = if let Some(ref inst) = args.instance {
        inst.clone()
    } else if let Some(ref input_path) = args.input {
        let stem = Path::new(input_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if stem == "settings" {
            String::new()
        } else {
            stem.to_string()
        }
    } else {
        String::new()
    };

    if !derived_instance.is_empty() {
        if util::set_instance_id(&derived_instance) {
            println!("[INSTANCE] Running as instance: {}", util::get_instance_id());
        } else {
            println!(
                "[INSTANCE] Invalid instance id '{}', fallback to default",
                derived_instance
            );
        }
    }

    let config_path = resolve_config_path(args.input.as_deref());
    let mut config = load_and_apply_cli(&args, &config_path);
    let mut config_mtime = file_mtime(&config_path);

    let mut tixcraft_state = TixcraftState::default();
    let homepage = start_url(&config);
    #[cfg(feature = "tixcraft-python-ocr")]
    if config["ocr_captcha"]["enable"].as_bool().unwrap_or(true)
        && platform_for(&homepage) == Some(Platform::Tixcraft)
    {
        tixcraft_state.prewarm_ocr(&config);
    }

    let show_ts = config
        .get("advanced")
        .and_then(|a| a.get("show_timestamp"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    util::set_show_timestamp(show_ts);

    let mut browser = CdpBrowser::start(&config, args.mcp_connect).await?;
    if args.mcp_debug.is_some() {
        util::log_line(&format!(
            "[MCP DEBUG] Browser started on actual port: {}",
            browser.port
        ));
    }

    let mut tab = browser.main_tab.clone();
    let mut native = Native::default();
    let mut ticketplus = TicketplusGuard::default();
    if network_options(&config) != (false, false) {
        apply_blocked_urls(&tab, &config).await;
    }

    let headless = config
        .get("advanced")
        .and_then(|a| a.get("headless"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !headless {
        if let Some(ws) = config
            .get("advanced")
            .and_then(|a| a.get("window_size"))
            .and_then(Value::as_str)
        {
            let parts: Vec<u32> = ws
                .split(',')
                .filter_map(|p| p.trim().parse::<u32>().ok())
                .collect();
            if parts.len() == 2 {
                let _ = tab.resize_window(parts[0], parts[1]).await;
            }
        }
    }

    if !homepage.is_empty() && homepage != "about:blank" {
        tab.navigate(&homepage).await?;
    }

    // Background heartbeat writer task
    let last_tick = Arc::new(AtomicI64::new(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    ));
    let hb_path = util::get_instance_state_path(CONST_HEARTBEAT_FILE);
    let hb_tick = last_tick.clone();
    let hb_path_bg = hb_path.clone();
    let heartbeat_handle = tokio::spawn(async move {
        loop {
            let tick = hb_tick.load(Ordering::Relaxed);
            let _ = util::write_string_to_file(&hb_path_bg, &tick.to_string());
            tokio::time::sleep(Duration::from_secs(CONST_HEARTBEAT_INTERVAL_SEC)).await;
        }
    });

    let mut last_url = String::new();
    let mut last_paused_state = false;
    let mut cf_notified_url = String::new();
    let mut handed_off = false;
    let mut active_site = None;
    let mut refresh_state = RefreshGateState::default();

    // Allow the dashboard to stop an instance even during long CDP or OCR waits.
    let run_loop = async {
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;

            let previous_options = network_options(&config);
            reload_config_if_changed(&mut config, &mut config_mtime, &config_path).await;
            if network_options(&config) != previous_options {
                apply_blocked_urls(&tab, &config).await;
            }

            let now_sec = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            last_tick.store(now_sec, Ordering::Relaxed);

            let (url, closed) = nodriver_current_url(&tab).await;
            if closed {
                if tab.target_id() != browser.main_tab.target_id() && !browser.main_tab.is_closed() {
                    tab = browser.main_tab.clone();
                    last_url.clear();
                    apply_blocked_urls(&tab, &config).await;
                    continue;
                }
                break;
            }

            if url.is_empty() {
                continue;
            }

            let is_paused = check_and_handle_pause();
            if is_paused != last_paused_state {
                util::log_line(if is_paused { "已暫停。" } else { "已繼續執行。" });
            }
            last_paused_state = is_paused;

            if url != last_url {
                active_site = platform_for(&url);
                let safe_url = display_url(&url);
                util::log_line(&safe_url);
                write_last_url_to_file(&safe_url);
                if is_paused && active_site == Some(Platform::Tixcraft)
                    && url::Url::parse(&url).is_ok_and(|u| u.path().trim_end_matches('/') == "/ticket/checkout")
                {
                    util::log_line("[TIXCRAFT] 暫停期間已到達結帳頁，請手動確認訂單。");
                }
                cf_notified_url.clear();
                handed_off = false;
                last_url = url.clone();
                if let Some(platform) = active_site.filter(|p| p.manual_checkout(&url)) {
                    let label = format!("{platform:?}");
                    util::log_line(&format!("[{label}] 已到達結帳頁，請手動確認並完成付款。"));
                    send_discord_notification(&config, "order", &label);
                    send_telegram_notification(&config, "order", &label);
                    handed_off = true;
                    if args.exit_on_checkout { break; }
                }
            }
            if is_paused || handed_off {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }

            if check_refresh_datetime_gate(&tab, &config, &mut refresh_state).await {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }

            let Some(site) = active_site else { continue };
            if site == Platform::Ticketplus && !ticketplus.ready(&url) {
                continue;
            }
            if detect_cloudflare_challenge(&tab).await {
                if cf_notified_url != url {
                    cf_notified_url = url.clone();
                    util::log_line("[CLOUDFLARE] 請在瀏覽器手動完成驗證。");
                }
                continue;
            }
            if site == Platform::Tixcraft {
                let done = nodriver_tixcraft_main(&tab, &url, &config, &mut tixcraft_state).await;
                if done && args.exit_on_checkout {
                    break;
                }
                continue;
            }

            match native.tick(site, &url, &tab, &config).await {
                Outcome::Continue | Outcome::Deferred => {}
                Outcome::Checkout => {
                    handed_off = true;
                    if site == Platform::Ticketplus {
                        ticketplus.completed = true;
                    }
                    let label = format!("{site:?}");
                    send_discord_notification(&config, "order", &label);
                    send_telegram_notification(&config, "order", &label);
                    util::log_line(&format!("[{site:?}] 請確認訂單，付款須手動完成。"));
                    if args.exit_on_checkout { break; }
                }
                Outcome::Switch(target) => {
                    if let Ok(next) = browser.page_by_id(&target).await {
                        tab = next;
                        last_url.clear();
                        apply_blocked_urls(&tab, &config).await;
                    }
                }
            }
        }
    };
    tokio::select! {
        biased;
        _ = wait_for_stop() => {},
        _ = run_loop => {},
    }

    heartbeat_handle.abort();
    let _ = heartbeat_handle.await;
    if args.mcp_connect.is_none() {
        browser.stop().await;
    }
    util::force_remove_file(&util::get_instance_state_path(CONST_MAXBOT_INT28_QUIT_FILE));
    util::force_remove_file(&hb_path);
    cleanup_orphan_instance(&util::get_instance_id());

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashboard_omits_login_parameters() {
        assert_eq!(
            display_url("https://demo:example@www.facebook.com/login.php?next=private#fragment"),
            "https://www.facebook.com/login.php"
        );
        assert_eq!(display_url("data:text/plain,example"), "data:");
    }

    #[test]
    fn network_options_are_independent() {
        assert!(blocked_urls((false, false)).is_empty());
        let images = blocked_urls((true, false));
        assert!(images.iter().any(|p| p == "*static.tixcraft.com/images/activity/*"));
        assert!(!images.iter().any(|p| p == "*.jpg" || p == "*.gif"));
        let facebook = blocked_urls((false, true));
        assert!(facebook.iter().any(|p| p == "*.fbcdn.net/*"));
        assert_eq!(blocked_urls((true, true)).len(), images.len() + facebook.len());
    }
}
