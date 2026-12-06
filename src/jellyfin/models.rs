//! Jellyfin DTOs (only the fields we use) and the domain models of PLAN.md.

use std::collections::HashMap;
use std::time::Duration;

use serde::Deserialize;

/// 1 tick = 100 ns → 10_000_000 ticks per second.
pub const TICKS_PER_SEC: i64 = 10_000_000;

/// Raw `BaseItemDto` (partial). Unknown fields are ignored.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ItemDto {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub artists: Vec<String>,
    /// Artist id+name pairs (Jellyfin `ArtistItems`), parallel to `artists`.
    #[serde(default)]
    pub artist_items: Vec<NameIdDto>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub album_id: Option<String>,
    #[serde(default)]
    pub run_time_ticks: Option<i64>,
    #[serde(default)]
    pub image_tags: HashMap<String, String>,
    #[serde(default)]
    pub container: Option<String>,
    #[serde(default)]
    pub normalization_gain: Option<f32>,
    #[serde(default)]
    pub media_sources: Vec<MediaSourceDto>,
    #[serde(default)]
    pub recursive_item_count: Option<u64>,
    #[serde(default)]
    pub item_count: Option<u64>,
    #[serde(default)]
    pub song_count: Option<u64>,
    #[serde(default)]
    pub production_year: Option<i64>,
    #[serde(default)]
    pub child_count: Option<u64>,
    /// Entry id inside a playlist (removal works on entries, not item ids).
    #[serde(default)]
    pub playlist_item_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct NameIdDto {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct MediaSourceDto {
    #[serde(default)]
    pub container: Option<String>,
    #[serde(default)]
    pub media_streams: Vec<StreamDto>,
    #[serde(default)]
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct StreamDto {
    #[serde(default)]
    pub codec: Option<String>,
    #[serde(rename = "Type", default)]
    pub stream_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct QueryResult {
    #[serde(default)]
    pub items: Vec<ItemDto>,
    #[serde(default)]
    pub total_record_count: Option<u64>,
    #[serde(default)]
    pub start_index: Option<u64>,
}

/// A single playable audio file.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artists: Vec<String>,
    /// Artist item ids, parallel to `artists` (for library deep links).
    pub artist_ids: Vec<String>,
    pub album: Option<String>,
    /// Album item id (for library deep links).
    pub album_id: Option<String>,
    pub duration: Duration,
    /// Item whose Primary image should be used as cover art (the track itself
    /// or, more commonly, its album).
    pub cover_item_id: Option<String>,
    pub normalization_gain: Option<f32>,
    pub container: Option<String>,
    pub codec: Option<String>,
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Album {
    pub id: String,
    pub title: String,
    pub artists: Vec<String>,
    pub cover_item_id: Option<String>,
    pub track_count: Option<u64>,
    pub year: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub item_count: Option<u64>,
}

/// A track inside a playlist plus its entry id. Jellyfin removes playlist
/// entries by `PlaylistItemId` (entryIds), not by the media item id.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaylistEntry {
    pub track: Track,
    pub entry_id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Artist {
    pub id: String,
    pub name: String,
    pub cover_item_id: Option<String>,
}

/// One page of a browsable collection.
#[derive(Debug, Clone, PartialEq)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub total: u64,
    pub start: u64,
}

fn cover_of(item: &ItemDto) -> Option<String> {
    if item.image_tags.contains_key("Primary") {
        Some(item.id.clone())
    } else {
        // Tracks usually have no own image; the album carries the cover.
        item.album_id.clone()
    }
}

fn ticks_to_duration(t: Option<i64>) -> Duration {
    Duration::from_nanos(t.unwrap_or(0).max(0) as u64 * 100)
}

impl Track {
    pub fn from_dto(item: &ItemDto) -> Self {
        let src = item.media_sources.first();
        let container = item
            .container
            .clone()
            .or_else(|| src.and_then(|s| s.container.clone()));
        let codec = src.and_then(|s| {
            s.media_streams
                .iter()
                .find(|st| st.stream_type.as_deref() == Some("Audio"))
                .and_then(|st| st.codec.as_deref())
                .map(|c| c.to_ascii_lowercase())
        });
        Self {
            id: item.id.clone(),
            title: item.name.clone().unwrap_or_default(),
            artists: item.artists.clone(),
            artist_ids: item.artist_items.iter().map(|a| a.id.clone()).collect(),
            album: item.album.clone(),
            album_id: item.album_id.clone(),
            duration: ticks_to_duration(item.run_time_ticks),
            cover_item_id: cover_of(item),
            normalization_gain: item.normalization_gain,
            container,
            codec,
            size_bytes: src.and_then(|s| s.size),
        }
    }
}

impl Album {
    pub fn from_dto(item: &ItemDto) -> Self {
        Self {
            id: item.id.clone(),
            title: item.name.clone().unwrap_or_default(),
            artists: item.artists.clone(),
            cover_item_id: cover_of(item),
            track_count: item
                .song_count
                .or(item.child_count)
                .or(item.recursive_item_count),
            year: item.production_year,
        }
    }
}

impl Playlist {
    pub fn from_dto(item: &ItemDto) -> Self {
        Self {
            id: item.id.clone(),
            name: item.name.clone().unwrap_or_default(),
            item_count: item.item_count.or(item.recursive_item_count),
        }
    }
}

impl Artist {
    pub fn from_dto(item: &ItemDto) -> Self {
        Self {
            id: item.id.clone(),
            name: item.name.clone().unwrap_or_default(),
            cover_item_id: cover_of(item),
        }
    }
}

impl QueryResult {
    pub fn page<T>(self, map: impl FnMut(&ItemDto) -> T) -> Page<T> {
        let total = self.total_record_count.unwrap_or(0);
        let start = self.start_index.unwrap_or(0);
        Page {
            items: self.items.iter().map(map).collect(),
            total,
            start,
        }
    }

    pub fn items_only<T>(self, map: impl FnMut(&ItemDto) -> T) -> Vec<T> {
        self.items.iter().map(map).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "Id": "0a9c97b0-1234-5678-9abc-def012345678",
        "Name": "Sample Song",
        "Album": "Sample Album",
        "AlbumId": "aaa-111",
        "Artists": ["The Samples", "Feat. X"],
        "RunTimeTicks": 2150000000,
        "ImageTags": {},
        "Container": "flac",
        "NormalizationGain": -9.3,
        "MediaSources": [{
            "Container": "flac",
            "Size": 30000000,
            "MediaStreams": [
                {"Codec": "flac", "Type": "Audio"},
                {"Codec": "mjpeg", "Type": "EmbeddedImage"}
            ]
        }]
    }"#;

    #[test]
    fn track_from_dto_maps_all_fields() {
        let item: ItemDto = serde_json::from_str(SAMPLE).unwrap();
        let t = Track::from_dto(&item);
        assert_eq!(t.title, "Sample Song");
        assert_eq!(t.duration, Duration::from_secs_f64(215.0));
        assert_eq!(t.artists, vec!["The Samples", "Feat. X"]);
        assert_eq!(t.cover_item_id.as_deref(), Some("aaa-111")); // album fallback
        assert_eq!(t.normalization_gain, Some(-9.3));
        assert_eq!(t.container.as_deref(), Some("flac"));
        assert_eq!(t.codec.as_deref(), Some("flac"));
        assert_eq!(t.size_bytes, Some(30_000_000));
    }

    #[test]
    fn own_image_tag_wins_over_album() {
        let item: ItemDto = serde_json::from_str(
            r#"{"Id":"t1","Name":"x","ImageTags":{"Primary":"tag1"}}"#,
        )
        .unwrap();
        assert_eq!(Track::from_dto(&item).cover_item_id.as_deref(), Some("t1"));
    }

    #[test]
    fn missing_fields_default_gracefully() {
        let item: ItemDto = serde_json::from_str(r#"{"Id":"t1"}"#).unwrap();
        let t = Track::from_dto(&item);
        assert_eq!(t.duration, Duration::ZERO);
        assert!(t.artists.is_empty());
        assert!(t.codec.is_none());
    }

    #[test]
    fn query_result_paging() {
        let q: QueryResult = serde_json::from_str(
            r#"{"Items":[{"Id":"a","Name":"A","SongCount":12}],"TotalRecordCount":236,"StartIndex":5}"#,
        )
        .unwrap();
        let p = q.page(Album::from_dto);
        assert_eq!(p.total, 236);
        assert_eq!(p.start, 5);
        assert_eq!(p.items[0].track_count, Some(12));
    }
}
