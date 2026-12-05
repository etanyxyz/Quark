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
pub mod chat;
pub mod nowplaying;
pub use chat::{ChatCtx, ChatEvent, ChatReply, spawn_chat};

/// Build the supervisor-side chat plumbing from the assembly's channels.
pub fn conn_chat_wiring(
    events: tokio::sync::mpsc::UnboundedSender<ChatEvent>,
    replies: tokio::sync::mpsc::UnboundedReceiver<ChatReply>,
) -> conn::ChatWiring {
    conn::ChatWiring { events, replies }
}
pub use presence::{
    ChannelSel, PresenceEvent, PresenceMachine, WebQuery, spawn_presence,
};
