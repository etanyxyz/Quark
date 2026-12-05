//! Scratch probe: which playlist endpoint does this Jellyfin build serve?
//! cargo run --release --example jfprobe

use anyhow::{Context, Result};
use ts6_music_bot::config::Config;
use ts6_music_bot::jellyfin::Jellyfin;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    dotenvy::dotenv().ok();
    let cfg = Config::from_env()?;
    let jf = Jellyfin::connect(&cfg).await?;
    let uid = jf.user_id().await.context("no user id")?;

    let p1 = format!("/Users/{uid}/Playlists");
    let p3 = format!("/Users/{uid}/Items");
    let cands: Vec<(&str, Vec<(&str, String)>)> = vec![
        (p1.as_str(), vec![("Limit", "3".into())]),
        (
            "/Playlists",
            vec![("userId", uid.clone()), ("Limit", "3".into())],
        ),
        (
            p3.as_str(),
            vec![
                ("IncludeItemTypes", "Playlist".into()),
                ("Recursive", "true".into()),
                ("Limit", "3".into()),
            ],
        ),
        (
            "/Items/Playlists",
            vec![("userId", uid.clone()), ("Limit", "3".into())],
        ),
    ];
    for (path, q) in cands {
        match jf.raw_json(path, &q).await {
            Ok(v) => println!(
                "OK   {path}: total={} first={:?}",
                v.get("TotalRecordCount").and_then(|x| x.as_u64()).unwrap_or(u64::MAX),
                v["Items"][0]["Name"].as_str()
            ),
            Err(e) => println!("FAIL {path}: {e}"),
        }
    }
    Ok(())
}
