//! Library surface for the daemon and its tests. The binary in `main.rs`
//! is the CLI; this is the engine.

pub mod backend;
pub mod commands;
pub mod config;
pub mod control;
pub mod names;
pub mod pool;
pub mod protocol;
pub mod server;

pub use commands::CommandSpec;
pub use pool::test_config;
pub use pool::ExposedTool;
pub use pool::Pool;
pub use pool::SchemaNotice;
