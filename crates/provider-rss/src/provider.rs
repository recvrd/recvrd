//! The RSS music provider: feed management, the provider-neutral
//! music API, enclosure downloads and cover fetches.
//!
//! One `RssProvider` owns the feed list and the episode index. The
//! daemon shares it between the music API, the download manager
//! and the cover cache, so all three see the same episodes.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use common_structs::{MediaKind, ProviderId, TrackKey, TrackMetadata, TrackSource};
use download_manager::{DownloadError, TrackDownloader};
use recvrd_api::{
    MusicApi, Playlist, PlaylistEditError, RssFeed, SearchResults, Track, TrackDetail,
};
use recvrd_core::{CoverFetcher, Track as CoreTrack};
use reqwest::header::{CONTENT_TYPE, ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED};

use crate::{
    feed::{Feed, episode_id, feed_id, parse_feed},
    store::{RssStore, StoredEpisode, StoredFeed, StoredFormat},
};

/// Largest feed body the provider accepts.
const MAX_FEED_BYTES: usize = 10 * 1024 * 1024;
/// Largest cover image the fetcher accepts.
const MAX_COVER_BYTES: usize = 5 * 1024 * 1024;
/// Smallest cover image the fetcher accepts.
const MIN_COVER_BYTES: usize = 1024;

