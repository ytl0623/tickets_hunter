//! Platform automation modules (strictly isolated from each other).
//!
//! Phase 1 implements `tixcraft` (tixcraft.com / indievox.com / ticketmaster.* family).
//! Additional platform modules can be added here following the same state-machine pattern.

pub mod tixcraft;
