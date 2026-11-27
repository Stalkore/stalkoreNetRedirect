//! Bidirectional X-Kore transport with optional external Windows redirection.

pub mod bridge;
pub mod command;
pub mod frame;
pub mod link;
pub mod native_move;
pub mod reader;
pub mod settings;

#[cfg(all(windows, feature = "redirect"))]
pub mod redirect;
