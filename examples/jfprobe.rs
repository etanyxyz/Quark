//! Scratch probe: which playlist endpoint does this Jellyfin build serve?
//! cargo run --release --example jfprobe

use anyhow::{Context, Result};
use quark::config::Config;
use quark::jellyfin::Jellyfin;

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
                v.get("TotalRecordCount")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(u64::MAX),
                v["Items"][0]["Name"].as_str()
            ),
            Err(e) => println!("FAIL {path}: {e}"),
        }
    }

    // --- transcode endpoint check ---
    let albums = jf.albums(0, 1, None).await?;
    let tracks = jf.album_tracks(&albums[0].id).await?;
    if let Some(t) = tracks.first() {
        println!("probe track: {:?} {:?} {:?}", t.title, t.container, t.codec);
        match jf.transcode(&t.id, "mp3", "mp3", 192_000).await {
            Ok(b) => {
                let parsable = quark::audio::source::probe_params(&b, Some("mp3")).is_ok();
                println!(
                    "transcode ok: {} bytes, decodable={parsable}, head={:02x?}",
                    b.len(),
                    &b[..4]
                );
            }
            Err(e) => println!("transcode FAIL: {e}"),
        }
    }
    Ok(())
}
