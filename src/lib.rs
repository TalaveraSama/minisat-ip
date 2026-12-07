//! minisatip-rs: a SAT>IP server for Linux DVB adapters, rewritten in Rust
//! from minisatip (https://github.com/catalinii/minisatip).
//!
//! Zero external dependencies: the few libc calls needed are declared in
//! [`sys`], the Linux DVB ABI in [`dvb::api`].

#[macro_use]
pub mod log;

pub mod adapter;
pub mod config;
pub mod dvb;
pub mod http;
pub mod output;
pub mod proto;
pub mod rtsp;
pub mod satip;
pub mod server;
pub mod ssdp;
pub mod sys;
pub mod ts;
pub mod util;

pub const APP_NAME: &str = "minisatip-rs";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
