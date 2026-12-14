//! TeamSpeak-side components.
//!
//! - [`conn`]: connection supervisor (connect/reconnect/backoff/shutdown)
//!   and the chat plumbing handed to it ([`conn_chat_wiring`]).
//! - [`presence`]: WebQuery poller + up/down decision machine.
//! - [`chat`]: chat command handling and the reply loop.
//! - [`nowplaying`]: now-playing metadata publisher (description/avatar).

pub mod chat;
pub mod conn;
pub mod nowplaying;
pub mod presence;

pub use chat::{ChatCtx, ChatEvent, ChatReply, spawn_chat};
pub use conn::{SupervisorHandle, SupervisorOpts, conn_chat_wiring, spawn_supervisor};
pub use presence::{ChannelSel, PresenceEvent, PresenceMachine, WebQuery, spawn_presence};
