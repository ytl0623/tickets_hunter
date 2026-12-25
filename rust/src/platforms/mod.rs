//! 平台入口與原生 CDP 主迴圈。
pub mod native;
pub mod router;
pub mod tixcraft;

mod cityline;
mod facebook;
mod famiticket;
mod fansigo;
mod funone;
mod hkticketing;
mod ibon;
mod kham;
mod kktix;
mod melon;
mod ticketplus;

#[cfg(test)]
mod offline;
