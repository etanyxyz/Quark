//! Scripted chat client for the Phase 7 gate.
//!
//! Joins one channel, waits for the bot, then executes `--say` steps:
//!   "!cmd ..."        -> channel message
//!   "pm:<nick> text"  -> private message to the client with that nick
//!   "/move <channel>" -> move self to another channel
//! After each step it waits up to STEP_WAIT for a reply and prints
//! `CHAT <from>: <text>`; timeouts print `CHAT-TIMEOUT <step>`.

mod tscommon;

use std::time::{Duration, Instant};

use anyhow::Result;
use futures::prelude::*;
use ts_bookkeeping::events::Event;
use tsclientlib::{Connection, DisconnectOptions, StreamItem};
use tsproto_packets::packets::{Direction, Flags, OutCommand, PacketType};
use tsproto_types::ClientId;

use tscommon::{Args, connect_retry, wait_init};

const STEP_WAIT: Duration = Duration::from_secs(25);

macro_rules! say {
    ($($t:tt)*) => {{
        use std::io::Write;
        let mut o = std::io::stdout().lock();
        let _ = writeln!(o, $($t)*);
        let _ = o.flush();
    }};
}

fn find_client(con: &Connection, nick: &str) -> Option<ClientId> {
    con.get_state()
        .ok()?
        .clients
        .iter()
        .find(|(_, c)| c.name == nick)
        .map(|(id, _)| *id)
}

fn channel_by_name(con: &Connection, name: &str) -> Option<u64> {
    con.get_state()
        .ok()?
        .channels
        .iter()
        .find(|(_, ch)| ch.name == name)
        .map(|(id, _)| id.0)
}

async fn pump(con: &mut Connection, dur: Duration, mut sink: impl FnMut(Event)) -> bool {
    let deadline = Instant::now() + dur;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        let slice = left.min(Duration::from_millis(250));
        let events = con.events().take_until(tokio::time::sleep(slice));
        futures::pin_mut!(events);
        let mut dead = false;
        while let Some(ev) = events.next().await {
            match ev {
                Ok(StreamItem::BookEvents(evs)) => {
                    for e in evs {
                        sink(e);
                    }
                }
                Ok(StreamItem::MessageEvent(tsclientlib::InMessage::CommandError(e))) => {
                    say!("CHAT-ERR-CMD {e:?}");
                }
                Ok(_) => {}
                Err(e) => {
                    say!("CHAT-ERR {e}");
                    dead = true;
                    break;
                }
            }
        }
        if dead {
            return false;
        }
    }
}

/// Pump until at least one chat message FROM SOMEONE ELSE arrives (own
/// channel messages are echoed back by the server and must not count as a
/// reply), or the deadline passes.
async fn wait_reply(con: &mut Connection, me: &str, got: &mut usize) -> bool {
    let start = Instant::now();
    while start.elapsed() < STEP_WAIT {
        let before = *got;
        pump(con, Duration::from_millis(300), |e| {
            if let Event::Message {
                invoker, message, ..
            } = e
            {
                if invoker.name == me {
                    return; // own echo
                }
                *got += 1;
                say!("CHAT {}: {}", invoker.name, message);
            }
        })
        .await;
        if *got > before {
            return true;
        }
    }
    false
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "warn,tsclientlib=warn,tsproto=warn,ts_bookkeeping=warn".into());
    tracing_subscriber::fmt().with_env_filter(filter).init();
    let args = Args::parse("Chatter")?;
    let mut con = connect_retry(&args, &args.identity, 3).await?;
    wait_init(&mut con).await?;
    say!("CHATTER joined channel \"{}\"", args.channel);

    // Wait for the bot (or any client) before the script starts.
    if let Some(nick) = &args.wait_bot {
        let start = Instant::now();
        loop {
            if find_client(&con, nick).is_some() {
                say!("CHATTER bot-present");
                break;
            }
            if start.elapsed() > Duration::from_secs(60) {
                say!("CHATTER bot-missing");
                let _ = con.disconnect(DisconnectOptions::new());
                anyhow::bail!("bot {nick:?} never appeared");
            }
            pump(&mut con, Duration::from_millis(300), |_| {}).await;
        }
    }

    let mut replies = 0usize;
    for step in &args.say {
        // Flood protection is per client and strict on the TS6 beta server:
        // keep our own sends below ~5 per 3 s.
        tokio::time::sleep(Duration::from_millis(900)).await;
        if let Some(rest) = step.strip_prefix("/move ") {
            let Some(cid) = channel_by_name(&con, rest.trim()) else {
                say!("CHATTER no-channel {rest}");
                continue;
            };
            let own = con.get_state()?.own_client.0;
            let mut cmd = OutCommand::new(
                Direction::C2S,
                Flags::empty(),
                PacketType::Command,
                "clientmove",
            );
            cmd.write_arg("clid", &own);
            cmd.write_arg("cid", &cid);
            con.get_tsproto_client_mut()?
                .send_packet(cmd.into_packet())?;
            say!("CHATTER moved to {}", rest.trim());
            pump(&mut con, Duration::from_millis(600), |_| {}).await;
            // Give the flood bucket time to refill before the next message.
            tokio::time::sleep(Duration::from_millis(2500)).await;
            continue;
        }
        if let Some(rest) = step.strip_prefix("poke:") {
            // "poke:<nick>|<message>" — raw clientpoke, like a real client.
            let (nick, text) = match rest.split_once('|') {
                Some((n, t)) => (n, t),
                None => (rest, "poke"),
            };
            let Some(id) = find_client(&con, nick) else {
                say!("CHATTER no-client {nick}");
                continue;
            };
            let mut cmd = OutCommand::new(
                Direction::C2S,
                Flags::empty(),
                PacketType::Command,
                "clientpoke",
            );
            cmd.write_arg("clid", &id.0);
            cmd.write_arg("msg", &text);
            con.get_tsproto_client_mut()?
                .send_packet(cmd.into_packet())?;
            say!("CHATTER poke {nick} (clid={}): {text}", id.0);
        } else if let Some(rest) = step.strip_prefix("pm:") {
            // "pm:<nick>|<text>" — nicks may contain spaces ("Quark").
            let (nick, text) = match rest.split_once('|') {
                Some((n, t)) => (n, t),
                None => (rest, ""),
            };
            let Some(id) = find_client(&con, nick) else {
                say!("CHATTER no-client {nick}");
                continue;
            };
            quark::ts::chat::send_text(&mut con, text, Some(id.0))?;
            say!("CHATTER pm {nick} (clid={}): {text}", id.0);
        } else {
            quark::ts::chat::send_text(&mut con, step, None)?;
            say!("CHATTER say: {step}");
        }
        if !wait_reply(&mut con, &args.nick, &mut replies).await {
            say!("CHAT-TIMEOUT {step}");
        }
    }

    // Idle out the remaining time (keeps the bot connected for the gate);
    // keep printing replies so late answers are still visible.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(args.seconds) {
        pump(&mut con, Duration::from_millis(300), |e| {
            if let Event::Message {
                invoker, message, ..
            } = e
                && invoker.name != args.nick
            {
                say!("CHAT {}: {}", invoker.name, message);
            }
        })
        .await;
    }
    let _ = con.disconnect(DisconnectOptions::new());
    say!("CHATTER left ({} replies)", replies);
    Ok(())
}
