#![recursion_limit = "256"]
//! Tickets Hunter (Rust core engine)
//!
//! Strictly follows the module dependency DAG defined in `docs/02-development/code-boundaries.md`:
//! `tickets_hunter (bin) -> platforms/* -> cdp_common -> util / settings / chrome_downloader`

pub mod cdp_common;
pub mod chrome_downloader;
pub mod ocr_client;
pub mod platforms;
pub mod settings;
pub mod util;