/// The outcome of a feed fetch.
enum FetchOutcome {
    /// The feed did not change since the last fetch.
    NotModified,
    /// The feed body, with its new conditional GET state.
    Fetched {
        feed: Feed,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

/// The RSS provider. Feeds live in the store file; episodes live
/// in memory and in the store, keyed by their track ID.
pub struct RssProvider {
    client: reqwest::Client,
    store_path: PathBuf,
    state: Arc<RwLock<RssStore>>,
}

impl RssProvider {
    /// Load the provider from its store file. A missing or corrupt
    /// file starts empty.
    pub fn new(store_path: PathBuf) -> Self {
        let state = RssStore::load(&store_path);
        let loaded_empty = state.feeds.is_empty() && state.episodes.is_empty();
        if loaded_empty && store_path.exists() {
            log::warn!(
                "RSS store {} is unreadable; starting with no feeds",
                store_path.display()
            );
        }
        Self {
            client: reqwest::Client::builder()
                .user_agent(concat!("recvrd/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            store_path,
            state: Arc::new(RwLock::new(state)),
        }
    }

    /// The stored feeds, as API DTOs.
    pub fn feeds(&self) -> Vec<RssFeed> {
        let state = self.state.read().unwrap();
        state.feeds.iter().map(feed_dto(&state)).collect()
    }

    /// Look up one stored episode by its track key.
    pub fn episode(&self, key: &TrackKey) -> Option<StoredEpisode> {
        let state = self.state.read().unwrap();
        state
            .episodes
            .iter()
            .find(|episode| episode.track_id == key.id)
            .cloned()
    }

    /// Add a feed URL and fetch it once. Adding a URL twice
    /// returns the existing feed.
    pub async fn add_feed(&self, url: &str) -> Result<RssFeed, String> {
        let url = validate_feed_url(url)?;
        {
            let state = self.state.read().unwrap();
            if let Some(found) = state.feeds.iter().find(|feed| feed.url == url) {
                return Ok(feed_dto(&state)(found));
            }
        }
        let outcome = self.fetch(&url, None, None).await?;
        let fetched = match outcome {
            FetchOutcome::Fetched {
                feed,
                etag,
                last_modified,
            } => (feed, etag, last_modified),
            FetchOutcome::NotModified => {
                return Err("feed did not change".to_string());
            }
        };
        let (feed, etag, last_modified) = fetched;
        let dto = {
            let mut state = self.state.write().unwrap();
            apply_feed(&mut state, &url, &feed, etag, last_modified, now_unix());
            let found = state.feeds.iter().find(|feed| feed.url == url).unwrap();
            let dto = feed_dto(&state)(found);
            persist(&self.store_path, &state);
            dto
        };
        Ok(dto)
    }

    /// True when a feed with this ID is stored.
    pub fn has_feed(&self, id: &str) -> bool {
        let state = self.state.read().unwrap();
        state.feeds.iter().any(|feed| feed_id(&feed.url) == id)
    }

    /// Remove a feed and its episodes. False when the feed is unknown.
    pub fn remove_feed(&self, id: &str) -> bool {
        let mut state = self.state.write().unwrap();
        let Some(index) = state.feeds.iter().position(|feed| feed_id(&feed.url) == id) else {
            return false;
        };
        let url = state.feeds.remove(index).url;
        state.episodes.retain(|episode| episode.feed_url != url);
        persist(&self.store_path, &state);
        true
    }

    /// Refresh one feed with a conditional GET. A 304 response
    /// leaves the episodes untouched.
    pub async fn refresh_feed(&self, id: &str) -> Result<RssFeed, String> {
        let (url, etag, last_modified) = {
            let state = self.state.read().unwrap();
            let Some(feed) = state.feeds.iter().find(|feed| feed_id(&feed.url) == id) else {
                return Err(format!("feed {id} not found"));
            };
            (
                feed.url.clone(),
                feed.etag.clone(),
                feed.last_modified.clone(),
            )
        };
        match self
            .fetch(&url, etag.as_deref(), last_modified.as_deref())
            .await?
        {
            FetchOutcome::NotModified => {
                let mut state = self.state.write().unwrap();
                if let Some(feed) = state.feeds.iter_mut().find(|feed| feed.url == url) {
                    feed.last_fetched = Some(now_unix());
                }
                let dto = state
                    .feeds
                    .iter()
                    .find(|feed| feed.url == url)
                    .map(feed_dto(&state))
                    .unwrap();
                persist(&self.store_path, &state);
                Ok(dto)
            }
            FetchOutcome::Fetched {
                feed,
                etag,
                last_modified,
            } => {
                let mut state = self.state.write().unwrap();
                apply_feed(&mut state, &url, &feed, etag, last_modified, now_unix());
                let dto = state
                    .feeds
                    .iter()
                    .find(|feed| feed.url == url)
                    .map(feed_dto(&state))
                    .unwrap();
                persist(&self.store_path, &state);
                Ok(dto)
            }
        }
    }

    /// Refresh every feed. One feed failure does not stop the rest.
    pub async fn refresh_all(&self) -> Vec<(String, Result<RssFeed, String>)> {
        let ids: Vec<String> = {
            let state = self.state.read().unwrap();
            state.feeds.iter().map(|feed| feed_id(&feed.url)).collect()
        };
        let mut results = Vec::new();
        for id in ids {
            let result = self.refresh_feed(&id).await;
            results.push((id, result));
        }
        results
    }

    /// Fetch a feed, with conditional GET headers when the caller
    /// has stored state for it.
    async fn fetch(
        &self,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<FetchOutcome, String> {
        let mut request = self.client.get(url);
        if let Some(etag) = etag {
            request = request.header(IF_NONE_MATCH, etag);
        }
        if let Some(last_modified) = last_modified {
            request = request.header(IF_MODIFIED_SINCE, last_modified);
        }
        let response = request
            .send()
            .await
            .map_err(|error| format!("could not fetch feed {url}: {error}"))?;
        if response.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(FetchOutcome::NotModified);
        }
        if !response.status().is_success() {
            return Err(format!("feed {url} returned status {}", response.status()));
        }
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let last_modified = response
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let bytes = read_body_limited(response, MAX_FEED_BYTES)
            .await
            .map_err(|error| format!("could not read feed {url}: {error}"))?;
        let feed = parse_feed(&bytes)?;
        Ok(FetchOutcome::Fetched {
            feed,
            etag,
            last_modified,
        })
    }

    /// The cover URL for an episode: its own image first, then the
    /// feed image.
    fn cover_url(&self, episode: &StoredEpisode) -> Option<String> {
        if let Some(url) = &episode.cover_url {
            return Some(url.clone());
        }
        let state = self.state.read().unwrap();
        state
            .feeds
            .iter()
            .find(|feed| feed.url == episode.feed_url)
            .and_then(|feed| feed_image(&state, &feed.url))
    }
}

/// Read a response body without allocating more than `max_bytes`.
async fn read_body_limited(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(format!("response is larger than {max_bytes} bytes"));
    }
    let mut response = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("response is larger than {max_bytes} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Check that a feed URL is an HTTP(S) URL with a host.
fn validate_feed_url(url: &str) -> Result<String, String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| format!("invalid feed URL {url}"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(format!("feed URL {url} must use http or https"));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(format!("feed URL {url} has no host"));
    }
    Ok(parsed.to_string())
}

/// The current Unix time in seconds.
fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Save the store and log instead of failing the caller: a feed
/// change already happened in memory, so a bad store file must not
/// undo it.
fn persist(path: &Path, state: &RssStore) {
    if let Err(error) = state.save(path) {
        log::warn!("could not save RSS store {}: {error}", path.display());
    }
}

/// The feed image URL from the stored episodes of one feed.
fn feed_image(state: &RssStore, feed_url: &str) -> Option<String> {
    state
        .episodes
        .iter()
        .find(|episode| episode.feed_url == feed_url)
        .and_then(|episode| episode.cover_url.clone())
}

/// Replace the episodes of one feed with a fresh fetch. Episodes
/// keep their stable track IDs, so a refresh never duplicates one.
fn apply_feed(
    state: &mut RssStore,
    url: &str,
    feed: &Feed,
    etag: Option<String>,
    last_modified: Option<String>,
    now: u64,
) {
    let title = if feed.title.is_empty() {
        url.to_string()
    } else {
        feed.title.clone()
    };
    let album = title.clone();
    state.episodes.retain(|episode| episode.feed_url != url);
    let mut skipped = 0;
    for episode in &feed.episodes {
        let mut enclosure_url = episode.enclosure_url.clone();
        let mut enclosure_type = episode.enclosure_type.clone();
        let mut enclosure_length = episode.enclosure_length;
        let mut alternates = Vec::new();
        if episode.extension().is_none()
            && let Some(first) = episode
                .alternates
                .iter()
                .find(|alternate| alternate.extension().is_some())
                .cloned()
        {
            enclosure_url = first.url;
            enclosure_type = first.mime;
            enclosure_length = first.length;
        }
        let extension = common_structs::extension_for_source(
            (!enclosure_type.is_empty()).then_some(enclosure_type.as_str()),
            &enclosure_url,
        );
        let Some(extension) = extension else {
            skipped += 1;
            continue;
        };
        for alternate in &episode.alternates {
            if alternate.url == enclosure_url || alternate.extension().is_none() {
                continue;
            }
            alternates.push(StoredFormat {
                url: alternate.url.clone(),
                mime: alternate.mime.clone(),
                length: alternate.length,
                title: alternate.title.clone(),
                bitrate: alternate.bitrate,
                height: alternate.height,
                codecs: alternate.codecs.clone(),
            });
        }
        state.episodes.push(StoredEpisode {
            feed_url: url.to_string(),
            guid: episode.identity.clone(),
            track_id: episode_id(&episode.identity),
            title: episode.title.clone(),
            artist: episode.author.clone(),
            album: album.clone(),
            duration: episode.duration.clone(),
            enclosure_url,
            enclosure_type,
            enclosure_length,
            extension: extension.to_string(),
            alternates,
            cover_url: episode.cover_url.clone().or(feed.image_url.clone()),
        });
    }
    if skipped > 0 {
        log::warn!("feed {url} has {skipped} episodes without a supported media enclosure");
    }
    match state.feeds.iter_mut().find(|stored| stored.url == url) {
        Some(stored) => {
            stored.etag = etag;
            stored.last_modified = last_modified;
            stored.title = title;
            stored.last_fetched = Some(now);
        }
        None => state.feeds.push(StoredFeed {
            url: url.to_string(),
            etag,
            last_modified,
            title,
            last_fetched: Some(now),
        }),
    }
}

/// Build the API DTO for one stored feed.
fn feed_dto(state: &RssStore) -> impl Fn(&StoredFeed) -> RssFeed + '_ {
    move |feed| RssFeed {
        id: feed_id(&feed.url),
        url: feed.url.clone(),
        title: feed.title.clone(),
        episode_count: state
            .episodes
            .iter()
            .filter(|episode| episode.feed_url == feed.url)
            .count(),
        last_fetched: feed.last_fetched,
    }
}

/// Build the API track for one stored episode.
fn track_dto(episode: &StoredEpisode) -> Track {
    let default_mime = if episode.enclosure_type.is_empty() {
        mime_for_extension(&episode.extension)
    } else {
        Some(episode.enclosure_type.clone())
    };
    let default_source = TrackSource {
        url: episode.enclosure_url.clone(),
        mime: default_mime.clone(),
        length: episode.enclosure_length,
        seekable: episode.enclosure_length.is_some(),
        kind: kind_for(default_mime.as_deref(), &episode.enclosure_url),
    };
    let mut formats = Vec::new();
    if !episode.alternates.is_empty() {
        let mut audio_count = 0usize;
        let mut video_count = 0usize;
        let mut push = |source: TrackSource,
                        label: Option<&str>,
                        bitrate: Option<u32>,
                        height: Option<u32>,
                        codecs: Option<String>| {
            let ordinal = match source.kind {
                MediaKind::Audio => {
                    let value = audio_count;
                    audio_count += 1;
                    value
                }
                MediaKind::Video => {
                    let value = video_count;
                    video_count += 1;
                    value
                }
            };
            let mime = source.mime.as_deref();
            formats.push(common_structs::MediaFormat {
                id: common_structs::media_format_id(source.kind, ordinal, height),
                label: label
                    .filter(|value| !value.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| common_structs::media_format_label(source.kind, mime)),
                source,
                bitrate,
                height,
                codecs,
            });
        };
        push(default_source.clone(), None, None, None, None);
        for alternate in &episode.alternates {
            let mime = if alternate.mime.is_empty() {
                alternate
                    .url
                    .split(['?', '#'])
                    .next()
                    .and_then(|path| path.rsplit('.').next())
                    .map(str::to_ascii_lowercase)
                    .and_then(|suffix| mime_for_extension(&suffix))
            } else {
                Some(alternate.mime.clone())
            };
            let source = TrackSource {
                url: alternate.url.clone(),
                mime,
                length: alternate.length,
                seekable: alternate.length.is_some(),
                kind: kind_for(
                    (!alternate.mime.is_empty()).then_some(alternate.mime.as_str()),
                    &alternate.url,
                ),
            };
            push(
                source,
                alternate.title.as_deref(),
                alternate.bitrate,
                alternate.height,
                alternate.codecs.clone(),
            );
        }
    }
    let formats = if formats.len() > 1 {
        formats
    } else {
        Vec::new()
    };
    Track {
        provider: ProviderId::Rss,
        track_id: episode.track_id.clone(),
        title: episode.title.clone(),
        artist: episode.artist.clone(),
        album: episode.album.clone(),
        duration: episode.duration.clone(),
        source: Some(Box::new(default_source)),
        formats,
        metadata: Some(Box::new(TrackMetadata {
            image_url: episode.cover_url.clone(),
            channel_title: Some(episode.album.clone()),
            feed_url: Some(episode.feed_url.clone()),
            ..Default::default()
        })),
        cached: false,
        liked: None,
    }
}

/// Return the media kind from the MIME type or extension.
fn kind_for(mime: Option<&str>, url: &str) -> MediaKind {
    if mime.is_some_and(|mime| mime.trim().to_ascii_lowercase().starts_with("video/")) {
        return MediaKind::Video;
    }
    if mime.is_none() {
        let suffix = url
            .split(['?', '#'])
            .next()
            .and_then(|path| path.rsplit('.').next())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(suffix.as_str(), "mp4" | "m4v" | "webm") {
            return MediaKind::Video;
        }
    }
    MediaKind::Audio
}

/// The MIME type for a stored enclosure extension.
fn mime_for_extension(extension: &str) -> Option<String> {
    let mime = match extension {
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => return None,
    };
    Some(mime.to_string())
}

fn check_provider(provider: ProviderId) -> Result<(), String> {
    if provider == ProviderId::Rss {
        Ok(())
    } else {
        Err(format!(
            "provider {provider} is not available; RSS is the only provider for this implementation"
        ))
    }
}

fn edit_unsupported(action: &str) -> PlaylistEditError {
    PlaylistEditError::Invalid(format!(
        "RSS feeds are read-only; {action} is not supported"
    ))
}

#[async_trait]
impl MusicApi for RssProvider {
    async fn playlists(&self, provider: ProviderId) -> Result<Vec<Playlist>, String> {
        check_provider(provider)?;
        let state = self.state.read().unwrap();
        Ok(state
            .feeds
            .iter()
            .map(|feed| Playlist {
                id: feed_id(&feed.url),
                name: feed.title.clone(),
                subtitle: feed.url.clone(),
                ..Default::default()
            })
            .collect())
    }

    async fn playlist(&self, provider: ProviderId, id: &str) -> Result<Vec<Track>, String> {
        check_provider(provider)?;
        let state = self.state.read().unwrap();
        let Some(feed) = state.feeds.iter().find(|feed| feed_id(&feed.url) == id) else {
            return Err(format!("feed {id} not found"));
        };
        let url = feed.url.clone();
        Ok(state
            .episodes
            .iter()
            .filter(|episode| episode.feed_url == url)
            .map(track_dto)
            .collect())
    }

    async fn track_detail(&self, provider: ProviderId, id: &str) -> Result<TrackDetail, String> {
        check_provider(provider)?;
        let state = self.state.read().unwrap();
        let episode = state
            .episodes
            .iter()
            .find(|episode| episode.track_id == id)
            .ok_or_else(|| format!("RSS track {id} not found"))?;
        Ok(TrackDetail {
            track: track_dto(episode),
            description: None,
        })
    }

    async fn search(&self, provider: ProviderId, query: &str) -> Result<SearchResults, String> {
        check_provider(provider)?;
        let query = query.to_lowercase();
        let state = self.state.read().unwrap();
        let tracks: Vec<Track> = state
            .episodes
            .iter()
            .filter(|episode| {
                episode.title.to_lowercase().contains(&query)
                    || episode.artist.to_lowercase().contains(&query)
                    || episode.album.to_lowercase().contains(&query)
            })
            .map(track_dto)
            .collect();
        Ok(SearchResults {
            tracks,
            playlists: Vec::new(),
        })
    }

    async fn create_playlist(
        &self,
        _request: &recvrd_api::CreatePlaylistRequest,
    ) -> Result<Playlist, PlaylistEditError> {
        Err(edit_unsupported("creating playlists"))
    }

    async fn update_playlist(
        &self,
        _id: &str,
        _request: &recvrd_api::UpdatePlaylistRequest,
    ) -> Result<Playlist, PlaylistEditError> {
        Err(edit_unsupported("renaming playlists"))
    }

    async fn delete_playlist(&self, _id: &str) -> Result<(), PlaylistEditError> {
        Err(edit_unsupported("deleting playlists"))
    }

    async fn add_playlist_tracks(
        &self,
        _id: &str,
        _track_ids: &[String],
    ) -> Result<Vec<Track>, PlaylistEditError> {
        Err(edit_unsupported("adding tracks"))
    }

    async fn remove_playlist_tracks(
        &self,
        _id: &str,
        _indices: &[usize],
    ) -> Result<Vec<Track>, PlaylistEditError> {
        Err(edit_unsupported("removing tracks"))
    }

    async fn move_playlist_track(
        &self,
        _id: &str,
        _from: usize,
        _to: usize,
    ) -> Result<Vec<Track>, PlaylistEditError> {
        Err(edit_unsupported("moving tracks"))
    }
}

#[async_trait]
impl TrackDownloader for RssProvider {
    async fn download(
        &self,
        track: &CoreTrack,
        output: &Path,
        progress: &(dyn Fn(usize) + Send + Sync),
    ) -> Result<(), DownloadError> {
        let key = track.key();
        let url = track
            .source
            .as_ref()
            .map(|source| source.url.clone())
            .or_else(|| self.episode(&key).map(|episode| episode.enclosure_url))
            .ok_or_else(|| DownloadError::BackendFailed(format!("unknown RSS track {key}")))?;
        let mut response = self.client.get(&url).send().await.map_err(|error| {
            DownloadError::BackendFailed(format!("could not fetch enclosure {url}: {error}"))
        })?;
        if !response.status().is_success() {
            return Err(DownloadError::BackendFailed(format!(
                "enclosure {url} returned status {}",
                response.status()
            )));
        }
        let total = response.content_length().unwrap_or(0);
        let mut file = tokio::fs::File::create(output).await?;
        progress(0);
        let mut last_percent = Some(0u64);
        let mut downloaded: u64 = 0;
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    use tokio::io::AsyncWriteExt;
                    file.write_all(&chunk).await?;
                    downloaded += chunk.len() as u64;
                    if let Some(percent) = downloaded.saturating_mul(100).checked_div(total) {
                        let percent = percent.min(100);
                        if last_percent != Some(percent) {
                            last_percent = Some(percent);
                            progress(percent as usize);
                        }
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    return Err(DownloadError::BackendFailed(format!(
                        "could not read enclosure {url}: {error}"
                    )));
                }
            }
        }
        use tokio::io::AsyncWriteExt;
        file.flush().await?;
        progress(100);
        Ok(())
    }

    fn audio_extension(&self, track: &CoreTrack) -> String {
        track
            .source
            .as_deref()
            .and_then(TrackSource::extension)
            .map(str::to_string)
            .or_else(|| self.episode(&track.key()).map(|episode| episode.extension))
            .unwrap_or_else(|| "mp3".to_string())
    }
}

#[async_trait]
impl CoverFetcher for RssProvider {
    async fn fetch(&self, key: &TrackKey) -> Option<Vec<u8>> {
        let episode = self.episode(key)?;
        let url = self.cover_url(&episode)?;
        let Ok(response) = self.client.get(&url).send().await else {
            return None;
        };
        if !response.status().is_success() {
            return None;
        }
        let image = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("image/"));
        if !image {
            return None;
        }
        let Ok(bytes) = read_body_limited(response, MAX_COVER_BYTES).await else {
            return None;
        };
        (bytes.len() >= MIN_COVER_BYTES).then_some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::parse_feed;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const RSS: &str = include_str!("../fixtures/rss.xml");

