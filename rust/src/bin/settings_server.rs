//! Settings Web Server binary (`tickets-hunter-settings`).
//! Serves the existing `src/www/` web UI and JSON control API via Axum.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use clap::Parser;
use tokio::net::TcpListener;
use tokio::sync::Notify;

use tickets_hunter::settings::{
    build_router, get_server_port, ServerState, CONST_APP_VERSION,
};
use tickets_hunter::util;

#[derive(Parser, Debug)]
#[command(name = "tickets-hunter-settings", about = "Tickets Hunter Settings Web Server (Rust)")]
struct Args {
    /// Override server port
    #[arg(long)]
    port: Option<u16>,

    /// Override application root (directory containing settings.json and www/)
    #[arg(long)]
    app_root: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    if let Some(root) = args.app_root {
        util::set_app_root_override(Some(root));
    }

    let port = args.port.unwrap_or_else(get_server_port);
    let www_dir = util::get_app_root().join("www");
    let shutdown_notify = Arc::new(Notify::new());
    let state = ServerState {
        version: CONST_APP_VERSION.to_string(),
        shutdown_flag: Arc::new(AtomicBool::new(false)),
        shutdown_notify: shutdown_notify.clone(),
    };

    let router = build_router(state, www_dir);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr).await?;
    println!("server running on port: {}", port);
    println!("goto url: http://127.0.0.1:{}/settings.html", port);

    tickets_hunter::settings::cleanup_offline_instances();
    let schedules = tokio::spawn(tickets_hunter::settings::run_profile_schedules());
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = shutdown_notify.notified() => {},
                _ = tokio::signal::ctrl_c() => {},
            }
        })
        .await?;

    schedules.abort();
    println!("設定伺服器已關閉。");
    Ok(())
}
