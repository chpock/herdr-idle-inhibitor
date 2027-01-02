pub mod bootstrap;
pub mod cache;
pub mod config;
pub mod ipc;
pub(crate) mod launcher;
pub mod paths;
mod process;
pub mod singleton;
pub mod update;
#[cfg(windows)]
mod update_windows;