    fn provider() -> (RssProvider, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("rss-feeds.json");
        (RssProvider::new(path), dir)
    }

    fn stored_episode() -> StoredEpisode {
        StoredEpisode {
            feed_url: "https://example.com/feed.xml".to_string(),
            guid: "episode-guid-1".to_string(),
            track_id: episode_id("episode-guid-1"),
            title: "First Song".to_string(),
            artist: "The Testers".to_string(),
            album: "Test Tones".to_string(),
            duration: "4:05".to_string(),
            enclosure_url: "https://example.com/ep1.mp3".to_string(),
            enclosure_type: "audio/mpeg".to_string(),
            enclosure_length: Some(1024),
            extension: "mp3".to_string(),
            alternates: Vec::new(),
            cover_url: None,
        }
    }

    #[test]
    fn track_dto_carries_the_enclosure_source() {
        let episode = stored_episode();
        let track = track_dto(&episode);
        let source = track.source.unwrap();
        assert_eq!(source.url, episode.enclosure_url);
        assert_eq!(source.mime.as_deref(), Some("audio/mpeg"));
        assert_eq!(source.length, Some(1024));
        assert!(source.seekable);
        assert_eq!(source.kind, MediaKind::Audio);
        assert!(track.formats.is_empty());
        assert_eq!(
            track.metadata.unwrap().feed_url.as_deref(),
            Some("https://example.com/feed.xml")
        );
    }

