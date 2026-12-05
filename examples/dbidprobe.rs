//! What does ts-bookkeeping actually hold about *me*? Prints own_client and
//! the full clients map a few seconds after joining.

mod tscommon;

use std::time::Duration;

use anyhow::Result;
use futures::prelude::*;
use tsclientlib::StreamItem;

use tscommon::{Args, connect_retry, wait_init};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("warn,tsclientlib=warn,tsproto=warn,ts_bookkeeping=warn")
        .init();
    let args = Args::parse("DbidProbe")?;
    let mut con = connect_retry(&args, &args.identity, 3).await?;
    wait_init(&mut con).await?;
    let start = std::time::Instant::now();
    loop {
        let n = {
            let events = con
                .events()
                .take_until(tokio::time::sleep(Duration::from_millis(500)));
            futures::pin_mut!(events);
            let mut c = 0usize;
            while let Some(ev) = events.next().await {
                match ev {
                    Ok(StreamItem::BookEvents(be)) => c += be.len(),
                    Ok(_) => c += 1,
                    Err(e) => println!("event error {e}"),
                }
            }
            c
        };
        {
            let st = con.get_state()?;
            println!(
                "t={:?} pump={n} own_client={:?} clients={}",
                start.elapsed(),
                st.own_client,
                st.clients.len()
            );
            for (id, c) in st.clients.iter() {
                println!(
                    "  client id={id:?} dbid={:?} type={:?} name={:?} chan={:?}",
                    c.database_id, c.client_type, c.name, c.channel
                );
            }
        }
        if start.elapsed() > Duration::from_secs(args.seconds) {
            break;
        }
    }
    Ok(())
}
