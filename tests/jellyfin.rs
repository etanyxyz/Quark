//! Live integration test against the Jellyfin server from `.env` (read-only).
//! Skips itself when the server is unreachable, per PLAN.md Phase 2.

use anyhow::{Context, Result};
use quark::config::Config;
use quark::jellyfin::Jellyfin;

#[tokio::test]
async fn jellyfin_live() -> Result<()> {
    dotenvy::dotenv().ok();
    let Ok(cfg) = Config::from_env() else {
        println!("SKIP: no complete config (set JELLYFIN_URL etc. in .env)");
        return Ok(());
    };
    if !Jellyfin::ping(&cfg.jellyfin_url).await.unwrap_or(false) {
        println!("SKIP: jellyfin unreachable at {}", cfg.jellyfin_url);
        return Ok(());
    }

    let jf = Jellyfin::connect(&cfg).await?;

    // --- browse: albums with paging ---
    let a1 = jf.albums(0, 5, None).await?;
    assert!(!a1.is_empty(), "album list empty");
    let a2 = jf.albums(5, 5, None).await?;
    if !a2.is_empty() {
        assert_ne!(a1[0].id, a2[0].id, "paging returned the same first album");
    }
    println!(
        "albums ok: first = {:?} by {:?} ({:?} tracks)",
        a1[0].title, a1[0].artists, a1[0].track_count
    );

    // --- artists + playlists ---
    let artists = jf.artists(0, 5, None).await?;
    println!("artists ok: {} listed", artists.len());
    let pls = jf.playlists(0, 10).await?;
    println!("playlists ok: {} listed", pls.len());
    if let Some(p) = pls.first() {
        let pt = jf.playlist_tracks(&p.id).await?;
        assert!(!pt.is_empty(), "playlist {} has no tracks", p.name);
        println!("playlist {:?} has {} tracks", p.name, pt.len());
    }

    // --- album tracks of the first album ---
    let tracks = jf.album_tracks(&a1[0].id).await?;
    assert!(!tracks.is_empty(), "album has no tracks");
    let t = tracks
        .iter()
        .find(|x| x.duration > std::time::Duration::from_secs(20))
        .unwrap_or(&tracks[0]);
    assert!(!t.title.is_empty());
    assert!(t.duration.as_secs() > 5 && t.duration.as_secs() < 3600);
    println!(
        "track model: {:?} {:?} dur={:?} container={:?} codec={:?} gain={:?} size={:?}",
        t.title, t.artists, t.duration, t.container, t.codec, t.normalization_gain, t.size_bytes
    );

    // --- search ---
    let word: String = t
        .title
        .split(|c: char| !c.is_alphanumeric())
        .find(|w| w.len() >= 3)
        .unwrap_or("a")
        .to_lowercase();
    let found = jf.search(&word, 0, 20).await?;
    println!("search {word:?} -> {} hits", found.len());

    // --- cover art ---
    let cov_id = t.cover_item_id.clone().unwrap_or_else(|| a1[0].id.clone());
    let cover = jf.cover(&cov_id, 400).await?;
    let cover = cover.context("no cover art for first album");
    println!("cover ok: {} bytes", cover?.len());

    // --- download one track (smallest known size, under the cap) ---
    let cap = cfg.max_track_mb * 1_048_576;
    let small = tracks
        .iter()
        .filter(|x| x.size_bytes.is_some_and(|s| s < cap))
        .min_by_key(|x| x.size_bytes.unwrap_or(u64::MAX))
        .cloned()
        .or_else(|| {
            found
                .iter()
                .filter(|x| x.size_bytes.is_some_and(|s| s < cap))
                .min_by_key(|x| x.size_bytes.unwrap_or(u64::MAX))
                .cloned()
        });
    let Some(small) = small else {
        println!("SKIP: no track under the {cap} byte cap in this album/search");
        return Ok(());
    };
    let data = jf.audio(&small.id).await?;
    assert!(
        data.len() > 50_000,
        "audio stream suspiciously small: {} bytes",
        data.len()
    );
    if let Some(sz) = small.size_bytes {
        assert!(
            (data.len() as i64 - sz as i64).abs() < (sz as f64 * 0.1) as i64,
            "streamed {} bytes but metadata says {sz}",
            data.len()
        );
    }
    println!("audio ok: {} bytes for {:?}", data.len(), small.title);

    // --- size cap is enforced: a track over the cap must be refused ---
    if let Some(big) = tracks
        .iter()
        .find(|x| x.size_bytes.is_some_and(|s| s > cap))
    {
        let err = jf.audio(&big.id).await.unwrap_err();
        assert!(err.to_string().contains("over the configured limit"));
        println!(
            "cap ok: refused {:?} ({:?} bytes)",
            big.title, big.size_bytes
        );
    }

    // --- cache: identical repeat within TTL ---
    let a1b = jf.albums(0, 5, None).await?;
    assert_eq!(a1, a1b, "cached browse result differs");
    Ok(())
}