    #[test]
    fn track_dto_exposes_audio_and_video_formats() {
        let mut episode = stored_episode();
        episode.alternates.push(StoredFormat {
            url: "https://example.com/ep1.mp4".to_string(),
            mime: "video/mp4".to_string(),
            length: Some(4096),
            title: Some("Full HD Video".to_string()),
            bitrate: Some(2_190_000),
            height: Some(1080),
            codecs: Some("avc1.640028,mp4a.40.2".to_string()),
        });
        let track = track_dto(&episode);
        let source = track.source.unwrap();
        assert_eq!(source.url, "https://example.com/ep1.mp3");
        assert_eq!(track.formats.len(), 2);
        assert_eq!(track.formats[0].id, "audio");
        assert_eq!(track.formats[0].label, "Audio (MP3)");
        assert_eq!(track.formats[0].source.kind, MediaKind::Audio);
        assert_eq!(track.formats[1].id, "video-1080p");
        assert_eq!(track.formats[1].label, "Full HD Video");
        assert_eq!(track.formats[1].source.kind, MediaKind::Video);
        assert_eq!(track.formats[1].source.mime.as_deref(), Some("video/mp4"));
        assert_eq!(track.formats[1].height, Some(1080));
        assert_eq!(track.formats[1].bitrate, Some(2_190_000));
        assert_eq!(
            track.formats[1].codecs.as_deref(),
            Some("avc1.640028,mp4a.40.2")
        );
    }

