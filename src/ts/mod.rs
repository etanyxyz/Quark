//! TeamSpeak-side components (PLAN.md Phase 5+).
//!
//! - [`conn`]: connection supervisor (connect/reconnect/backoff/shutdown).
//! - [`presence`]: WebQuery poller + up/down decision machine.
//!
//! Chat commands (`commands.rs`) and now-playing metadata (`meta.rs`) land in
//! later phases.

pub mod conn;
pub mod presence;

pub use conn::{SupervisorHandle, SupervisorOpts, spawn_supervisor};
pub use presence::{
    ChannelSel, PresenceEvent, PresenceMachine, WebQuery, spawn_presence,
};
