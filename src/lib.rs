//! Library surface for the daemon and its tests. The binary in `main.rs`
//! is the CLI; this is the engine.

pub mod audit;
pub mod auth;
pub mod backend;
pub mod cli_provider;
pub mod commands;
pub mod config;
pub mod control;
pub mod enhance;
pub mod login_page;
pub mod names;
pub mod pool;
pub mod protocol;
pub mod saved;
pub mod schema_diff;
pub mod server;
pub mod shims;
pub mod store;
pub mod tasks;

pub use pool::test_config;
pub use pool::ExposedTool;
pub use pool::Pool;
pub use pool::SchemaNotice;