    #[test]
    fn selected_video_source_uses_the_video_extension() {
        let mut episode = stored_episode();
        episode.alternates.push(StoredFormat {
            url: "https://example.com/ep1.mp4".to_string(),
            mime: "video/mp4".to_string(),
            length: Some(4096),
            ..Default::default()
        });
        let track = core_track(&episode);
        let (provider, _dir) = provider();
        let video = TrackSource {
            url: "https://example.com/ep1.mp4".to_string(),
            mime: Some("video/mp4".to_string()),
            length: Some(4096),
            seekable: true,
            kind: MediaKind::Video,
        };
        let video_track = CoreTrack {
            source: Some(Box::new(video)),
            ..track
        };
        assert_eq!(provider.audio_extension(&video_track), "mp4");
    }

    /// Build the core track for one stored episode.
    fn core_track(episode: &StoredEpisode) -> CoreTrack {
        CoreTrack {
            provider: ProviderId::Rss,
            track_id: episode.track_id.clone(),
            title: episode.title.clone(),
            author: episode.artist.clone(),
            album: episode.album.clone(),
            duration: episode.duration.clone(),
            ..Default::default()
        }
    }

    /// A tiny HTTP server for tests. It answers each request with
    /// the handler result, and records the request headers.
    type RecordedRequests = Arc<std::sync::Mutex<Vec<(String, Vec<(String, String)>)>>>;

