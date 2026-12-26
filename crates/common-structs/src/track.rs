//! Media source and metadata shared by the core and the API.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// The kind of media a source points to.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum MediaKind {
    /// Audio media.
    #[default]
    Audio,
    /// Video media. Clients render video.
    Video,
}

/// A remote media source for a track.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TrackSource {
    /// The direct media URL.
    pub url: String,
    /// The MIME type reported by the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    /// The media length in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null")]
    pub length: Option<u64>,
    /// True when the source supports seek requests.
    #[serde(default)]
    pub seekable: bool,
    /// The kind of media.
    #[serde(default)]
    pub kind: MediaKind,
}

impl TrackSource {
    /// The cache extension from the MIME type or URL suffix.
    pub fn extension(&self) -> Option<&'static str> {
        extension_for_source(self.mime.as_deref(), &self.url)
    }

    /// True when this source carries video media.
    pub fn is_video(&self) -> bool {
        self.kind == MediaKind::Video
            || self
                .mime
                .as_deref()
                .is_some_and(|mime| mime.trim().to_ascii_lowercase().starts_with("video/"))
    }
}

/// One selectable format for a track.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MediaFormat {
    /// The stable format ID inside one track.
    pub id: String,
    /// The display label for clients.
    pub label: String,
    /// The media source for this format.
    pub source: TrackSource,
    /// The average bit rate in bits per second, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u32>,
    /// The video height in pixels, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// The codec list, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codecs: Option<String>,
}

/// Return the cache extension for one media source.
pub fn extension_for_source(mime: Option<&str>, url: &str) -> Option<&'static str> {
    if let Some(mime) = mime {
        let mime = mime
            .split(';')
            .next()
            .unwrap_or(mime)
            .trim()
            .to_ascii_lowercase();
        let extension = match mime.as_str() {
            "audio/mpeg" | "audio/mp3" => Some("mp3"),
            "audio/mp4" | "audio/x-m4a" | "audio/aac" => Some("m4a"),
            "audio/ogg" | "audio/vorbis" => Some("ogg"),
            "audio/flac" | "audio/x-flac" => Some("flac"),
            "video/mp4" | "video/x-m4v" | "video/m4v" => Some("mp4"),
            "video/webm" => Some("webm"),
            _ => None,
        };
        if extension.is_some() {
            return extension;
        }
    }
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let suffix = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match suffix.as_str() {
        "mp3" => Some("mp3"),
        "m4a" => Some("m4a"),
        "ogg" => Some("ogg"),
        "flac" => Some("flac"),
        "mp4" | "m4v" => Some("mp4"),
        "webm" => Some("webm"),
        _ => None,
    }
}

/// Build a stable format ID for one media kind.
pub fn media_format_id(kind: MediaKind, ordinal: usize, height: Option<u32>) -> String {
    let base = match kind {
        MediaKind::Audio => "audio".to_string(),
        MediaKind::Video => height
            .map(|height| format!("video-{height}p"))
            .unwrap_or_else(|| "video".to_string()),
    };
    if ordinal == 0 {
        base
    } else {
        format!("{base}-{}", ordinal + 1)
    }
}

/// Build a display label for one media format.
pub fn media_format_label(kind: MediaKind, mime: Option<&str>) -> String {
    let mime = mime
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or(value)
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    match mime.as_str() {
        "audio/mpeg" | "audio/mp3" => "Audio (MP3)".to_string(),
        "audio/mp4" | "audio/x-m4a" | "audio/aac" => "Audio (M4A)".to_string(),
        "audio/ogg" | "audio/vorbis" => "Audio (OGG)".to_string(),
        "audio/flac" | "audio/x-flac" => "Audio (FLAC)".to_string(),
        "audio/wav" | "audio/x-wav" => "Audio (WAV)".to_string(),
        "video/mp4" | "video/x-m4v" | "video/m4v" => "Video (MP4)".to_string(),
        "video/webm" => "Video (WebM)".to_string(),
        _ => match kind {
            MediaKind::Audio => "Audio".to_string(),
            MediaKind::Video => "Video".to_string(),
        },
    }
}

/// Provider metadata for a track. Empty fields are omitted from JSON.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TrackMetadata {
    /// The cover image URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    /// The publication time, as an RFC 3339 string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    /// The provider channel ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    /// The provider channel title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_title: Option<String>,
    /// The feed URL for a channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_url: Option<String>,
    /// The website URL for the item or channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website_url: Option<String>,
    /// The episode number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_number: Option<u32>,
    /// The season number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub season_number: Option<u32>,
    /// The publication year.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    /// The genre or category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    /// The track number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_number: Option<u32>,
    /// The disc number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_number: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(mime: Option<&str>, url: &str) -> TrackSource {
        TrackSource {
            url: url.to_string(),
            mime: mime.map(str::to_string),
            length: None,
            seekable: false,
            kind: MediaKind::Audio,
        }
    }

    #[test]
    fn maps_audio_and_video_extensions() {
        assert_eq!(
            source(Some("audio/mpeg"), "https://x/y").extension(),
            Some("mp3")
        );
        assert_eq!(
            source(Some("video/mp4"), "https://x/y").extension(),
            Some("mp4")
        );
        assert_eq!(
            source(Some("video/webm"), "https://x/y").extension(),
            Some("webm")
        );
        assert_eq!(
            source(None, "https://x/y.mp4?token=1").extension(),
            Some("mp4")
        );
        assert_eq!(source(Some("text/plain"), "https://x/y").extension(), None);
    }

    #[test]
    fn builds_stable_format_ids_and_labels() {
        assert_eq!(media_format_id(MediaKind::Audio, 0, None), "audio");
        assert_eq!(media_format_id(MediaKind::Audio, 1, None), "audio-2");
        assert_eq!(
            media_format_id(MediaKind::Video, 0, Some(1080)),
            "video-1080p"
        );
        assert_eq!(
            media_format_label(MediaKind::Audio, Some("audio/mpeg")),
            "Audio (MP3)"
        );
        assert_eq!(
            media_format_label(MediaKind::Video, Some("video/mp4")),
            "Video (MP4)"
        );
        assert_eq!(
            media_format_label(MediaKind::Video, Some("video/x-matroska")),
            "Video"
        );
    }

    #[test]
    fn identifies_video_sources() {
        assert!(!source(Some("audio/mp4"), "https://x/y.m4a").is_video());
        assert!(source(Some("video/mp4"), "https://x/y.mp4").is_video());
        let mut inferred = source(None, "https://x/y.mp4");
        inferred.kind = MediaKind::Video;
        assert!(inferred.is_video());
    }
}
