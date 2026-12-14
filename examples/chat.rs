//! Text-message gate: connects two headless clients, one sends a message, the
//! other must receive it as a bookkeeping `Event::Message`. Exits 0 on PASS.
//!
//! cargo run --release --example chat -- 127.0.0.1:9987 --channel Music

mod tscommon;

use std::time::Duration;

use anyhow::Result;
use futures::prelude::*;
use tsclientlib::{OutCommandExt, StreamItem};

use tscommon::{Args, wait_init};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,chat=info".into()),
        )
        .init();
    let args = Args::parse("ChatBot1")?;
    let token = format!("phase1-{}", std::process::id());

    // Receiver client. Stable identities; the test server must grant them a
    // server group with chat rights (see scripts/ts-test-server.sh `admin`).
    let mut rx_args = args.clone();
    rx_args.nick = "ChatBot2".into();
    let mut rx = tscommon::connect_retry(&rx_args, "data/chat-b.json", 5).await?;
    wait_init(&mut rx).await?;

    // Sender client.
    let mut tx = tscommon::connect_retry(&args, "data/chat-a.json", 5).await?;
    wait_init(&mut tx).await?;

    let cmd = tx
        .get_state()?
        .send_message(tsclientlib::MessageTarget::Channel, &token);
    cmd.send_with_result(&mut tx)?;
    tracing::info!("sent channel message {token:?}");

    // Wait for the receiver to observe it. Both streams are pumped: the
    // sender's reports MessageResult, i.e. the server's answer to the command.
    let wait = async {
        loop {
            let mut etx = tx.events();
            let mut erx = rx.events();
            tokio::select! {
                t = etx.next() => {
                    match t {
                        Some(Ok(StreamItem::MessageResult(_, Ok(())))) =>
                            tracing::info!("tx: command acked by server"),
                        Some(Ok(StreamItem::MessageResult(_, Err(e)))) =>
                            tracing::warn!("tx: server rejected command: {e:?}"),
                        Some(Ok(StreamItem::BookEvents(evts))) => {
                            for ev in &evts {
                                tracing::debug!("tx book: {ev:?}");
                            }
                        }
                        Some(Ok(_)) => {}
                        Some(Err(e)) => tracing::debug!("tx stream error: {e}"),
                        None => {}
                    }
                }
                r = erx.next() => {
                    match r {
                        None => anyhow::bail!("receiver stream closed"),
                        Some(Err(e)) => anyhow::bail!("receiver error: {e}"),
                        Some(Ok(StreamItem::BookEvents(evts))) => {
                            for ev in evts {
                                if let tsclientlib::events::Event::Message {
                                    message, invoker, ..
                                } = ev
                                {
                                    tracing::info!("received {message:?} from {invoker:?}");
                                    if message.contains(&token) {
                                        return Ok(());
                                    }
                                }
                            }
                        }
                        Some(Ok(StreamItem::MessageEvent(m))) => {
                            tracing::debug!("rx msg event: {m:?}");
                        }
                        Some(Ok(_)) => {}
                    }
                }
            }
        }
    };

    let result = tokio::time::timeout(Duration::from_secs(15), wait).await;

    // Always leave cleanly first, so a failed run cannot block the next one
    // with ClientTooManyClonesConnected. Pumping events lets the disconnect
    // packets actually go out.
    let _ = tx.disconnect(tsclientlib::DisconnectOptions::new());
    let _ = tokio::time::timeout(Duration::from_millis(800), async {
        while tx.events().next().await.is_some() {}
    })
    .await;
    let _ = rx.disconnect(tsclientlib::DisconnectOptions::new());
    let _ = tokio::time::timeout(Duration::from_millis(800), async {
        while rx.events().next().await.is_some() {}
    })
    .await;

    match result {
        Ok(Ok(())) => println!("CHAT OK"),
        Ok(Err(e)) => {
            println!("CHAT FAIL: {e}");
            std::process::exit(1);
        }
        Err(_) => {
            println!("CHAT FAIL: timeout waiting for message");
            std::process::exit(1);
        }
    }
    Ok(())
}
