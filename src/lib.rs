//! Quark library: configuration, runtime assembly and the subsystems.
//! (Binary entry point in `main.rs`; integration tests link against this.)

pub mod config;
pub mod audio;
pub mod jellyfin;
pub mod persist;
pub mod player;
pub mod runtime;
pub mod ts;
pub mod web;
