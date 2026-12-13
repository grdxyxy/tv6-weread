//! Standalone WeRead (微信读书) client for 视界 Alpine.
//!
//! Reimplemented in Rust after finlater/weread.koplugin v1.7.1
//! (AGPL-3.0-only). See `NOTICE` in this crate.

pub mod app;
pub mod auth;
pub mod client;
pub mod content;
pub mod cover;
pub mod css;
pub mod fonts;
pub mod mock;
pub mod paginate;
pub mod protocol;
pub mod qr;
pub mod store;
pub mod typography;

pub use app::{run, write_previews, App, AppError, ProgressChoice, View};
pub use store::default_data_dir;