    struct FixtureServer {
        url: String,
        requests: RecordedRequests,
    }

    impl FixtureServer {
        async fn start(
            handler: impl Fn(String, Vec<(String, String)>) -> (u16, Vec<(String, String)>, Vec<u8>)
            + Send
            + Sync
            + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded = requests.clone();
            let handler = Arc::new(handler);
            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    let handler = handler.clone();
                    let recorded = recorded.clone();
                    tokio::spawn(async move {
                        let mut buffer = [0u8; 8192];
                        let Ok(read) = stream.read(&mut buffer).await else {
                            return;
                        };
                        let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
                        let mut lines = text.lines();
                        let path = lines
                            .next()
                            .unwrap_or("")
                            .split(' ')
                            .nth(1)
                            .unwrap_or("")
                            .to_string();
                        let headers = lines
                            .take_while(|line| !line.is_empty())
                            .filter_map(|line| line.split_once(": "))
                            .map(|(key, value)| (key.to_string(), value.to_string()))
                            .collect::<Vec<_>>();
                        let (status, extra, body) = handler(path.clone(), headers.clone());
                        recorded.lock().unwrap().push((path, headers));
                        let mut response = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
                            body.len()
                        );
                        for (key, value) in extra {
                            response.push_str(&format!("{key}: {value}\r\n"));
                        }
                        response.push_str("\r\n");
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.write_all(&body).await;
                    });
                }
            });
            Self { url, requests }
        }

        fn header(&self, name: &str) -> Option<String> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .flat_map(|(_, headers)| headers.iter())
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn validates_feed_urls() {
        assert!(validate_feed_url("https://example.com/feed.xml").is_ok());
        assert!(validate_feed_url("http://example.com/feed.xml").is_ok());
        assert!(validate_feed_url("ftp://example.com/feed.xml").is_err());
        assert!(validate_feed_url("not a url").is_err());
        assert!(validate_feed_url("https://").is_err());
    }

    #[test]
    fn apply_feed_replaces_episodes_without_duplicates() {
        let (_provider, _dir) = provider();
        let mut store = RssStore::default();
        let feed = parse_feed(RSS.as_bytes()).unwrap();
        apply_feed(
            &mut store,
            "https://example.com/feed.xml",
            &feed,
            None,
            None,
            100,
        );
        assert_eq!(store.episodes.len(), 2);
        apply_feed(
            &mut store,
            "https://example.com/feed.xml",
            &feed,
            None,
            None,
            200,
        );
        assert_eq!(store.episodes.len(), 2);
        assert_eq!(store.feeds.len(), 1);
        assert_eq!(store.feeds[0].last_fetched, Some(200));
    }

    #[test]
    fn apply_feed_skips_unsupported_enclosures() {
        let mut store = RssStore::default();
        let feed = parse_feed(
            br#"<?xml version="1.0"?><rss version="2.0"><channel><title>F</title>
            <item><title>Wave</title><guid>g1</guid>
            <enclosure url="https://example.com/a.wav" type="audio/wav" length="1"/></item>
            </channel></rss>"#,
        )
        .unwrap();
        apply_feed(
            &mut store,
            "https://example.com/feed.xml",
            &feed,
            None,
            None,
            1,
        );
        assert!(store.episodes.is_empty());
        assert_eq!(store.feeds.len(), 1);
    }

    #[tokio::test]
    async fn add_feed_fetches_and_indexes_episodes() {
        let server = FixtureServer::start(|_, _| {
            (
                200,
                vec![("ETag".to_string(), "\"v1\"".to_string())],
                RSS.as_bytes().to_vec(),
            )
        })
        .await;
        let (provider, _dir) = provider();
        let feed = provider
            .add_feed(&format!("{}/feed.xml", server.url))
            .await
            .unwrap();
        assert_eq!(feed.title, "Test Tones");
        assert_eq!(feed.episode_count, 2);
        assert_eq!(feed.last_fetched, Some(now_unix()));

        let tracks = provider.playlist(ProviderId::Rss, &feed.id).await.unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].provider, ProviderId::Rss);
        assert_eq!(tracks[0].title, "First Song");

        let found = provider.search(ProviderId::Rss, "second").await.unwrap();
        assert_eq!(found.tracks.len(), 1);
        assert_eq!(found.tracks[0].title, "Second Song & More");
    }

    #[tokio::test]
    async fn add_feed_twice_returns_the_same_feed() {
        let server = FixtureServer::start(|_, _| (200, vec![], RSS.as_bytes().to_vec())).await;
        let (provider, _dir) = provider();
        let url = format!("{}/feed.xml", server.url);
        let first = provider.add_feed(&url).await.unwrap();
        let second = provider.add_feed(&url).await.unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(provider.feeds().len(), 1);
    }

    #[tokio::test]
    async fn add_feed_exposes_alternate_video_format() {
        let xml = r#"<?xml version="1.0"?>
            <rss version="2.0" xmlns:podcast="https://podcastindex.org/namespace/1.0">
            <channel><title>Video Show</title>
            <item><title>Episode</title><guid>g1</guid>
              <enclosure url="https://example.com/ep.mp3" type="audio/mpeg" length="123"/>
              <podcast:alternateEnclosure type="video/mp4" title="Full HD Video" length="456" bitrate="2190000" height="1080">
                <podcast:source uri="https://example.com/ep.mp4"/>
              </podcast:alternateEnclosure>
            </item>
            </channel></rss>"#;
        let server = FixtureServer::start(move |_, _| (200, vec![], xml.as_bytes().to_vec())).await;
        let (provider, _dir) = provider();
        let feed = provider
            .add_feed(&format!("{}/feed.xml", server.url))
            .await
            .unwrap();
        let tracks = provider.playlist(ProviderId::Rss, &feed.id).await.unwrap();
        assert_eq!(tracks.len(), 1);
        let track = &tracks[0];
        assert_eq!(
            track.source.as_deref().unwrap().url,
            "https://example.com/ep.mp3"
        );
        assert_eq!(track.formats.len(), 2);
        assert_eq!(track.formats[0].id, "audio");
        assert_eq!(track.formats[1].id, "video-1080p");
        assert_eq!(track.formats[1].label, "Full HD Video");
        assert_eq!(track.formats[1].height, Some(1080));
        assert_eq!(track.formats[1].bitrate, Some(2_190_000));
        assert_eq!(track.formats[1].source.kind, MediaKind::Video);
    }

    #[tokio::test]
    async fn refresh_uses_conditional_get_and_keeps_episodes() {
        let server = FixtureServer::start(|_, _| {
            (
                200,
                vec![("ETag".to_string(), "\"v1\"".to_string())],
                RSS.as_bytes().to_vec(),
            )
        })
        .await;
        let (provider, _dir) = provider();
        let url = format!("{}/feed.xml", server.url);
        let feed = provider.add_feed(&url).await.unwrap();
        let refreshed = provider.refresh_feed(&feed.id).await.unwrap();
        assert_eq!(refreshed.episode_count, 2);
        assert_eq!(provider.feeds().len(), 1);
        // The refresh request carried the ETag the first fetch stored.
        assert_eq!(server.header("if-none-match").as_deref(), Some("\"v1\""));
    }

    #[tokio::test]
    async fn refresh_with_304_keeps_the_index() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        let server = FixtureServer::start(move |_, _| {
            let call = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call == 0 {
                (
                    200,
                    vec![("ETag".to_string(), "\"v1\"".to_string())],
                    RSS.as_bytes().to_vec(),
                )
            } else {
                (304, vec![], vec![])
            }
        })
        .await;
        let (provider, _dir) = provider();
        let url = format!("{}/feed.xml", server.url);
        let feed = provider.add_feed(&url).await.unwrap();
        let refreshed = provider.refresh_feed(&feed.id).await.unwrap();
        assert_eq!(refreshed.episode_count, 2);
        let tracks = provider.playlist(ProviderId::Rss, &feed.id).await.unwrap();
        assert_eq!(tracks.len(), 2);
    }

    #[tokio::test]
    async fn remove_feed_drops_its_episodes() {
        let server = FixtureServer::start(|_, _| (200, vec![], RSS.as_bytes().to_vec())).await;
        let (provider, _dir) = provider();
        let feed = provider
            .add_feed(&format!("{}/feed.xml", server.url))
            .await
            .unwrap();
        assert!(provider.remove_feed(&feed.id));
        assert!(!provider.remove_feed(&feed.id));
        assert!(provider.feeds().is_empty());
        assert!(provider.playlist(ProviderId::Rss, &feed.id).await.is_err());
    }

    #[tokio::test]
    async fn add_feed_rejects_a_body_over_the_limit() {
        let server = FixtureServer::start(|_, _| {
            (
                200,
                vec![("Content-Type".to_string(), "application/xml".to_string())],
                vec![b'x'; MAX_FEED_BYTES + 1],
            )
        })
        .await;
        let (provider, _dir) = provider();
        let error = provider
            .add_feed(&format!("{}/feed.xml", server.url))
            .await
            .unwrap_err();
        assert!(error.contains("larger than"), "{error}");
    }

    #[tokio::test]
    async fn cover_fetch_rejects_a_body_over_the_limit() {
        let server = FixtureServer::start(|_, _| {
            (
                200,
                vec![("Content-Type".to_string(), "image/jpeg".to_string())],
                vec![b'x'; MAX_COVER_BYTES + 1],
            )
        })
        .await;
        let (provider, _dir) = provider();
        let mut episode = stored_episode();
        episode.cover_url = Some(format!("{}/cover.jpg", server.url));
        let key = TrackKey::rss(episode.track_id.clone());
        provider.state.write().unwrap().episodes.push(episode);

        assert_eq!(CoverFetcher::fetch(&provider, &key).await, None);
    }

    #[tokio::test]
    async fn download_fetches_the_enclosure_with_progress() {
        let audio = vec![7u8; 1024];
        let sent = audio.clone();
        let server = FixtureServer::start(move |_, _| {
            (
                200,
                vec![("Content-Type".to_string(), "audio/mpeg".to_string())],
                sent.clone(),
            )
        })
        .await;
        let (provider, _dir) = provider();
        {
            let mut state = provider.state.write().unwrap();
            let mut episode = stored_episode();
            episode.enclosure_url = format!("{}/ep1.mp3", server.url);
            state.episodes.push(episode);
        }
        let dir = tempdir().unwrap();
        let output = dir.path().join("out.part");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_clone = seen.clone();
        let track = core_track(&stored_episode());
        provider
            .download(&track, &output, &|percent| {
                seen_clone.lock().unwrap().push(percent);
            })
            .await
            .unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), audio);
        assert_eq!(*seen.lock().unwrap().last().unwrap(), 100);
    }

    #[tokio::test]
    async fn download_uses_the_selected_format_source() {
        let video = b"video-bytes".to_vec();
        let sent = video.clone();
        let server = FixtureServer::start(move |_, _| {
            (
                200,
                vec![("Content-Type".to_string(), "video/mp4".to_string())],
                sent.clone(),
            )
        })
        .await;
        let (provider, _dir) = provider();
        let dir = tempdir().unwrap();
        let output = dir.path().join("out.part");
        let mut track = core_track(&stored_episode());
        track.source = Some(Box::new(TrackSource {
            url: format!("{}/video.mp4", server.url),
            mime: Some("video/mp4".to_string()),
            length: Some(video.len() as u64),
            seekable: true,
            kind: MediaKind::Video,
        }));
        provider.download(&track, &output, &|_| {}).await.unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), video);
        assert_eq!(provider.audio_extension(&track), "mp4");
    }

    #[tokio::test]
    async fn track_detail_returns_the_formats() {
        let (provider, _dir) = provider();
        let mut episode = stored_episode();
        episode.alternates.push(StoredFormat {
            url: "https://example.com/ep1.mp4".to_string(),
            mime: "video/mp4".to_string(),
            length: Some(4096),
            title: Some("Full HD Video".to_string()),
            height: Some(1080),
            ..Default::default()
        });
        let id = episode.track_id.clone();
        provider.state.write().unwrap().episodes.push(episode);
        let detail = provider.track_detail(ProviderId::Rss, &id).await.unwrap();
        assert_eq!(detail.track.formats.len(), 2);
        assert_eq!(detail.track.formats[1].id, "video-1080p");
        assert!(detail.description.is_none());
        assert!(
            provider
                .track_detail(ProviderId::Rss, "0123456789abcdef0123456789abcdef")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn download_of_an_unknown_track_fails() {
        let (provider, _dir) = provider();
        let dir = tempdir().unwrap();
        let track = core_track(&stored_episode());
        let error = provider
            .download(&track, &dir.path().join("out.part"), &|_| {})
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unknown RSS track"));
    }

    #[tokio::test]
    async fn rss_rejects_playlist_edits() {
        let (provider, _dir) = provider();
        let result = provider
            .create_playlist(&recvrd_api::CreatePlaylistRequest {
                title: "Mix".to_string(),
                description: String::new(),
                privacy: recvrd_api::PlaylistPrivacy::Private,
            })
            .await;
        assert!(matches!(result, Err(PlaylistEditError::Invalid(_))));
    }
}
