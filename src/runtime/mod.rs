pub mod bootstrap;
pub mod cache;
pub mod config;
pub mod ipc;
pub mod paths;
pub mod singleton;
pub mod update;
#[cfg(windows)]
mod update_windows;
