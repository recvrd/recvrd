use axum::{
    Json, Router,
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
    routing::{delete, get, post, put},
};
use common_structs::{PlaybackMode, ProviderId, TrackKey};
use recvrd_api::{
    AddLocalPlaylistTrackRequest, AddPlaylistTracksRequest, AddRssFeedRequest, ApiError, AuthState,
    AuthStatus as ApiAuthStatus, CacheCleanRequest, CacheCleanResult, CacheScope, CacheSizes,
    CreatePlaylistRequest, DownloadStatus, DownloadSummary, ErrorEnvelope, Event, EventKind,
    HistoryEntry as ApiHistoryEntry, LocalPlaylistNameRequest, MovePlaylistTrackRequest, MusicApi,
    MuteRequest, OfflineRequest, OkResponse, OpmlImportRequest, OpmlImportResult,
    OpmlImportSkipped, PlayFormatRequest, PlayNextRequest, PlayPlaylistRequest, PlayTrackRequest,
    PlaybackModeRequest, PlaybackSnapshot as ApiPlaybackSnapshot, PlaybackState, Playlist,
    PlaylistDetail, PlaylistEditError, PlaylistLink, ProviderInfo, Queue as ApiQueue,
    QueueItem as ApiQueueItem, QueuePosition, QueueRequest, RemoveLocalPlaylistTrackRequest,
    RemovePlaylistTracksRequest, RemoveQueueRequest, ReorderLocalPlaylistTrackRequest,
    ReorderQueueRequest, RepeatMode as ApiRepeatMode, RepeatRequest, RetryDownloadRequest, RssFeed,
    SearchResults, SeekRequest, SetTrackLikeRequest, ShuffleRequest, Status, TidalLoginStatus,
    Track, TrackAudioStats, TrackDetail, TrackFileStats, TrackHistoryStats, TrackPlaybackStats,
    TrackStats, UpdatePlaylistRequest, VisualizerFrame, VolumeRequest,
};
use recvrd_core::{
    AudioOutput, AudioSink, AuthState as CoreAuthState, AuthStatus, CoreEvent, EventBus,
    LocalPlaylist, LocalPlaylistError, LocalPlaylistStore, LocalPlaylistSummary, PlaybackCommand,
    PlaybackError, PlaybackService, PlaybackSettingsStore, PlaybackSnapshot, PlaybackStatus,
    QueueSnapshot, RepeatMode as CoreRepeatMode,
};
use serde::Deserialize;
use std::{
    collections::HashSet,
    convert::Infallible,
    io,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    signal,
    sync::{Mutex, mpsc::UnboundedSender},
};
use url::Url;

use crate::{
    artwork::ArtworkCache,
    cache::{CacheService, CachedPlaylist},
    downloads::DownloadControl,
};
use provider_rss::RssProvider;
use provider_tidal::TidalProvider;
use provider_youtube::AUTH_EXPIRED_MESSAGE;

/// Longest wait for open connections after a shutdown signal.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Minimum time between full snapshot resends to one lagging SSE client.
const SNAPSHOT_RESEND_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
struct SnapshotBackoff {
    next_allowed: Option<Instant>,
}

impl SnapshotBackoff {
    /// Return how long to wait before the next snapshot resend and reserve
    /// the following slot. This bounds a slow client to one resend per
    /// interval.
    fn reserve(&mut self, now: Instant) -> Duration {
        let wait = self
            .next_allowed
            .map_or(Duration::ZERO, |at| at.saturating_duration_since(now));
        self.next_allowed = Some(now + wait + SNAPSHOT_RESEND_INTERVAL);
        wait
    }
}

pub struct AppState<S: AudioSink + Send + 'static> {
    started_at: Instant,
    auth: AuthStatus,
    music: Arc<dyn MusicApi>,
    playback: Arc<Mutex<PlaybackService<S>>>,
    events: EventBus,
    downloads: Arc<dyn DownloadControl>,
    artwork: Arc<ArtworkCache>,
    cache: Arc<CacheService>,
    rss: Arc<RssProvider>,
    tidal: Option<Arc<TidalProvider>>,
    local_playlists: Arc<LocalPlaylistStore>,
    providers: Vec<ProviderId>,
    settings: Arc<PlaybackSettingsStore>,
    /// Fires when the daemon starts to stop. SSE streams end on it.
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    /// The output sample rate and format, when the sink reports them.
    audio: Option<AudioOutput>,
}

impl<S: AudioSink + Send + 'static> Clone for AppState<S> {
    fn clone(&self) -> Self {
        Self {
            started_at: self.started_at,
            auth: self.auth.clone(),
            music: self.music.clone(),
            playback: self.playback.clone(),
            events: self.events.clone(),
            downloads: self.downloads.clone(),
            artwork: self.artwork.clone(),
            cache: self.cache.clone(),
            rss: self.rss.clone(),
            tidal: self.tidal.clone(),
            local_playlists: self.local_playlists.clone(),
            providers: self.providers.clone(),
            settings: self.settings.clone(),
            shutdown: self.shutdown.clone(),
            audio: self.audio,
        }
    }
}

impl<S: AudioSink + Send + 'static> AppState<S> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        auth: AuthStatus,
        music: Arc<dyn MusicApi>,
        playback: Arc<Mutex<PlaybackService<S>>>,
        events: EventBus,
        downloads: Arc<dyn DownloadControl>,
        artwork: Arc<ArtworkCache>,
        cache: Arc<CacheService>,
        rss: Arc<RssProvider>,
        tidal: Option<Arc<TidalProvider>>,
        local_playlists: Arc<LocalPlaylistStore>,
        providers: Vec<ProviderId>,
        settings: Arc<PlaybackSettingsStore>,
        shutdown: Option<tokio::sync::watch::Receiver<bool>>,
        audio: Option<AudioOutput>,
    ) -> Self {
        Self {
            started_at: Instant::now(),
            auth,
            music,
            playback,
            events,
            downloads,
            artwork,
            cache,
            rss,
            tidal,
            local_playlists,
            providers,
            settings,
            shutdown,
            audio,
        }
    }
}

#[derive(Debug)]
struct ApiFailure {
    status: StatusCode,
    error: ApiError,
}

impl ApiFailure {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            error: ApiError {
                code: "bad_request".to_string(),
                message: message.into(),
            },
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            error: ApiError {
                code: "not_found".to_string(),
                message: message.into(),
            },
        }
    }

    fn upstream(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            error: ApiError {
                code: "upstream_error".to_string(),
                message: message.into(),
            },
        }
    }

    /// The upstream session expired. The local API has no auth of its
    /// own, so this status describes the provider session.
    fn auth_expired(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            error: ApiError {
                code: "auth_expired".to_string(),
                message: message.into(),
            },
        }
    }

    /// The request needs a provider call or a track that is not
    /// cached while offline mode is on.
    fn offline_unavailable(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            error: ApiError {
                code: "offline_unavailable".to_string(),
                message: message.into(),
            },
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error: ApiError {
                code: "internal_error".to_string(),
                message: message.into(),
            },
        }
    }
}

impl IntoResponse for ApiFailure {
    fn into_response(self) -> Response {
        (self.status, Json(ErrorEnvelope { error: self.error })).into_response()
    }
}

/// True when offline mode must route this provider through the cached
/// download index. Local files are always on disk, so they keep their
/// normal provider routes.
fn offline_uses_cached_index(provider: ProviderId) -> bool {
    provider != ProviderId::Local
}

/// Reject an action that needs a provider while offline mode is on.
fn ensure_online<S: AudioSink + Send + 'static>(state: &AppState<S>) -> Result<(), ApiFailure> {
    if state.settings.offline() {
        Err(ApiFailure::offline_unavailable(
            "this action needs a provider and offline mode is on",
        ))
    } else {
        Ok(())
    }
}

pub fn router<S: AudioSink + Send + 'static>(state: AppState<S>) -> Router {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/providers", get(providers))
        .route("/api/offline", get(offline_status).put(set_offline))
        .route("/api/providers/{provider}/playback", put(set_playback_mode))
        .route(
            "/api/providers/tidal/login",
            get(tidal_login_status)
                .post(start_tidal_login)
                .delete(tidal_logout),
        )
        .route("/api/playlists", get(playlists).post(create_playlist))
        .route(
            "/api/playlists/{id}",
            get(playlist).patch(update_playlist).delete(delete_playlist),
        )
        .route("/api/playlists/{id}/tracks", post(add_playlist_tracks))
        .route(
            "/api/playlists/{id}/tracks/remove",
            post(remove_playlist_tracks),
        )
        .route("/api/playlists/{id}/tracks/move", post(move_playlist_track))
        .route(
            "/api/local-playlists",
            get(list_local_playlists).post(create_local_playlist),
        )
        .route("/api/local-playlists/import", post(import_local_playlist))
        .route(
            "/api/local-playlists/{id}",
            get(get_local_playlist)
                .put(rename_local_playlist)
                .delete(delete_local_playlist),
        )
        .route("/api/local-playlists/{id}/opml", get(export_local_playlist))
        .route(
            "/api/local-playlists/{id}/tracks",
            post(add_local_playlist_track),
        )
        .route(
            "/api/local-playlists/{id}/tracks/remove",
            post(remove_local_playlist_track),
        )
        .route(
            "/api/local-playlists/{id}/tracks/reorder",
            post(reorder_local_playlist_track),
        )
        .route("/api/local-playlists/{id}/play", post(play_local_playlist))
        .route("/api/search", get(search))
        .route("/api/tracks/{provider}/{track_id}", get(track_detail))
        .route(
            "/api/tracks/{provider}/{track_id}/media",
            get(track_media).head(track_media),
        )
        .route(
            "/api/tracks/{provider}/{track_id}/cache",
            post(cache_track_media),
        )
        .route("/api/tracks/{provider}/{track_id}/stats", get(track_stats))
        .route(
            "/api/tracks/{provider}/{track_id}/like",
            put(set_track_like),
        )
        .route("/api/tracks/{provider}/{track_id}/cover", get(cover))
        .route("/api/queue", get(queue).post(queue_add).delete(queue_clear))
        .route("/api/history", get(history))
        .route("/api/queue/reorder", post(queue_reorder))
        .route("/api/queue/remove", post(queue_remove))
        .route("/api/queue/play-next", post(queue_play_next))
        .route("/api/play/playlist", post(play_playlist))
        .route("/api/play/track", post(play_track))
        .route("/api/play/format", post(play_format))
        .route("/api/queue/add", post(queue_add))
        .route("/api/pause", post(pause))
        .route("/api/resume", post(resume))
        .route("/api/mute", post(mute_output))
        .route("/api/next", post(next))
        .route("/api/previous", post(previous))
        .route("/api/volume", post(volume))
        .route("/api/seek", post(seek))
        .route("/api/shuffle", post(shuffle))
        .route("/api/repeat", post(repeat))
        .route("/api/downloads/retry", post(retry_download))
        .route("/api/cache", get(cache_status))
        .route("/api/cache/clean", post(cache_clean))
        .route("/api/library/cached", get(cached_tracks))
        .route("/api/library/cached/playlists", get(cached_playlists))
        .route("/api/rss/feeds", get(list_rss_feeds).post(add_rss_feed))
        .route("/api/rss/feeds/refresh", post(refresh_rss_feeds))
        .route("/api/rss/feeds/{id}", delete(remove_rss_feed))
        .route("/api/rss/feeds/{id}/refresh", post(refresh_rss_feed))
        .route("/api/events", get(events))
        .route("/api/visualizer/events", get(visualizer_events))
        .fallback(crate::web::static_handler)
        .with_state(state)
}

async fn status<S: AudioSink + Send + 'static>(State(state): State<AppState<S>>) -> Json<Status> {
    let playback = state.playback.lock().await;
    Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    ))
}

/// Report the manual offline switch.
async fn offline_status<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Json<OfflineRequest> {
    Json(OfflineRequest {
        enabled: state.settings.offline(),
    })
}

/// Flip the manual offline switch. Enabling cancels downloads and
/// resets their statuses. Disabling creates the provider client again
/// if the daemon started offline.
async fn set_offline<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<OfflineRequest>,
) -> Result<Json<Status>, ApiFailure> {
    let enabled = request.enabled;
    let previous = state.settings.offline();
    state
        .settings
        .set_offline(enabled)
        .map_err(|error| ApiFailure::internal(format!("could not save settings: {error}")))?;
    state.artwork.set_offline(enabled);
    if let Err(error) = state.music.set_offline(enabled).await {
        log::warn!("could not update the provider client for offline mode: {error}");
    }
    if enabled && !previous {
        state.downloads.stop_all_downloads();
        state.downloads.reset_statuses();
    }
    let mut playback = state.playback.lock().await;
    playback
        .set_offline(enabled)
        .await
        .map_err(playback_failure)?;
    if enabled && !previous {
        let keep = playback
            .snapshot()
            .current
            .as_ref()
            .map(|track| track.key())
            .filter(|key| state.cache.is_cached(key));
        playback.reset_download_statuses(keep.as_ref());
    }
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

async fn playlists<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Query(query): Query<ProviderQuery>,
) -> Result<Json<Vec<Playlist>>, ApiFailure> {
    let provider = parse_provider(query.provider, &state.providers)?;
    if state.settings.offline() && offline_uses_cached_index(provider) {
        return Ok(Json(cached_playlists_as_playlists(&state, provider)));
    }
    match state.music.playlists(provider).await {
        Ok(mut playlists) => {
            add_external_playlist_links(&state, provider, &mut playlists);
            Ok(Json(playlists))
        }
        Err(error) => Err(provider_failure(&state, provider, error)),
    }
}

/// Build the playlist metadata for one cached group.
fn cached_playlist_dto(group: &CachedPlaylist) -> Playlist {
    let first = group.tracks.first();
    Playlist {
        id: group.id.clone(),
        name: group.name.clone(),
        image_url: first
            .and_then(|track| track.metadata.as_ref())
            .and_then(|metadata| metadata.image_url.clone()),
        feed_url: first
            .and_then(|track| track.metadata.as_ref())
            .and_then(|metadata| metadata.feed_url.clone()),
        item_count: Some(group.tracks.len() as u32),
        ..Default::default()
    }
}

/// Build the API track for one cached track.
fn cached_track_dto(track: &recvrd_core::Track) -> Track {
    let mut track = api_track(track);
    track.cached = true;
    track
}

/// Build the API tracks for one cached group.
fn cached_tracks_dto(tracks: &[recvrd_core::Track]) -> Vec<Track> {
    tracks.iter().map(cached_track_dto).collect()
}

/// Return the cached playlists for a provider as playlist metadata.
fn cached_playlists_as_playlists<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    provider: ProviderId,
) -> Vec<Playlist> {
    cached_playlists_from_tracks(state, provider, state.cache.cached_tracks(provider))
}

/// Build playlist metadata from the tracks of one directory scan.
fn cached_playlists_from_tracks<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    provider: ProviderId,
    tracks: Vec<recvrd_core::Track>,
) -> Vec<Playlist> {
    let mut playlists: Vec<Playlist> = CacheService::playlists_from_tracks(tracks)
        .iter()
        .map(cached_playlist_dto)
        .collect();
    add_external_playlist_links(state, provider, &mut playlists);
    playlists
}

/// Find one cached playlist and return it with its tracks.
fn cached_playlist_detail<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    provider: ProviderId,
    id: &str,
) -> Option<PlaylistDetail> {
    let group = state
        .cache
        .cached_playlists(provider)
        .into_iter()
        .find(|group| group.id == id || (provider == ProviderId::Rss && group.name == id))?;
    let mut playlist = cached_playlist_dto(&group);
    let feeds = rss_link_feeds(state, provider);
    apply_external_playlist_link(&feeds, &mut playlist);
    Some(PlaylistDetail {
        playlist,
        tracks: cached_tracks_dto(&group.tracks),
    })
}

/// Take one RSS feed snapshot for link enrichment. RSS playlists have
/// no external RSS link, so they need no snapshot.
fn rss_link_feeds<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    provider: ProviderId,
) -> Vec<RssFeed> {
    if provider == ProviderId::Rss {
        Vec::new()
    } else {
        state.rss.feeds()
    }
}

/// Add a link to the RSS copy of each matching playlist.
fn add_external_playlist_links<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    provider: ProviderId,
    playlists: &mut [Playlist],
) {
    let feeds = rss_link_feeds(state, provider);
    for playlist in playlists {
        apply_external_playlist_link(&feeds, playlist);
    }
}

fn apply_external_playlist_link(feeds: &[RssFeed], playlist: &mut Playlist) {
    let Some(feed_url) = playlist.feed_url.as_deref() else {
        return;
    };
    let Some(link) = rss_link_for(feeds, feed_url) else {
        return;
    };
    let links = playlist.links.get_or_insert_with(Vec::new);
    if !links
        .iter()
        .any(|existing| existing.provider == link.provider && existing.id == link.id)
    {
        links.push(link);
    }
}

/// Find the configured RSS feed with the same canonical URL.
fn rss_link_for(feeds: &[RssFeed], feed_url: &str) -> Option<PlaylistLink> {
    let wanted = canonical_feed_url(feed_url)?;
    feeds
        .iter()
        .find(|feed| canonical_feed_url(&feed.url).as_deref() == Some(&wanted))
        .map(|feed| PlaylistLink {
            provider: ProviderId::Rss,
            id: feed.id.clone(),
            name: if feed.title.is_empty() {
                feed.url.clone()
            } else {
                feed.title.clone()
            },
        })
}

/// Normalize a feed URL for matching. Remove userinfo and the fragment.
fn canonical_feed_url(value: &str) -> Option<String> {
    let mut url = Url::parse(value.trim()).ok()?;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_fragment(None);
    Some(url.to_string())
}

/// Map a provider read error. An expired session is a 401; every other
/// provider error is a 502. A live provider state needs the matching
/// error message, so a network failure while the state is Expired stays
/// a 502. The no-live-state rule below is YouTube only: with no live
/// YouTube client, an expired headers file owns the failure. RSS has
/// no auth state, so its failures stay 502.
fn provider_failure<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    provider: ProviderId,
    error: String,
) -> ApiFailure {
    if error.contains("is not synced") {
        return ApiFailure::not_found(format!("{provider}: {error}"));
    }
    let auth = provider_auth(state, provider);
    // Only the provider's own auth error is a 401. A network or
    // transport failure is a 502 even when the stored session is
    // expired, so the daemon never misreports a connectivity problem
    // as an auth problem.
    let expired = auth.state == AuthState::Expired
        && (error.contains(AUTH_EXPIRED_MESSAGE)
            || (provider == ProviderId::Tidal
                && (error.contains("session expired") || error.contains("login is required"))));
    if expired {
        ApiFailure::auth_expired(
            auth.message
                .unwrap_or_else(|| format!("{provider}: {error}")),
        )
    } else {
        ApiFailure::upstream(format!("{provider}: {error}"))
    }
}

/// Report the auth state for one provider. A live provider state wins
/// over the state of the headers file. RSS needs no auth.
fn provider_auth<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    provider: ProviderId,
) -> ApiAuthStatus {
    match provider {
        ProviderId::Rss => ApiAuthStatus {
            state: AuthState::Ok,
            source: None,
            message: None,
        },
        ProviderId::Youtube => state
            .music
            .auth_status(provider)
            .unwrap_or_else(|| api_auth(&state.auth)),
        ProviderId::Podverse => state.music.auth_status(provider).unwrap_or(ApiAuthStatus {
            state: AuthState::Ok,
            source: None,
            message: None,
        }),
        ProviderId::Local => ApiAuthStatus {
            state: AuthState::Ok,
            source: None,
            message: None,
        },
        // TIDAL never defaults to Ok. No live state means the
        // user must log in.
        ProviderId::Tidal => state.music.auth_status(provider).unwrap_or(ApiAuthStatus {
            state: AuthState::Missing,
            source: None,
            message: Some("TIDAL login is required. Log in from the web UI.".to_string()),
        }),
    }
}

/// Return the configured TIDAL provider, or a 404 failure. The
/// provider is hidden until the user sets both credentials.
fn tidal_provider<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
) -> Result<Arc<TidalProvider>, ApiFailure> {
    state
        .tidal
        .clone()
        .ok_or_else(|| ApiFailure::not_found("provider tidal is not configured"))
}

/// Report the TIDAL login state.
async fn tidal_login_status<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Result<Json<TidalLoginStatus>, ApiFailure> {
    Ok(Json(tidal_provider(&state)?.login_status()))
}

/// Start a TIDAL device login. The response carries the
/// verification link and the user code.
async fn start_tidal_login<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Result<Json<TidalLoginStatus>, ApiFailure> {
    ensure_online(&state)?;
    tidal_provider(&state)?
        .start_login()
        .await
        .map(Json)
        .map_err(ApiFailure::upstream)
}

/// Log out of TIDAL. The daemon deletes the saved session.
async fn tidal_logout<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Result<Json<TidalLoginStatus>, ApiFailure> {
    Ok(Json(tidal_provider(&state)?.logout()))
}

/// Describe every provider the daemon knows, with its capabilities
/// and its auth state. Clients use this list to build the provider
/// selector and to hide actions a provider does not support.
async fn providers<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Json<Vec<ProviderInfo>> {
    let default = ProviderId::default_for(&state.providers);
    let mut infos: Vec<ProviderInfo> = state
        .providers
        .iter()
        .map(|provider| {
            let auth = provider_auth(&state, *provider);
            let mode = state.settings.mode(*provider);
            ProviderInfo::new(*provider, auth, mode)
        })
        .collect();
    for info in &mut infos {
        info.default = info.id == default;
    }
    Json(infos)
}

/// Set the playback mode for one provider.
async fn set_playback_mode<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(provider): AxumPath<String>,
    Json(request): Json<PlaybackModeRequest>,
) -> Result<Json<ProviderInfo>, ApiFailure> {
    let provider = path_provider(&state, &provider)?;
    if !PlaybackMode::supported_for(provider).contains(&request.mode) {
        return Err(ApiFailure::bad_request(format!(
            "provider {provider} does not support playback mode {}",
            request.mode.as_str()
        )));
    }
    {
        let playback = state.playback.lock().await;
        playback
            .set_playback_mode(provider, request.mode)
            .map_err(playback_failure)?;
    }
    let auth = provider_auth(&state, provider);
    let mut info = ProviderInfo::new(provider, auth, request.mode);
    info.default = provider == ProviderId::default_for(&state.providers);
    Ok(Json(info))
}

/// List the RSS feeds the daemon follows.
async fn list_rss_feeds<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Json<Vec<RssFeed>> {
    Json(state.rss.feeds())
}

/// Add an RSS feed URL. The daemon fetches it at once and returns
/// the feed with its episode count.
async fn add_rss_feed<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<AddRssFeedRequest>,
) -> Result<(StatusCode, Json<RssFeed>), ApiFailure> {
    ensure_online(&state)?;
    let url = request.url.trim();
    if url.is_empty() {
        return Err(ApiFailure::bad_request("feed URL must not be empty"));
    }
    state
        .rss
        .add_feed(url)
        .await
        .map(|feed| (StatusCode::CREATED, Json(feed)))
        .map_err(rss_failure)
}

/// Map an RSS provider error to an API failure. A bad feed URL is
/// the caller's fault; a fetch or parse failure is upstream.
fn rss_failure(error: String) -> ApiFailure {
    if error.starts_with("invalid feed URL")
        || error.starts_with("feed URL")
        || error == "feed did not change"
    {
        ApiFailure::bad_request(error)
    } else {
        ApiFailure::upstream(error)
    }
}

/// Remove an RSS feed and drop its episodes from the index.
async fn remove_rss_feed<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<OkResponse>, ApiFailure> {
    if !state.rss.remove_feed(&id) {
        return Err(ApiFailure::not_found(format!("feed {id} not found")));
    }
    Ok(Json(OkResponse { ok: true }))
}

/// Refresh every RSS feed. A feed that fails keeps its old episodes.
async fn refresh_rss_feeds<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Result<Json<Vec<RssFeed>>, ApiFailure> {
    ensure_online(&state)?;
    let mut refreshed = Vec::new();
    for (_id, result) in state.rss.refresh_all().await {
        if let Ok(feed) = result {
            refreshed.push(feed);
        }
    }
    Ok(Json(refreshed))
}

/// Refresh one RSS feed by its ID.
async fn refresh_rss_feed<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<RssFeed>, ApiFailure> {
    ensure_online(&state)?;
    if !state.rss.has_feed(&id) {
        return Err(ApiFailure::not_found(format!("feed {id} not found")));
    }
    state
        .rss
        .refresh_feed(&id)
        .await
        .map(Json)
        .map_err(ApiFailure::upstream)
}

async fn playlist<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProviderQuery>,
) -> Result<Json<PlaylistDetail>, ApiFailure> {
    let provider = parse_provider(query.provider, &state.providers)?;
    if state.settings.offline() && offline_uses_cached_index(provider) {
        return cached_playlist_detail(&state, provider, &id)
            .map(Json)
            .ok_or_else(|| {
                ApiFailure::offline_unavailable(format!(
                    "playlist {id} is not cached for {provider}"
                ))
            });
    }
    // Load the playlist direct, not through the library. A public
    // playlist has tracks without a session, and the library load
    // would reject it as expired.
    let mut detail = match state.music.playlist_detail(provider, &id).await {
        Ok(detail) => detail,
        Err(error) if error == format!("playlist {id} not found") => {
            return Err(ApiFailure::not_found(error));
        }
        Err(error) => return Err(provider_failure(&state, provider, error)),
    };
    state.cache.annotate_tracks(&mut detail.tracks);
    add_external_playlist_links(&state, provider, std::slice::from_mut(&mut detail.playlist));
    Ok(Json(detail))
}

async fn create_playlist<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<CreatePlaylistRequest>,
) -> Result<(StatusCode, Json<Playlist>), ApiFailure> {
    ensure_online(&state)?;
    let request = validate_create_playlist(request)?;
    let playlist = state
        .music
        .create_playlist(&request)
        .await
        .map_err(|error| edit_failure(&state, error))?;
    Ok((StatusCode::CREATED, Json(playlist)))
}

async fn update_playlist<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<UpdatePlaylistRequest>,
) -> Result<Json<Playlist>, ApiFailure> {
    ensure_online(&state)?;
    validate_playlist_id(&id)?;
    let request = UpdatePlaylistRequest {
        title: validate_title(&request.title)?,
    };
    state
        .music
        .update_playlist(&id, &request)
        .await
        .map(Json)
        .map_err(|error| edit_failure(&state, error))
}

async fn delete_playlist<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<OkResponse>, ApiFailure> {
    ensure_online(&state)?;
    validate_playlist_id(&id)?;
    state
        .music
        .delete_playlist(&id)
        .await
        .map_err(|error| edit_failure(&state, error))?;
    Ok(Json(OkResponse { ok: true }))
}

async fn add_playlist_tracks<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<AddPlaylistTracksRequest>,
) -> Result<Json<Vec<Track>>, ApiFailure> {
    ensure_online(&state)?;
    validate_playlist_id(&id)?;
    validate_track_keys(request.provider, &request.track_ids)?;
    state
        .music
        .add_playlist_tracks(&id, &request.track_ids)
        .await
        .map(Json)
        .map_err(|error| edit_failure(&state, error))
}

async fn remove_playlist_tracks<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<RemovePlaylistTracksRequest>,
) -> Result<Json<Vec<Track>>, ApiFailure> {
    ensure_online(&state)?;
    validate_playlist_id(&id)?;
    validate_indices(&request.indices)?;
    state
        .music
        .remove_playlist_tracks(&id, &request.indices)
        .await
        .map(Json)
        .map_err(|error| edit_failure(&state, error))
}

async fn move_playlist_track<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<MovePlaylistTrackRequest>,
) -> Result<Json<Vec<Track>>, ApiFailure> {
    ensure_online(&state)?;
    validate_playlist_id(&id)?;
    state
        .music
        .move_playlist_track(&id, request.from, request.to)
        .await
        .map(Json)
        .map_err(|error| edit_failure(&state, error))
}

async fn list_local_playlists<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Json<Vec<Playlist>> {
    Json(
        state
            .local_playlists
            .list()
            .iter()
            .map(local_playlist_dto)
            .collect(),
    )
}

fn notify_local_playlists_changed<S: AudioSink + Send + 'static>(state: &AppState<S>) {
    state.events.publish(CoreEvent::LibraryChanged);
}

async fn create_local_playlist<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<LocalPlaylistNameRequest>,
) -> Result<(StatusCode, Json<Playlist>), ApiFailure> {
    let playlist = state
        .local_playlists
        .create(&request.name)
        .map_err(local_playlist_failure)?;
    notify_local_playlists_changed(&state);
    Ok((
        StatusCode::CREATED,
        Json(local_playlist_dto(&playlist.summary())),
    ))
}

async fn get_local_playlist<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<PlaylistDetail>, ApiFailure> {
    let playlist = state
        .local_playlists
        .get(&id)
        .map_err(local_playlist_failure)?;
    Ok(Json(local_playlist_detail(&state, &playlist)))
}

async fn rename_local_playlist<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<LocalPlaylistNameRequest>,
) -> Result<Json<Playlist>, ApiFailure> {
    let playlist = state
        .local_playlists
        .rename(&id, &request.name)
        .map_err(local_playlist_failure)?;
    notify_local_playlists_changed(&state);
    Ok(Json(local_playlist_dto(&playlist.summary())))
}

async fn delete_local_playlist<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<OkResponse>, ApiFailure> {
    state
        .local_playlists
        .delete(&id)
        .map_err(local_playlist_failure)?;
    notify_local_playlists_changed(&state);
    Ok(Json(OkResponse { ok: true }))
}

async fn add_local_playlist_track<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<AddLocalPlaylistTrackRequest>,
) -> Result<Json<PlaylistDetail>, ApiFailure> {
    let playlist = state
        .local_playlists
        .add_track(&id, core_track(request.track))
        .map_err(local_playlist_failure)?;
    notify_local_playlists_changed(&state);
    Ok(Json(local_playlist_detail(&state, &playlist)))
}

async fn remove_local_playlist_track<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<RemoveLocalPlaylistTrackRequest>,
) -> Result<Json<PlaylistDetail>, ApiFailure> {
    let playlist = state
        .local_playlists
        .remove_track(&id, request.index)
        .map_err(local_playlist_failure)?;
    notify_local_playlists_changed(&state);
    Ok(Json(local_playlist_detail(&state, &playlist)))
}

async fn reorder_local_playlist_track<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<ReorderLocalPlaylistTrackRequest>,
) -> Result<Json<PlaylistDetail>, ApiFailure> {
    let playlist = state
        .local_playlists
        .reorder_track(&id, request.from, request.to)
        .map_err(local_playlist_failure)?;
    notify_local_playlists_changed(&state);
    Ok(Json(local_playlist_detail(&state, &playlist)))
}

/// Export one local playlist as an OPML 2.0 attachment.
async fn export_local_playlist<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiFailure> {
    let playlist = state
        .local_playlists
        .get(&id)
        .map_err(local_playlist_failure)?;
    let xml = recvrd_core::opml::export_opml(&playlist);
    let filename = opml_filename(&playlist.name);
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .map_err(|error| ApiFailure::internal(error.to_string()))?;
    let mut response = xml.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, disposition);
    Ok(response)
}

/// Import one OPML 2.0 document as a new local playlist.
async fn import_local_playlist<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<OpmlImportRequest>,
) -> Result<(StatusCode, Json<OpmlImportResult>), ApiFailure> {
    let parsed = recvrd_core::opml::parse_opml(&request.opml)
        .map_err(|error| ApiFailure::bad_request(error.to_string()))?;
    let title = {
        let title = parsed.title.trim();
        if title.is_empty() {
            "Imported playlist".to_string()
        } else {
            title.to_string()
        }
    };
    let mut tracks = Vec::new();
    let mut skipped = Vec::new();
    for entry in parsed.tracks {
        match opml_entry_to_track(&entry) {
            Ok(track) => tracks.push(track),
            Err(reason) => skipped.push(OpmlImportSkipped {
                title: entry.title,
                provider: entry.provider,
                track_id: entry.track_id,
                reason,
            }),
        }
    }
    let imported = tracks.len();
    let playlist = state
        .local_playlists
        .create_with_tracks(&title, tracks)
        .map_err(local_playlist_failure)?;
    notify_local_playlists_changed(&state);
    Ok((
        StatusCode::CREATED,
        Json(OpmlImportResult {
            playlist: local_playlist_detail(&state, &playlist),
            imported,
            skipped,
        }),
    ))
}

/// Build one core track from an OPML outline. Return the skip reason
/// when the provider or track is unknown, or when a local file is
/// missing.
fn opml_entry_to_track(entry: &recvrd_core::opml::OpmlTrack) -> Result<recvrd_core::Track, String> {
    let provider = entry
        .provider
        .parse::<ProviderId>()
        .map_err(|_| format!("unknown provider {}", entry.provider))?;
    if !provider.validate_id(&entry.track_id) {
        return Err(format!("unknown track {}:{}", provider, entry.track_id));
    }
    let source = if provider == ProviderId::Local {
        let path = entry
            .path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| "local track has no path".to_string())?;
        let path = path.strip_prefix("file://").unwrap_or(path);
        let metadata = std::fs::metadata(path).map_err(|_| "local file is missing".to_string())?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err("local file is missing".to_string());
        }
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| std::path::PathBuf::from(path));
        Some(Box::new(common_structs::TrackSource {
            url: format!("file://{}", path.display()),
            mime: None,
            length: None,
            seekable: true,
            kind: common_structs::MediaKind::Audio,
        }))
    } else {
        entry.url.clone().map(|url| {
            Box::new(common_structs::TrackSource {
                url,
                mime: None,
                length: None,
                seekable: true,
                kind: common_structs::MediaKind::Audio,
            })
        })
    };
    Ok(recvrd_core::Track {
        provider,
        track_id: entry.track_id.clone(),
        title: if entry.title.trim().is_empty() {
            entry.track_id.clone()
        } else {
            entry.title.clone()
        },
        author: entry.artist.clone(),
        album: entry.album.clone(),
        duration: entry.duration.clone(),
        source,
        formats: Vec::new(),
        metadata: None,
        liked: None,
    })
}

/// Build a safe `.opml` attachment filename from a playlist name.
fn opml_filename(name: &str) -> String {
    let mut stem = String::new();
    for character in name.chars() {
        if character.is_ascii_alphanumeric() {
            stem.push(character.to_ascii_lowercase());
        } else if !stem.is_empty() && !stem.ends_with('-') {
            stem.push('-');
        }
        if stem.len() >= 60 {
            break;
        }
    }
    let stem = stem.trim_matches('-');
    if stem.is_empty() {
        "playlist.opml".to_string()
    } else {
        format!("{stem}.opml")
    }
}

/// Replace the queue with a local playlist and start the first playable
/// track. Skip tracks from unconfigured providers, missing local files
/// and uncached remote tracks while offline.
async fn play_local_playlist<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Status>, ApiFailure> {
    let playlist = state
        .local_playlists
        .get(&id)
        .map_err(local_playlist_failure)?;
    let offline = state.settings.offline();
    let mut tracks = Vec::with_capacity(playlist.tracks.len());
    for track in playlist.tracks {
        let key = track.key();
        let reason = if !state.providers.contains(&track.provider) {
            Some("provider is not configured")
        } else if !key.validate() {
            Some("track ID is invalid")
        } else if !local_track_file_exists(&track) {
            Some("local file is missing")
        } else if offline && track.provider != ProviderId::Local && !state.cache.is_cached(&key) {
            Some("track is not cached for offline mode")
        } else {
            None
        };
        if let Some(reason) = reason {
            log::warn!(
                "skip {provider}:{track_id} from local playlist {id}: {reason}",
                provider = track.provider,
                track_id = track.track_id,
            );
            continue;
        }
        tracks.push(track);
    }
    if tracks.is_empty() {
        return Err(ApiFailure::bad_request("playlist has no playable tracks"));
    }
    let mut playback = state.playback.lock().await;
    playback
        .play_playlist(tracks)
        .await
        .map_err(playback_failure)?;
    let downloads = playback.download_window(2);
    if !downloads.is_empty() {
        state.downloads.queue_playlist(&downloads);
    }
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

/// A local track needs a non-empty file behind its source URL. Other
/// providers do not use this check.
fn local_track_file_exists(track: &recvrd_core::Track) -> bool {
    if track.provider != ProviderId::Local {
        return true;
    }
    let Some(source) = track.source.as_ref() else {
        return false;
    };
    let path = source.url.strip_prefix("file://").unwrap_or(&source.url);
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

fn local_playlist_dto(summary: &LocalPlaylistSummary) -> Playlist {
    Playlist {
        id: summary.id.clone(),
        name: summary.name.clone(),
        subtitle: "Local playlist".to_string(),
        image_url: summary.image_url.clone(),
        author: None,
        description: None,
        feed_url: None,
        item_count: Some(summary.item_count as u32),
        links: None,
    }
}

fn local_playlist_detail<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    playlist: &LocalPlaylist,
) -> PlaylistDetail {
    let mut tracks: Vec<Track> = playlist.tracks.iter().map(api_track).collect();
    state.cache.annotate_tracks(&mut tracks);
    PlaylistDetail {
        playlist: local_playlist_dto(&playlist.summary()),
        tracks,
    }
}

fn local_playlist_failure(error: LocalPlaylistError) -> ApiFailure {
    match &error {
        LocalPlaylistError::NotFound { .. } => ApiFailure::not_found(error.to_string()),
        LocalPlaylistError::EmptyName
        | LocalPlaylistError::NameTooLong { .. }
        | LocalPlaylistError::IndexOutOfRange { .. }
        | LocalPlaylistError::InvalidTrack { .. } => ApiFailure::bad_request(error.to_string()),
        LocalPlaylistError::Io { .. }
        | LocalPlaylistError::Parse { .. }
        | LocalPlaylistError::Serialize(_)
        | LocalPlaylistError::UnsupportedVersion { .. } => ApiFailure::internal(error.to_string()),
    }
}

const MAX_PLAYLIST_TITLE: usize = 150;
const MAX_PLAYLIST_DESCRIPTION: usize = 5000;
const MAX_PLAYLIST_TRACKS_PER_REQUEST: usize = 100;

fn validate_title(title: &str) -> Result<String, ApiFailure> {
    let title = title.trim();
    if title.is_empty() {
        return Err(ApiFailure::bad_request("playlist title must not be empty"));
    }
    if title.chars().count() > MAX_PLAYLIST_TITLE {
        return Err(ApiFailure::bad_request(format!(
            "playlist title must be {MAX_PLAYLIST_TITLE} characters or fewer"
        )));
    }
    if title.chars().any(char::is_control) {
        return Err(ApiFailure::bad_request(
            "playlist title must not contain control characters",
        ));
    }
    if title.contains('<') || title.contains('>') {
        return Err(ApiFailure::bad_request(
            "playlist title must not contain < or >",
        ));
    }
    Ok(title.to_string())
}

fn validate_create_playlist(
    mut request: CreatePlaylistRequest,
) -> Result<CreatePlaylistRequest, ApiFailure> {
    request.title = validate_title(&request.title)?;
    request.description = request.description.trim().to_string();
    if request.description.chars().count() > MAX_PLAYLIST_DESCRIPTION {
        return Err(ApiFailure::bad_request(format!(
            "playlist description must be {MAX_PLAYLIST_DESCRIPTION} characters or fewer"
        )));
    }
    Ok(request)
}

fn validate_playlist_id(id: &str) -> Result<(), ApiFailure> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(ApiFailure::bad_request("invalid playlist ID"));
    }
    Ok(())
}

/// Validate playlist track IDs for one provider. Playlist edits run
/// through the YouTube Music client, so only that provider is valid
/// here until another provider implements them.
fn validate_track_keys(provider: ProviderId, track_ids: &[String]) -> Result<(), ApiFailure> {
    if provider != ProviderId::Youtube {
        return Err(ApiFailure::bad_request(format!(
            "playlist editing is only supported for the {provider} provider"
        )));
    }
    if track_ids.is_empty() {
        return Err(ApiFailure::bad_request("select at least one track"));
    }
    if track_ids.len() > MAX_PLAYLIST_TRACKS_PER_REQUEST {
        return Err(ApiFailure::bad_request(format!(
            "add no more than {MAX_PLAYLIST_TRACKS_PER_REQUEST} tracks"
        )));
    }
    let mut seen = HashSet::new();
    for track_id in track_ids {
        if !provider.validate_id(track_id) {
            return Err(ApiFailure::bad_request(format!(
                "invalid track ID {track_id}"
            )));
        }
        if !seen.insert(track_id) {
            return Err(ApiFailure::bad_request(format!(
                "duplicate track ID {track_id}"
            )));
        }
    }
    Ok(())
}

/// The provider-scoped key of an API track.
fn track_key(track: &Track) -> TrackKey {
    TrackKey::new(track.provider, track.track_id.clone())
}

fn validate_indices(indices: &[usize]) -> Result<(), ApiFailure> {
    if indices.is_empty() {
        return Err(ApiFailure::bad_request("select at least one track"));
    }
    if indices.len() > MAX_PLAYLIST_TRACKS_PER_REQUEST {
        return Err(ApiFailure::bad_request(format!(
            "remove no more than {MAX_PLAYLIST_TRACKS_PER_REQUEST} tracks"
        )));
    }
    let mut seen = HashSet::new();
    for index in indices {
        if !seen.insert(*index) {
            return Err(ApiFailure::bad_request(format!(
                "duplicate track index {index}"
            )));
        }
    }
    Ok(())
}

/// Convert an API track to a core track. The fields match one to
/// one. A TIDAL track keeps no source. Stream URLs expire, and
/// queue state and local playlists must never hold one. The
/// provider resolves a fresh URL at play time.
fn core_track(track: Track) -> recvrd_core::Track {
    let (source, formats) = if track.provider == ProviderId::Tidal {
        (None, Vec::new())
    } else {
        (track.source, track.formats)
    };
    recvrd_core::Track {
        provider: track.provider,
        track_id: track.track_id,
        title: track.title,
        author: track.artist,
        album: track.album,
        duration: track.duration,
        source,
        formats,
        metadata: track.metadata,
        liked: track.liked,
    }
}

fn playlist_failure(error: PlaylistEditError) -> ApiFailure {
    match error {
        PlaylistEditError::Invalid(message) => ApiFailure::bad_request(message),
        PlaylistEditError::AuthExpired(message) => ApiFailure::auth_expired(message),
        PlaylistEditError::Upstream(message) => ApiFailure::upstream(message),
    }
}

/// Map a playlist edit error. An unavailable client with an expired
/// headers file is a 401, like the read paths. Every other edit
/// error keeps its typed mapping.
fn edit_failure<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    error: PlaylistEditError,
) -> ApiFailure {
    if let PlaylistEditError::Upstream(message) = &error
        && message == crate::music::CLIENT_UNAVAILABLE
    {
        let auth = provider_auth(state, ProviderId::Youtube);
        let live = state.music.auth_status(ProviderId::Youtube);
        if live.is_none() && auth.state == AuthState::Expired {
            return ApiFailure::auth_expired(
                auth.message
                    .unwrap_or_else(|| AUTH_EXPIRED_MESSAGE.to_string()),
            );
        }
    }
    playlist_failure(error)
}

#[derive(Debug, Deserialize)]
struct SearchQuery {
    q: String,
    /// Optional provider name. A missing value means the default
    /// provider.
    #[serde(default)]
    provider: Option<String>,
}

/// The optional `provider` query parameter shared by the library
/// and search routes.
#[derive(Debug, Deserialize)]
struct ProviderQuery {
    #[serde(default)]
    provider: Option<String>,
}

/// Parse and check a provider path parameter.
fn path_provider<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    name: &str,
) -> Result<ProviderId, ApiFailure> {
    let Ok(provider) = name.parse::<ProviderId>() else {
        return Err(ApiFailure::not_found(format!("unknown provider {name}")));
    };
    if !state.providers.contains(&provider) {
        return Err(ApiFailure::not_found(format!(
            "provider {provider} is not configured"
        )));
    }
    Ok(provider)
}

/// Read the `provider` query parameter. A missing value means the
/// default provider. An unknown name is a bad request.
fn parse_provider(
    value: Option<String>,
    providers: &[ProviderId],
) -> Result<ProviderId, ApiFailure> {
    match value {
        None => Ok(ProviderId::default_for(providers)),
        Some(name) => name
            .parse::<ProviderId>()
            .map_err(|_| ApiFailure::bad_request(format!("unknown provider {name}"))),
    }
}

#[derive(Debug, Deserialize)]
struct EventsQuery {
    #[serde(default)]
    last_event_id: Option<u64>,
}

async fn search<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<SearchResults>, ApiFailure> {
    if query.q.trim().is_empty() {
        return Err(ApiFailure::bad_request("search query must not be empty"));
    }
    let provider = parse_provider(query.provider, &state.providers)?;
    let cached = cached_search_results(&state, provider, &query.q);
    if state.settings.offline() && offline_uses_cached_index(provider) {
        return Ok(Json(cached));
    }
    let mut results = state
        .music
        .search(provider, &query.q)
        .await
        .map_err(|error| provider_failure(&state, provider, error))?;
    state.cache.annotate_tracks(&mut results.tracks);
    add_external_playlist_links(&state, provider, &mut results.playlists);
    Ok(Json(merge_cached_search_results(results, cached)))
}

/// Search the download cache for one provider.
fn cached_search_results<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    provider: ProviderId,
    query: &str,
) -> SearchResults {
    let needle = query.trim().to_lowercase();
    let cached = state.cache.cached_tracks(provider);
    let tracks = cached
        .iter()
        .filter(|track| {
            track.title.to_lowercase().contains(&needle)
                || track.author.to_lowercase().contains(&needle)
                || track.album.to_lowercase().contains(&needle)
        })
        .map(cached_track_dto)
        .collect();
    let playlists = cached_playlists_from_tracks(state, provider, cached)
        .into_iter()
        .filter(|playlist| playlist.name.to_lowercase().contains(&needle))
        .collect();
    SearchResults { tracks, playlists }
}

/// Add cached matches to the provider results. Keep one copy of each
/// track and playlist.
fn merge_cached_search_results(mut results: SearchResults, cached: SearchResults) -> SearchResults {
    let mut track_keys: HashSet<(ProviderId, String)> = results
        .tracks
        .iter()
        .map(|track| (track.provider, track.track_id.clone()))
        .collect();
    results.tracks.extend(
        cached
            .tracks
            .into_iter()
            .filter(|track| track_keys.insert((track.provider, track.track_id.clone()))),
    );

    let mut playlist_ids: HashSet<String> = results
        .playlists
        .iter()
        .map(|playlist| playlist.id.clone())
        .collect();
    let mut playlist_feeds: HashSet<String> = results
        .playlists
        .iter()
        .filter_map(|playlist| playlist.feed_url.as_deref())
        .filter_map(canonical_feed_url)
        .collect();
    results
        .playlists
        .extend(cached.playlists.into_iter().filter(|playlist| {
            if !playlist_ids.insert(playlist.id.clone()) {
                return false;
            }
            match playlist.feed_url.as_deref().and_then(canonical_feed_url) {
                Some(feed_url) => playlist_feeds.insert(feed_url),
                None => true,
            }
        }));
    results
}

/// Map a provider error from a track lookup to an API failure.
fn track_detail_failure<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    provider: ProviderId,
    error: impl std::fmt::Display,
) -> ApiFailure {
    let error = error.to_string();
    let lower = error.to_ascii_lowercase();
    if provider == ProviderId::Tidal
        && (lower.contains("session expired") || lower.contains("login is required"))
    {
        let auth = provider_auth(state, provider);
        if auth.state == AuthState::Expired {
            return ApiFailure::auth_expired(
                auth.message
                    .unwrap_or_else(|| format!("{provider}: {error}")),
            );
        }
    }
    if lower.contains("not found")
        || lower.contains("not supported")
        || lower.contains("not synced")
    {
        ApiFailure::not_found(format!("{provider}: {error}"))
    } else {
        ApiFailure::upstream(format!("{provider}: {error}"))
    }
}

/// Load the full detail for one track.
async fn track_detail<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath((provider, track_id)): AxumPath<(String, String)>,
) -> Result<Json<TrackDetail>, ApiFailure> {
    let provider = path_provider(&state, &provider)?;
    if state.settings.offline() && offline_uses_cached_index(provider) {
        let track = state
            .cache
            .cached_tracks(provider)
            .into_iter()
            .find(|track| track.track_id == track_id)
            .map(|track| cached_track_dto(&track))
            .ok_or_else(|| {
                ApiFailure::offline_unavailable(format!(
                    "track {provider}:{track_id} is not cached"
                ))
            })?;
        return Ok(Json(TrackDetail {
            track,
            description: None,
        }));
    }
    let mut detail = state
        .music
        .track_detail(provider, &track_id)
        .await
        .map_err(|error| track_detail_failure(&state, provider, error))?;
    state
        .cache
        .annotate_tracks(std::slice::from_mut(&mut detail.track));
    Ok(Json(detail))
}

/// Query parameters for the media route.
#[derive(Debug, Deserialize)]
struct MediaQuery {
    /// The format ID to serve. The default source applies when omitted.
    format: Option<String>,
}

/// Select one media source from a track.
fn select_media_source(
    track: &recvrd_core::Track,
    format_id: Option<&str>,
) -> Result<common_structs::TrackSource, ApiFailure> {
    if let Some(format_id) = format_id {
        let format = track
            .formats
            .iter()
            .find(|format| format.id == format_id)
            .ok_or_else(|| ApiFailure::bad_request(format!("unknown media format {format_id}")))?;
        return Ok(format.source.clone());
    }
    track.source.as_deref().cloned().ok_or_else(|| {
        ApiFailure::not_found(format!(
            "track {}:{} has no media source",
            track.provider, track.track_id
        ))
    })
}

/// Serve cached or local media, or redirect to the remote source.
async fn track_media<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath((provider, track_id)): AxumPath<(String, String)>,
    Query(query): Query<MediaQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiFailure> {
    let provider = path_provider(&state, &provider)?;
    let key = TrackKey::new(provider, track_id.clone());
    if !key.validate() {
        return Err(ApiFailure::bad_request(format!("invalid track ID {key}")));
    }
    let offline = state.settings.offline() && offline_uses_cached_index(provider);
    let track = match state.cache.sidecar_track(provider, &track_id) {
        Some(track) => track,
        None if offline => {
            return Err(ApiFailure::offline_unavailable(format!(
                "media for {key} is not cached"
            )));
        }
        None => {
            let detail = state
                .music
                .track_detail(provider, &track_id)
                .await
                .map_err(|error| track_detail_failure(&state, provider, error))?;
            core_track(detail.track)
        }
    };
    let source = select_media_source(&track, query.format.as_deref())?;
    if provider == ProviderId::Local {
        let path = source.url.strip_prefix("file://").unwrap_or(&source.url);
        let path = std::path::PathBuf::from(path);
        if !path.is_file() {
            return Err(ApiFailure::not_found(format!(
                "local file is missing for {key}"
            )));
        }
        return serve_media_file(path, source.mime.as_deref(), &headers).await;
    }
    if let Some(path) = state.cache.cached_file(provider, &track_id, &source) {
        return serve_media_file(path, source.mime.as_deref(), &headers).await;
    }
    if offline {
        return Err(ApiFailure::offline_unavailable(format!(
            "media for {key} is not cached"
        )));
    }
    let url = Url::parse(&source.url)
        .map_err(|error| ApiFailure::bad_request(format!("invalid media URL: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ApiFailure::bad_request(
            "media URL must use http or https".to_string(),
        ));
    }
    let location = HeaderValue::from_str(&source.url)
        .map_err(|_| ApiFailure::bad_request("invalid media URL".to_string()))?;
    let mut response = StatusCode::FOUND.into_response();
    response.headers_mut().insert(header::LOCATION, location);
    Ok(response)
}

/// Queue one selected media format for the download cache.
async fn cache_track_media<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath((provider, track_id)): AxumPath<(String, String)>,
    Query(query): Query<MediaQuery>,
) -> Result<Json<OkResponse>, ApiFailure> {
    let provider = path_provider(&state, &provider)?;
    let key = TrackKey::new(provider, track_id.clone());
    if !key.validate() {
        return Err(ApiFailure::bad_request(format!("invalid track ID {key}")));
    }
    if matches!(provider, ProviderId::Local | ProviderId::Tidal) {
        return Err(ApiFailure::bad_request(format!(
            "{provider} tracks do not use the download cache"
        )));
    }
    let offline = state.settings.offline() && offline_uses_cached_index(provider);
    let track = match state.cache.sidecar_track(provider, &track_id) {
        Some(track) => track,
        None if offline => {
            return Err(ApiFailure::offline_unavailable(format!(
                "media for {key} is not cached"
            )));
        }
        None => {
            let detail = state
                .music
                .track_detail(provider, &track_id)
                .await
                .map_err(|error| track_detail_failure(&state, provider, error))?;
            core_track(detail.track)
        }
    };
    let source = select_media_source(&track, query.format.as_deref())?;
    if state
        .cache
        .cached_file(provider, &track_id, &source)
        .is_some()
    {
        return Ok(Json(OkResponse { ok: true }));
    }
    if offline {
        return Err(ApiFailure::offline_unavailable(format!(
            "media for {key} is not cached"
        )));
    }
    let mut selected = track;
    selected.source = Some(Box::new(source));
    state
        .downloads
        .queue_tracks(std::slice::from_ref(&selected));
    Ok(Json(OkResponse { ok: true }))
}

/// Parse one HTTP byte range for a file of `len` bytes.
fn parse_byte_range(raw: &str, len: u64) -> Result<(u64, u64), ()> {
    let spec = raw.strip_prefix("bytes=").ok_or(())?;
    if spec.contains(',') || len == 0 {
        return Err(());
    }
    let (start_raw, end_raw) = spec.split_once('-').ok_or(())?;
    if start_raw.is_empty() {
        let suffix = end_raw.parse::<u64>().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        return Ok((len.saturating_sub(suffix), len - 1));
    }
    let start = start_raw.parse::<u64>().map_err(|_| ())?;
    if start >= len {
        return Err(());
    }
    let end = if end_raw.is_empty() {
        len - 1
    } else {
        end_raw.parse::<u64>().map_err(|_| ())?.min(len - 1)
    };
    if end < start {
        return Err(());
    }
    Ok((start, end))
}

/// Serve one local file with one HTTP byte range.
async fn serve_media_file(
    path: std::path::PathBuf,
    mime: Option<&str>,
    headers: &HeaderMap,
) -> Result<Response, ApiFailure> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|error| ApiFailure::not_found(format!("media file is missing: {error}")))?;
    if !metadata.is_file() {
        return Err(ApiFailure::not_found(
            "media path is not a file".to_string(),
        ));
    }
    let len = metadata.len();
    let content_type = mime
        .map(str::to_string)
        .or_else(|| {
            mime_guess::from_path(&path)
                .first()
                .map(|value| value.to_string())
        })
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let (status, start, end) = match range {
        Some(raw) => match parse_byte_range(raw, len) {
            Ok((start, end)) => (StatusCode::PARTIAL_CONTENT, start, end),
            Err(()) => {
                let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                if let Ok(value) = HeaderValue::from_str(&format!("bytes */{len}")) {
                    response.headers_mut().insert(header::CONTENT_RANGE, value);
                }
                return Ok(response);
            }
        },
        None if len == 0 => (StatusCode::OK, 0, 0),
        None => (StatusCode::OK, 0, len - 1),
    };
    let content_len = if len == 0 { 0 } else { end - start + 1 };
    let mut file = tokio::fs::File::open(&path)
        .await
        .map_err(|error| ApiFailure::not_found(format!("media file is missing: {error}")))?;
    if start > 0 {
        file.seek(io::SeekFrom::Start(start))
            .await
            .map_err(|error| ApiFailure::internal(format!("could not seek media: {error}")))?;
    }
    let body = if content_len == 0 {
        axum::body::Body::empty()
    } else {
        let stream = async_stream::stream! {
            let mut remaining = content_len;
            let mut buffer = vec![0u8; 64 * 1024];
            while remaining > 0 {
                let limit = remaining.min(buffer.len() as u64) as usize;
                match file.read(&mut buffer[..limit]).await {
                    Ok(0) => break,
                    Ok(read) => {
                        remaining -= read as u64;
                        yield Ok::<_, std::io::Error>(axum::body::Bytes::copy_from_slice(&buffer[..read]));
                    }
                    Err(error) => {
                        yield Err(error);
                        break;
                    }
                }
            }
        };
        axum::body::Body::from_stream(stream)
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(value) = HeaderValue::from_str(&content_len.to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    if status == StatusCode::PARTIAL_CONTENT
        && let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{len}"))
    {
        headers.insert(header::CONTENT_RANGE, value);
    }
    Ok(response)
}

/// Technical facts for one track.
async fn track_stats<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath((provider, track_id)): AxumPath<(String, String)>,
) -> Result<Json<TrackStats>, ApiFailure> {
    let provider = path_provider(&state, &provider)?;
    let key = TrackKey::new(provider, track_id.clone());
    if !key.validate() {
        return Err(ApiFailure::bad_request(format!("invalid track ID {key}")));
    }

    let track = if let Some(track) = state
        .cache
        .cached_tracks(provider)
        .into_iter()
        .find(|track| track.track_id == track_id)
    {
        cached_track_dto(&track)
    } else {
        if state.settings.offline() && offline_uses_cached_index(provider) {
            return Err(ApiFailure::offline_unavailable(format!(
                "track {provider}:{track_id} is not cached"
            )));
        }
        state
            .music
            .track_detail(provider, &track_id)
            .await
            .map_err(|error| track_detail_failure(&state, provider, error))?
            .track
    };

    let file = stats_file(&state, &track);
    let audio = match file.as_ref() {
        Some(file) => {
            let path = std::path::PathBuf::from(&file.path);
            match tokio::task::spawn_blocking(move || player::probe_audio(&path)).await {
                Ok(Ok(facts)) => Some(TrackAudioStats {
                    container: facts.container,
                    codec: facts.codec,
                    bitrate_kbps: facts.bitrate_kbps,
                    sample_rate: facts.sample_rate,
                    channels: facts.channels,
                    bits_per_sample: facts.bits_per_sample,
                    duration_secs: facts.duration_secs,
                }),
                _ => None,
            }
        }
        None => None,
    };
    let source = track.source.as_deref().map(|source| {
        let mut source = source.clone();
        source.url = redact_url(&source.url);
        source
    });

    let (playback, history) = {
        let playback = state.playback.lock().await;
        let snapshot = playback.snapshot();
        let queue = playback.queue_snapshot();
        let is_current = snapshot
            .current
            .as_ref()
            .is_some_and(|current| current.key() == key);
        let queue_index = queue.items.iter().position(|item| item.track.key() == key);
        let entries: Vec<_> = playback
            .history()
            .into_iter()
            .filter(|entry| entry.provider == provider && entry.track_id == track_id)
            .collect();
        let last = entries.first();
        let playback_stats = TrackPlaybackStats {
            mode: state.settings.mode(provider),
            state: match snapshot.status {
                PlaybackStatus::Stopped => PlaybackState::Stopped,
                PlaybackStatus::Playing => PlaybackState::Playing,
                PlaybackStatus::Paused => PlaybackState::Paused,
            },
            source_kind: if is_current {
                snapshot.source_kind
            } else {
                None
            },
            position_secs: if is_current {
                snapshot.position_secs
            } else {
                0.0
            },
            saved_position_secs: playback
                .saved_position(&key)
                .map(|position| position.as_secs_f64()),
            queue_index,
        };
        let history = TrackHistoryStats {
            play_count: entries.len() as u32,
            last_played_at: last.map(|entry| entry.started_at),
            last_completed: last.map(|entry| entry.completed),
            last_played_secs: last.map(|entry| entry.played_secs),
        };
        (playback_stats, history)
    };

    Ok(Json(TrackStats {
        track,
        source,
        file,
        audio,
        playback,
        history,
    }))
}

/// The local file behind one track.
fn stats_file<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    track: &Track,
) -> Option<TrackFileStats> {
    let key = TrackKey::new(track.provider, track.track_id.clone());
    let (path, sidecar) = if track.provider == ProviderId::Local {
        let source = track.source.as_ref()?;
        let path = source.url.strip_prefix("file://").unwrap_or(&source.url);
        (std::path::PathBuf::from(path), None)
    } else {
        let path = state.cache.audio_path(track.provider, &track.track_id)?;
        let sidecar = state.cache.sidecar_path(track.provider, &track.track_id);
        (path, sidecar)
    };
    let metadata = std::fs::metadata(&path).ok()?;
    let cached = if track.provider == ProviderId::Local {
        metadata.is_file() && metadata.len() > 0
    } else {
        state.cache.is_cached(&key)
    };
    let modified_unix = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs());
    Some(TrackFileStats {
        path: path.display().to_string(),
        sidecar_path: sidecar.map(|path| path.display().to_string()),
        size_bytes: metadata.len(),
        modified_unix,
        cached,
    })
}

/// Remove a URL query and fragment. Keep a local file URL.
fn redact_url(raw: &str) -> String {
    if let Ok(mut url) = url::Url::parse(raw) {
        if url.scheme() == "file" {
            return raw.to_string();
        }
        url.set_query(None);
        url.set_fragment(None);
        let _ = url.set_username("");
        let _ = url.set_password(None);
        return url.to_string();
    }
    raw.split('?').next().unwrap_or(raw).to_string()
}

/// Set the like state of one track. The provider must report the
/// `track_like` capability, and the account must be signed in.
async fn set_track_like<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath((provider, track_id)): AxumPath<(String, String)>,
    Json(request): Json<SetTrackLikeRequest>,
) -> Result<Json<OkResponse>, ApiFailure> {
    ensure_online(&state)?;
    let provider = path_provider(&state, &provider)?;
    if !provider.validate_id(&track_id) {
        return Err(ApiFailure::bad_request(format!(
            "invalid track ID {provider}:{track_id}"
        )));
    }
    if !recvrd_api::ProviderCapabilities::for_provider(provider).track_like {
        return Err(ApiFailure::bad_request(format!(
            "provider {provider} does not support track likes"
        )));
    }
    state
        .music
        .set_track_like(provider, &track_id, request.liked)
        .await
        .map_err(|error| edit_failure(&state, error))?;
    Ok(Json(OkResponse { ok: true }))
}

/// Serve a cached cover image.
async fn cover<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    AxumPath((provider, track_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiFailure> {
    let Ok(provider) = provider.parse::<ProviderId>() else {
        return Err(ApiFailure::not_found(format!(
            "unknown provider {provider}"
        )));
    };
    let key = TrackKey::new(provider, track_id);
    if state.settings.offline()
        && key.provider != ProviderId::Local
        && key.validate()
        && state.artwork.cached_path(&key).is_none()
    {
        return Err(ApiFailure::offline_unavailable(format!(
            "cover art for {key} is not cached"
        )));
    }
    let Some(path) = state.artwork.ensure(&key).await else {
        let message = if key.validate() {
            format!("cover art for {key} is not available")
        } else {
            format!("invalid track ID {key}")
        };
        return Err(ApiFailure::not_found(message));
    };
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|error| ApiFailure::internal(format!("could not read cover art: {error}")))?;
    let etag = format!("\"{key}-{}\"", bytes.len());
    let content_type = cover_content_type(&bytes);
    let matches = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        == Some(etag.as_str());
    if matches {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        set_cover_headers(response.headers_mut(), &etag, content_type);
        return Ok(response);
    }
    let mut response = bytes.into_response();
    set_cover_headers(response.headers_mut(), &etag, content_type);
    Ok(response)
}

/// Return the image type for the cover bytes.
fn cover_content_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else {
        "application/octet-stream"
    }
}

fn set_cover_headers(headers: &mut HeaderMap, etag: &str, content_type: &'static str) {
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=604800, immutable"),
    );
    if let Ok(value) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, value);
    }
}

async fn queue<S: AudioSink + Send + 'static>(State(state): State<AppState<S>>) -> Json<ApiQueue> {
    let playback = state.playback.lock().await;
    Json(api_queue(&playback.queue_snapshot()))
}

/// Listen history, newest first.
async fn history<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Json<Vec<ApiHistoryEntry>> {
    let playback = state.playback.lock().await;
    Json(playback.history().iter().map(api_history_entry).collect())
}

fn api_history_entry(entry: &recvrd_core::HistoryEntry) -> ApiHistoryEntry {
    ApiHistoryEntry {
        provider: entry.provider,
        track_id: entry.track_id.clone(),
        title: entry.title.clone(),
        artist: entry.author.clone(),
        album: entry.album.clone(),
        duration: entry.duration.clone(),
        started_at: entry.started_at,
        played_secs: entry.played_secs,
        completed: entry.completed,
    }
}

async fn play_playlist<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<PlayPlaylistRequest>,
) -> Result<Json<Status>, ApiFailure> {
    let provider = request.provider;
    let offline = state.settings.offline() && offline_uses_cached_index(provider);
    let tracks = if offline {
        cached_playlist_detail(&state, provider, &request.playlist_id)
            .map(|detail| detail.tracks)
            .ok_or_else(|| {
                ApiFailure::offline_unavailable(format!(
                    "playlist {} is not cached for {provider}",
                    request.playlist_id
                ))
            })?
    } else {
        state
            .music
            .playlist(provider, &request.playlist_id)
            .await
            .map_err(|error| provider_failure(&state, provider, error))?
    };
    if tracks.is_empty() {
        return Err(ApiFailure::bad_request("playlist has no tracks"));
    }
    let tracks: Vec<_> = tracks.into_iter().map(core_track).collect();
    let mut playback = state.playback.lock().await;
    playback
        .play_playlist(tracks)
        .await
        .map_err(playback_failure)?;
    let downloads = playback.download_window(2);
    if !downloads.is_empty() {
        state.downloads.queue_playlist(&downloads);
    }
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

async fn play_track<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<PlayTrackRequest>,
) -> Result<Json<Status>, ApiFailure> {
    let key = track_key(&request.track);
    if !key.validate() {
        return Err(ApiFailure::bad_request(format!("invalid track ID {key}")));
    }
    let track = core_track(request.track);
    let mode = state.settings.mode(track.provider);
    let offline = state.settings.offline();
    let autoplay = request.play.unwrap_or(true);
    let mut playback = state.playback.lock().await;
    if autoplay {
        playback
            .play_track(track.clone())
            .await
            .map_err(playback_failure)?;
    } else {
        playback
            .prepare_track(track.clone())
            .map_err(playback_failure)?;
    }
    if autoplay && !offline && mode != PlaybackMode::Stream && track.provider != ProviderId::Local {
        state.downloads.queue_tracks(std::slice::from_ref(&track));
    }
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

/// Switch the current track to one of its media formats without
/// restarting the queue or the track. Keep the position and play state.
async fn play_format<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<PlayFormatRequest>,
) -> Result<Json<Status>, ApiFailure> {
    let position = match request.position_secs {
        Some(secs) => Some(Duration::try_from_secs_f64(secs).map_err(|_| {
            ApiFailure::bad_request("position must be a finite number of seconds >= 0")
        })?),
        None => None,
    };
    let mut playback = state.playback.lock().await;
    let track = playback
        .select_format(&request.format_id, position, request.play)
        .await
        .map_err(playback_failure)?;
    let mode = state.settings.mode(track.provider);
    let offline = state.settings.offline();
    if playback.snapshot().status == PlaybackStatus::Playing
        && !offline
        && mode != PlaybackMode::Stream
        && track.provider != ProviderId::Local
        && track.provider != ProviderId::Tidal
    {
        state.downloads.queue_tracks(std::slice::from_ref(&track));
    }
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

async fn queue_add<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<QueueRequest>,
) -> Result<Json<ApiQueue>, ApiFailure> {
    let key = track_key(&request.track);
    if !key.validate() {
        return Err(ApiFailure::bad_request(format!("invalid track ID {key}")));
    }
    let position = request.position.unwrap_or_default();
    let track = core_track(request.track);
    let mode = state.settings.mode(track.provider);
    if !state.settings.offline()
        && mode != PlaybackMode::Stream
        && track.provider != ProviderId::Local
    {
        state.downloads.queue_tracks(std::slice::from_ref(&track));
    }
    let mut playback = state.playback.lock().await;
    match position {
        QueuePosition::Next => playback.enqueue_next(track),
        QueuePosition::Last => playback.enqueue(track),
    }
    Ok(Json(api_queue(&playback.queue_snapshot())))
}

async fn mute_output<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<MuteRequest>,
) -> Result<Json<Status>, ApiFailure> {
    let mut playback = state.playback.lock().await;
    playback
        .set_output_muted(request.muted)
        .map_err(playback_failure)?;
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

async fn pause<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Result<Json<Status>, ApiFailure> {
    let mut playback = state.playback.lock().await;
    playback.pause().map_err(playback_failure)?;
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

async fn resume<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Result<Json<Status>, ApiFailure> {
    let mut playback = state.playback.lock().await;
    playback.play().await.map_err(playback_failure)?;
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

async fn next<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Result<Json<Status>, ApiFailure> {
    let mut playback = state.playback.lock().await;
    playback.next_track().await.map_err(playback_failure)?;
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

async fn previous<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Result<Json<Status>, ApiFailure> {
    let mut playback = state.playback.lock().await;
    playback.previous_track().await.map_err(playback_failure)?;
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

async fn volume<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<VolumeRequest>,
) -> Result<Json<Status>, ApiFailure> {
    let mut playback = state.playback.lock().await;
    playback
        .set_volume(request.volume)
        .map_err(playback_failure)?;
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

async fn seek<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<SeekRequest>,
) -> Result<Json<Status>, ApiFailure> {
    let position = match Duration::try_from_secs_f64(request.position_secs) {
        Ok(position) => position,
        Err(_) => {
            return Err(ApiFailure::bad_request(
                "position must be a finite number of seconds >= 0",
            ));
        }
    };
    let mut playback = state.playback.lock().await;
    playback
        .handle_command(PlaybackCommand::Seek(position))
        .await
        .map_err(playback_failure)?;
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

async fn shuffle<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<ShuffleRequest>,
) -> Result<Json<Status>, ApiFailure> {
    let mut playback = state.playback.lock().await;
    playback.set_shuffle(request.enabled);
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

async fn repeat<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<RepeatRequest>,
) -> Result<Json<Status>, ApiFailure> {
    let mut playback = state.playback.lock().await;
    playback.set_repeat(core_repeat(request.repeat));
    Ok(Json(status_from_parts(
        &state,
        &playback.snapshot(),
        &playback.queue_snapshot(),
    )))
}

async fn retry_download<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<RetryDownloadRequest>,
) -> Result<StatusCode, ApiFailure> {
    ensure_online(&state)?;
    let key = TrackKey::new(request.provider, request.track_id.clone());
    if state.downloads.retry(&key) {
        Ok(StatusCode::ACCEPTED)
    } else {
        Err(ApiFailure::not_found(format!(
            "no queued track with track ID {key}"
        )))
    }
}

/// Report the sizes of the download and cover caches, from disk.
async fn cache_status<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Json<CacheSizes> {
    Json(state.cache.sizes())
}

/// List the complete downloads for one provider, from the
/// metadata sidecars. The endpoint makes no provider call.
async fn cached_tracks<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Query(query): Query<ProviderQuery>,
) -> Result<Json<Vec<Track>>, ApiFailure> {
    let provider = parse_provider(query.provider, &state.providers)?;
    Ok(Json(cached_tracks_dto(
        &state.cache.cached_tracks(provider),
    )))
}

/// List the cached playlists for one provider, grouped by
/// channel. The endpoint makes no provider call.
async fn cached_playlists<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Query(query): Query<ProviderQuery>,
) -> Result<Json<Vec<PlaylistDetail>>, ApiFailure> {
    let provider = parse_provider(query.provider, &state.providers)?;
    let feeds = rss_link_feeds(&state, provider);
    let playlists: Vec<PlaylistDetail> = state
        .cache
        .cached_playlists(provider)
        .iter()
        .map(|group| {
            let mut playlist = cached_playlist_dto(group);
            apply_external_playlist_link(&feeds, &mut playlist);
            PlaylistDetail {
                playlist,
                tracks: cached_tracks_dto(&group.tracks),
            }
        })
        .collect();
    Ok(Json(playlists))
}

/// Delete cached files for the requested scope and reset the queue
/// download statuses. Active downloads stop before their files are
/// deleted. The file of the current track is kept, and the track is
/// queued again when its file is missing and its provider uses a
/// download mode, so a download in progress resumes and the current
/// track keeps playing. Playlists, the queue, the playback state and
/// the settings are kept.
async fn cache_clean<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<CacheCleanRequest>,
) -> Json<CacheCleanResult> {
    let scope = request.scope;
    let cleans_downloads = scope == CacheScope::Downloads || scope == CacheScope::All;
    let current_track = {
        let playback = state.playback.lock().await;
        let snapshot = playback.queue_snapshot();
        snapshot
            .current
            .and_then(|index| snapshot.items.get(index))
            .map(|item| item.track.clone())
    };
    let current_key = current_track.as_ref().map(|track| track.key());
    if cleans_downloads {
        state.downloads.stop_all_downloads();
    }
    let result = state.cache.clean(scope, current_key.as_ref());
    if cleans_downloads {
        state.downloads.reset_statuses();
        {
            let mut playback = state.playback.lock().await;
            playback.reset_download_statuses(current_key.as_ref());
        }
        if let Some(track) = current_track
            && track.provider != ProviderId::Local
            && track.provider != ProviderId::Tidal
            && state.settings.mode(track.provider) != PlaybackMode::Stream
            && !state.cache.is_cached(&track.key())
        {
            state.downloads.queue_tracks(std::slice::from_ref(&track));
        }
    }
    Json(result)
}

async fn queue_clear<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Result<Json<ApiQueue>, ApiFailure> {
    let mut playback = state.playback.lock().await;
    playback.clear().map_err(playback_failure)?;
    Ok(Json(api_queue(&playback.queue_snapshot())))
}

async fn queue_reorder<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<ReorderQueueRequest>,
) -> Result<Json<ApiQueue>, ApiFailure> {
    let mut playback = state.playback.lock().await;
    if !playback.move_item(request.from, request.to) {
        return Err(ApiFailure::bad_request("invalid queue indices"));
    }
    Ok(Json(api_queue(&playback.queue_snapshot())))
}

async fn queue_remove<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<RemoveQueueRequest>,
) -> Result<Json<ApiQueue>, ApiFailure> {
    let mut playback = state.playback.lock().await;
    if request.index >= playback.queue_snapshot().items.len() {
        return Err(ApiFailure::bad_request("invalid queue index"));
    }
    playback
        .remove(request.index)
        .await
        .map_err(playback_failure)?;
    Ok(Json(api_queue(&playback.queue_snapshot())))
}

async fn queue_play_next<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    Json(request): Json<PlayNextRequest>,
) -> Result<Json<ApiQueue>, ApiFailure> {
    let mut playback = state.playback.lock().await;
    let current = playback.queue_snapshot().current.unwrap_or(0);
    let target = (current + 1).min(playback.queue_snapshot().items.len().saturating_sub(1));
    if !playback.move_item(request.index, target) {
        return Err(ApiFailure::bad_request("invalid queue index"));
    }
    Ok(Json(api_queue(&playback.queue_snapshot())))
}

/// Wait until the daemon starts to stop. A missing channel never ends.
async fn wait_for_shutdown(shutdown: Option<tokio::sync::watch::Receiver<bool>>) {
    let Some(mut shutdown) = shutdown else {
        std::future::pending::<()>().await;
        return;
    };
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}

async fn events<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> impl IntoResponse {
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .or(query.last_event_id);
    let subscription = state.events.subscribe_since(last_event_id);
    let snapshot_status = status_from_parts(
        &state,
        &subscription.snapshot.playback,
        &subscription.snapshot.queue,
    );
    let snapshot_queue = api_queue(&subscription.snapshot.queue);
    let stream_state = state.clone();
    let shutdown = state.shutdown.clone();

    let stream = async_stream::stream! {
        let mut last_sent = if subscription.needs_snapshot {
            let snapshot = Event {
                id: subscription.latest_id,
                event: EventKind::Snapshot {
                    status: Box::new(snapshot_status),
                    queue: snapshot_queue,
                },
            };
            yield Ok::<SseEvent, Infallible>(SseEvent::default()
                .event("snapshot")
                .id(subscription.latest_id.to_string())
                .json_data(snapshot)
                .expect("snapshot serializes"));
            subscription.latest_id
        } else {
            last_event_id.unwrap_or(0)
        };

        for envelope in subscription.replay {
            last_sent = envelope.id;
            if let Some(event) = api_event(envelope.event) {
                let payload = Event {
                    id: envelope.id,
                    event,
                };
                yield Ok::<SseEvent, Infallible>(SseEvent::default()
                    .id(envelope.id.to_string())
                    .json_data(payload)
                    .expect("event serializes"));
            }
        }

        let mut receiver = subscription.receiver;
        // Named heartbeat, sent when the stream would otherwise be idle.
        // It carries no id, so it never advances the client's Last-Event-ID
        // and never changes replay. The axum comment keep-alive below is
        // kept for proxies; comments never reach EventSource listeners.
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        // The first tick of an interval completes immediately; consume it
        // so the first heartbeat is 15 s after the stream starts.
        heartbeat.tick().await;
        let mut snapshot_backoff = SnapshotBackoff::default();
        loop {
            tokio::select! {
                _ = wait_for_shutdown(shutdown.clone()) => break,
                result = receiver.recv() => match result {
                    Ok(envelope) => {
                        // The receiver is subscribed before history is read, so an
                        // event published in that window can be replayed twice.
                        if envelope.id <= last_sent {
                            continue;
                        }
                        last_sent = envelope.id;
                        if let Some(event) = api_event(envelope.event) {
                            let payload = Event {
                                id: envelope.id,
                                event,
                            };
                            yield Ok::<SseEvent, Infallible>(SseEvent::default()
                                .id(envelope.id.to_string())
                                .json_data(payload)
                                .expect("event serializes"));
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                        // The client missed events it can no longer replay.
                        // Space snapshot resends so a slow client cannot make
                        // the daemon serialize full queues in a tight loop.
                        let wait = snapshot_backoff.reserve(Instant::now());
                        if !wait.is_zero() {
                            tokio::select! {
                                _ = wait_for_shutdown(shutdown.clone()) => break,
                                _ = tokio::time::sleep(wait) => {}
                            }
                        }
                        log::warn!("SSE client lagged by {count} events; resending snapshot");
                        let fresh = stream_state.events.snapshot();
                        let fresh_status =
                            status_from_parts(&stream_state, &fresh.playback, &fresh.queue);
                        let fresh_queue = api_queue(&fresh.queue);
                        let latest = stream_state.events.latest_id();
                        let snapshot = Event {
                            id: latest,
                            event: EventKind::Snapshot {
                                status: Box::new(fresh_status),
                                queue: fresh_queue,
                            },
                        };
                        yield Ok::<SseEvent, Infallible>(SseEvent::default()
                            .event("snapshot")
                            .id(latest.to_string())
                            .json_data(snapshot)
                            .expect("snapshot serializes"));
                        last_sent = latest;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                _ = heartbeat.tick() => {
                    yield Ok::<SseEvent, Infallible>(
                        SseEvent::default().event("heartbeat").data("{}"),
                    );
                }
            }
        }
    };

    let sse = Sse::new(stream).keep_alive(KeepAlive::default());
    (
        [(
            axum::http::header::HeaderName::from_static("x-accel-buffering"),
            "no",
        )],
        sse,
    )
}

/// Stream audio spectrum frames for the full player.
async fn visualizer_events<S: AudioSink + Send + 'static>(
    State(state): State<AppState<S>>,
) -> Result<
    Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>> + Send + 'static>,
    ApiFailure,
> {
    if player::visualizer_frame().is_none() {
        return Err(ApiFailure::not_found("the visualizer is not available"));
    }
    let shutdown = state.shutdown.clone();
    let guard = player::VisualizerGuard::new();
    let stream = async_stream::stream! {
        let _guard = guard;
        let mut ticker = tokio::time::interval(Duration::from_millis(33));
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let Some(frame) = player::visualizer_frame() else { break; };
                    let data = serde_json::to_string(&VisualizerFrame {
                        bands: frame.bands,
                        peak: frame.peak,
                    })
                    .unwrap_or_default();
                    yield Ok::<SseEvent, Infallible>(
                        SseEvent::default().event("visualizer").data(data),
                    );
                }
                _ = wait_for_shutdown(shutdown.clone()) => break,
            }
        }
    };
    Ok(Sse::new(stream))
}

/// Parse the bind IP and combine it with the port. An IPv6 address
/// needs `SocketAddr::new`; formatting `{bind}:{port}` does not work.
fn bind_addr(bind: &str, port: u16) -> io::Result<SocketAddr> {
    let ip = bind.parse::<std::net::IpAddr>().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid bind address {bind}:{port}: {error}"),
        )
    })?;
    Ok(SocketAddr::new(ip, port))
}

#[allow(clippy::too_many_arguments)]
pub async fn serve<S: AudioSink + Send + 'static>(
    bind: &str,
    port: u16,
    auth: AuthStatus,
    music: Arc<dyn MusicApi>,
    playback: Arc<Mutex<PlaybackService<S>>>,
    downloads: Arc<dyn DownloadControl>,
    artwork: Arc<ArtworkCache>,
    cache: Arc<CacheService>,
    commands: UnboundedSender<PlaybackCommand>,
    dbus: bool,
    rss: Arc<RssProvider>,
    tidal: Option<Arc<TidalProvider>>,
    local_playlists: Arc<LocalPlaylistStore>,
    providers: Vec<ProviderId>,
    settings: Arc<PlaybackSettingsStore>,
) -> io::Result<()> {
    let addr = bind_addr(bind, port)?;

    let (events, audio) = {
        let service = playback.lock().await;
        (service.events(), service.audio_output())
    };
    if dbus {
        match crate::mpris::spawn(commands, events.clone(), artwork.clone()) {
            Ok(_) => log::info!("MPRIS media controls enabled"),
            Err(error) => log::warn!("MPRIS unavailable: {error}"),
        }
    }

    let listener = TcpListener::bind(addr)
        .await
        .map_err(|error| io::Error::new(error.kind(), format!("failed to bind {addr}: {error}")))?;
    let local_addr = listener.local_addr()?;
    println!("recvrd listening on http://{local_addr}");

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let state = AppState::new(
        auth,
        music,
        playback,
        events,
        downloads,
        artwork,
        cache,
        rss,
        tidal,
        local_playlists,
        providers,
        settings,
        Some(shutdown_rx.clone()),
        audio,
    );
    let serve = axum::serve(listener, router(state))
        .with_graceful_shutdown(wait_for_shutdown(Some(shutdown_rx)));
    serve_until_shutdown(serve, shutdown_signal(shutdown_tx)).await
}

/// Serve HTTP until a shutdown signal arrives.
///
/// After the signal, wait at most `SHUTDOWN_TIMEOUT` for open connections
/// to close.
async fn serve_until_shutdown<F, S>(serve: F, shutdown: S) -> io::Result<()>
where
    F: std::future::IntoFuture<Output = io::Result<()>>,
    S: std::future::Future<Output = ()>,
{
    let serve = std::future::IntoFuture::into_future(serve);
    tokio::pin!(serve);
    tokio::select! {
        result = serve.as_mut() => result,
        _ = shutdown => {
            match tokio::time::timeout(SHUTDOWN_TIMEOUT, serve.as_mut()).await {
                Ok(result) => result,
                Err(_) => {
                    log::warn!(
                        "recvrd did not stop its HTTP listener within {}s; closing remaining connections",
                        SHUTDOWN_TIMEOUT.as_secs()
                    );
                    Ok(())
                }
            }
        }
    }
}

async fn shutdown_signal(shutdown: tokio::sync::watch::Sender<bool>) {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl-C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    log::info!("shutdown signal received");
    let _ = shutdown.send(true);
}

fn status_from_parts<S: AudioSink + Send + 'static>(
    state: &AppState<S>,
    playback: &PlaybackSnapshot,
    queue: &QueueSnapshot,
) -> Status {
    let default_provider = ProviderId::default_for(&state.providers);
    Status {
        name: "recvrd".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        status: "ok".to_string(),
        uptime_seconds: state.started_at.elapsed().as_secs(),
        auth: provider_auth(state, default_provider),
        playback: api_playback(playback),
        queue_length: queue.items.len(),
        downloads: api_download_summary(state.downloads.summary()),
        offline: state.settings.offline(),
        providers: state.providers.clone(),
        default_provider,
        audio_sample_rate: state.audio.map(|audio| audio.sample_rate),
        audio_format: state.audio.map(|audio| audio.format.as_str().to_string()),
    }
}

fn api_download_summary(summary: download_manager::DownloadSummary) -> DownloadSummary {
    DownloadSummary {
        queued: summary.queued,
        active: summary.active,
        completed: summary.completed,
        retrying: summary.retrying,
        failed: summary.failed,
    }
}

fn api_auth(auth: &AuthStatus) -> ApiAuthStatus {
    ApiAuthStatus {
        state: match auth.state {
            CoreAuthState::Ok => AuthState::Ok,
            CoreAuthState::Missing => AuthState::Missing,
            CoreAuthState::Invalid => AuthState::Invalid,
            CoreAuthState::Expired => AuthState::Expired,
        },
        source: auth.source.as_ref().map(|path| path.display().to_string()),
        message: auth.message.clone(),
    }
}

fn api_playback(snapshot: &PlaybackSnapshot) -> ApiPlaybackSnapshot {
    ApiPlaybackSnapshot {
        state: match snapshot.status {
            PlaybackStatus::Stopped => PlaybackState::Stopped,
            PlaybackStatus::Playing => PlaybackState::Playing,
            PlaybackStatus::Paused => PlaybackState::Paused,
        },
        current: snapshot.current.as_ref().map(api_track),
        position_secs: snapshot.position_secs,
        volume: snapshot.volume,
        repeat: api_repeat(snapshot.repeat),
        shuffle: snapshot.shuffle,
        source_kind: snapshot.source_kind,
    }
}

fn api_queue(queue: &QueueSnapshot) -> ApiQueue {
    ApiQueue {
        items: queue
            .items
            .iter()
            .map(|item| ApiQueueItem {
                track: api_track(&item.track),
                download: api_download(item.download),
            })
            .collect(),
        current: queue.current,
        repeat: api_repeat(queue.repeat),
        shuffle: queue.shuffle,
    }
}

fn api_track(track: &recvrd_core::Track) -> Track {
    Track {
        provider: track.provider,
        track_id: track.track_id.clone(),
        title: track.title.clone(),
        artist: track.author.clone(),
        album: track.album.clone(),
        duration: track.duration.clone(),
        source: track.source.clone(),
        formats: track.formats.clone(),
        metadata: track.metadata.clone(),
        // The queue does not carry the flag. List responses set it.
        cached: false,
        liked: track.liked,
    }
}

fn api_download(status: common_structs::MusicDownloadStatus) -> DownloadStatus {
    match status {
        common_structs::MusicDownloadStatus::NotDownloaded => DownloadStatus::NotDownloaded,
        common_structs::MusicDownloadStatus::Downloaded => DownloadStatus::Downloaded,
        common_structs::MusicDownloadStatus::Downloading(progress) => DownloadStatus::Downloading {
            progress: progress.min(100) as u8,
        },
        common_structs::MusicDownloadStatus::Retrying(attempt) => {
            DownloadStatus::Retrying { attempt }
        }
        common_structs::MusicDownloadStatus::DownloadFailed => {
            DownloadStatus::Failed { message: None }
        }
    }
}

fn api_repeat(repeat: CoreRepeatMode) -> ApiRepeatMode {
    match repeat {
        CoreRepeatMode::Off => ApiRepeatMode::Off,
        CoreRepeatMode::One => ApiRepeatMode::One,
        CoreRepeatMode::All => ApiRepeatMode::All,
    }
}

fn core_repeat(repeat: ApiRepeatMode) -> CoreRepeatMode {
    match repeat {
        ApiRepeatMode::Off => CoreRepeatMode::Off,
        ApiRepeatMode::One => CoreRepeatMode::One,
        ApiRepeatMode::All => CoreRepeatMode::All,
    }
}

fn api_event(event: CoreEvent) -> Option<EventKind> {
    match event {
        CoreEvent::Playback(snapshot) => Some(EventKind::Playback {
            playback: api_playback(&snapshot),
        }),
        CoreEvent::Queue(queue) => Some(EventKind::Queue {
            queue: api_queue(&queue),
        }),
        CoreEvent::DownloadStatus { track_id, status } => Some(EventKind::Download {
            provider: track_id.provider,
            track_id: track_id.id,
            status: api_download(status),
        }),
        CoreEvent::TrackEnded { track_id } => Some(EventKind::TrackEnded {
            provider: track_id.provider,
            track_id: track_id.id,
        }),
        CoreEvent::Error { message } => Some(EventKind::Error {
            error: ApiError {
                code: "core_error".to_string(),
                message,
            },
        }),
        CoreEvent::Offline { enabled } => Some(EventKind::Offline { enabled }),
        CoreEvent::LibraryChanged => Some(EventKind::LibraryChanged),
    }
}

fn playback_failure(error: PlaybackError) -> ApiFailure {
    match error {
        PlaybackError::NoCurrentTrack => ApiFailure::bad_request("no current track"),
        PlaybackError::IndexOutOfBounds => ApiFailure::bad_request("queue index out of bounds"),
        PlaybackError::InvalidPosition => ApiFailure::bad_request("invalid seek position"),
        PlaybackError::UnsupportedMode(message) => ApiFailure::bad_request(message),
        PlaybackError::UnknownFormat(format_id) => {
            ApiFailure::bad_request(format!("unknown media format {format_id}"))
        }
        PlaybackError::NotCached => {
            ApiFailure::offline_unavailable("track is not cached for offline mode")
        }
        PlaybackError::Sink(message) => {
            let lower = message.to_ascii_lowercase();
            if lower.contains("session expired") || lower.contains("login is required") {
                ApiFailure::auth_expired(message)
            } else {
                ApiFailure::internal(message)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use futures_util::StreamExt;
    use recvrd_core::{CoverFetcher, PlaybackSource, Track as CoreTrack};
    use std::{
        path::{Path, PathBuf},
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    #[derive(Default)]
    struct MockSink;

    impl AudioSink for MockSink {
        type Error = std::io::Error;

        fn play(&mut self, _track: &CoreTrack, _source: PlaybackSource) -> Result<(), Self::Error> {
            Ok(())
        }
        fn pause(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        fn resume(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        fn stop(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
        fn seek(&mut self, _position: Duration) -> Result<(), Self::Error> {
            Ok(())
        }
        fn set_volume(&mut self, _volume: u8) -> Result<(), Self::Error> {
            Ok(())
        }
        fn set_output_muted(&mut self, _muted: bool) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[derive(Default, Clone)]
    struct MockMusicApi {
        edits: Arc<std::sync::Mutex<Vec<String>>>,
        auth: Option<ApiAuthStatus>,
        fail_playlists: Option<String>,
        fail_playlist: Option<String>,
        playlist_tracks: Option<Vec<Track>>,
        playlist_detail: Option<Result<PlaylistDetail, String>>,
        track_detail: Option<Result<TrackDetail, String>>,
        search: Option<SearchResults>,
        fail_search: Option<String>,
    }

    fn track(id: &str) -> Track {
        Track {
            provider: ProviderId::Youtube,
            track_id: id.to_string(),
            title: format!("Track {id}"),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            duration: "3:00".to_string(),
            ..Default::default()
        }
    }

    #[async_trait]
    impl MusicApi for MockMusicApi {
        fn auth_status(&self, _provider: ProviderId) -> Option<ApiAuthStatus> {
            self.auth.clone()
        }

        async fn playlists(&self, _provider: ProviderId) -> Result<Vec<Playlist>, String> {
            if let Some(error) = &self.fail_playlists {
                return Err(error.clone());
            }
            Ok(vec![Playlist {
                id: "p1".to_string(),
                name: "Playlist One".to_string(),
                subtitle: "Artist".to_string(),
                ..Default::default()
            }])
        }

        async fn playlist(&self, _provider: ProviderId, _id: &str) -> Result<Vec<Track>, String> {
            if let Some(error) = &self.fail_playlist {
                return Err(error.clone());
            }
            if let Some(tracks) = &self.playlist_tracks {
                return Ok(tracks.clone());
            }
            Ok(vec![track("v1"), track("v2")])
        }

        async fn playlist_detail(
            &self,
            provider: ProviderId,
            id: &str,
        ) -> Result<PlaylistDetail, String> {
            if let Some(detail) = &self.playlist_detail {
                return detail.clone();
            }
            let playlist = self
                .playlists(provider)
                .await?
                .into_iter()
                .find(|playlist| playlist.id == id)
                .ok_or_else(|| format!("playlist {id} not found"))?;
            let tracks = self.playlist(provider, id).await?;
            Ok(PlaylistDetail { playlist, tracks })
        }

        async fn search(
            &self,
            _provider: ProviderId,
            _query: &str,
        ) -> Result<SearchResults, String> {
            if let Some(error) = &self.fail_search {
                return Err(error.clone());
            }
            if let Some(results) = &self.search {
                return Ok(results.clone());
            }
            Ok(SearchResults {
                tracks: vec![track("v3")],
                playlists: vec![],
            })
        }

        async fn track_detail(
            &self,
            provider: ProviderId,
            _id: &str,
        ) -> Result<TrackDetail, String> {
            if provider != ProviderId::Podverse
                && provider != ProviderId::Local
                && provider != ProviderId::Tidal
            {
                return Err("track detail is not supported".to_string());
            }
            self.track_detail
                .clone()
                .unwrap_or_else(|| Err("track detail is not supported".to_string()))
        }

        async fn create_playlist(
            &self,
            request: &CreatePlaylistRequest,
        ) -> Result<Playlist, PlaylistEditError> {
            self.edits
                .lock()
                .unwrap()
                .push(format!("create {}", request.title));
            Ok(Playlist {
                id: "VLnew".to_string(),
                name: request.title.clone(),
                subtitle: "Private playlist".to_string(),
                ..Default::default()
            })
        }

        async fn update_playlist(
            &self,
            id: &str,
            request: &UpdatePlaylistRequest,
        ) -> Result<Playlist, PlaylistEditError> {
            self.edits
                .lock()
                .unwrap()
                .push(format!("rename {id} {}", request.title));
            Ok(Playlist {
                id: id.to_string(),
                name: request.title.clone(),
                subtitle: String::new(),
                ..Default::default()
            })
        }

        async fn delete_playlist(&self, id: &str) -> Result<(), PlaylistEditError> {
            self.edits.lock().unwrap().push(format!("delete {id}"));
            Ok(())
        }

        async fn set_track_like(
            &self,
            provider: ProviderId,
            track_id: &str,
            liked: bool,
        ) -> Result<(), PlaylistEditError> {
            self.edits
                .lock()
                .unwrap()
                .push(format!("like {provider}:{track_id} {liked}"));
            Ok(())
        }

        async fn add_playlist_tracks(
            &self,
            id: &str,
            track_ids: &[String],
        ) -> Result<Vec<Track>, PlaylistEditError> {
            self.edits
                .lock()
                .unwrap()
                .push(format!("add {id} {}", track_ids.join(",")));
            Ok(vec![track("v1")])
        }

        async fn remove_playlist_tracks(
            &self,
            id: &str,
            indices: &[usize],
        ) -> Result<Vec<Track>, PlaylistEditError> {
            self.edits
                .lock()
                .unwrap()
                .push(format!("remove {id} {indices:?}"));
            Ok(vec![track("v1")])
        }

        async fn move_playlist_track(
            &self,
            id: &str,
            from: usize,
            to: usize,
        ) -> Result<Vec<Track>, PlaylistEditError> {
            self.edits
                .lock()
                .unwrap()
                .push(format!("move {id} {from} {to}"));
            Ok(vec![track("v1")])
        }
    }

    struct FailingMusicApi;

    #[async_trait]
    impl MusicApi for FailingMusicApi {
        async fn playlists(&self, _provider: ProviderId) -> Result<Vec<Playlist>, String> {
            Err("upstream unavailable".to_string())
        }

        async fn playlist(&self, _provider: ProviderId, _id: &str) -> Result<Vec<Track>, String> {
            Err("upstream unavailable".to_string())
        }

        async fn search(
            &self,
            _provider: ProviderId,
            _query: &str,
        ) -> Result<SearchResults, String> {
            Err("upstream unavailable".to_string())
        }

        async fn create_playlist(
            &self,
            _request: &CreatePlaylistRequest,
        ) -> Result<Playlist, PlaylistEditError> {
            Err(PlaylistEditError::Upstream(
                "upstream unavailable".to_string(),
            ))
        }

        async fn update_playlist(
            &self,
            _id: &str,
            _request: &UpdatePlaylistRequest,
        ) -> Result<Playlist, PlaylistEditError> {
            Err(PlaylistEditError::Upstream(
                "upstream unavailable".to_string(),
            ))
        }

        async fn delete_playlist(&self, _id: &str) -> Result<(), PlaylistEditError> {
            Err(PlaylistEditError::Upstream(
                "upstream unavailable".to_string(),
            ))
        }

        async fn add_playlist_tracks(
            &self,
            _id: &str,
            _track_ids: &[String],
        ) -> Result<Vec<Track>, PlaylistEditError> {
            Err(PlaylistEditError::Upstream(
                "upstream unavailable".to_string(),
            ))
        }

        async fn remove_playlist_tracks(
            &self,
            _id: &str,
            _indices: &[usize],
        ) -> Result<Vec<Track>, PlaylistEditError> {
            Err(PlaylistEditError::Upstream(
                "upstream unavailable".to_string(),
            ))
        }

        async fn move_playlist_track(
            &self,
            _id: &str,
            _from: usize,
            _to: usize,
        ) -> Result<Vec<Track>, PlaylistEditError> {
            Err(PlaylistEditError::Upstream(
                "upstream unavailable".to_string(),
            ))
        }
    }

    #[derive(Default)]
    struct MockDownloads {
        playlists: std::sync::Mutex<Vec<Vec<String>>>,
        queued: std::sync::Mutex<Vec<String>>,
        queued_tracks: std::sync::Mutex<Vec<CoreTrack>>,
        retryable: bool,
        stopped: AtomicBool,
        resets: AtomicUsize,
    }

    impl MockDownloads {
        fn stopped(&self) -> bool {
            self.stopped.load(Ordering::SeqCst)
        }

        fn resets(&self) -> usize {
            self.resets.load(Ordering::SeqCst)
        }
    }

    impl DownloadControl for MockDownloads {
        fn queue_playlist(&self, tracks: &[CoreTrack]) {
            self.playlists
                .lock()
                .unwrap()
                .push(tracks.iter().map(|track| track.track_id.clone()).collect());
        }

        fn queue_tracks(&self, tracks: &[CoreTrack]) {
            self.queued
                .lock()
                .unwrap()
                .extend(tracks.iter().map(|track| track.track_id.clone()));
            self.queued_tracks
                .lock()
                .unwrap()
                .extend(tracks.iter().cloned());
        }

        fn retry(&self, _key: &TrackKey) -> bool {
            self.retryable
        }

        fn summary(&self) -> download_manager::DownloadSummary {
            download_manager::DownloadSummary::default()
        }

        fn stop_all_downloads(&self) {
            self.stopped.store(true, Ordering::SeqCst);
        }

        fn reset_statuses(&self) {
            self.resets.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct FakeCovers {
        calls: AtomicUsize,
    }

    impl FakeCovers {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl CoverFetcher for FakeCovers {
        async fn fetch(&self, key: &TrackKey) -> Option<Vec<u8>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match key.id.as_str() {
                "abcdefghijk" => Some(b"\xFF\xD8\xFFfake-jpeg-data".to_vec()),
                "pngcover123" => Some(b"\x89PNG\r\n\x1a\nfake-png-data".to_vec()),
                _ => None,
            }
        }
    }

    fn test_state() -> AppState<MockSink> {
        test_state_with(Arc::new(MockMusicApi::default()))
    }

    fn expired_auth() -> ApiAuthStatus {
        ApiAuthStatus {
            state: AuthState::Expired,
            source: Some("/tmp/headers.txt".to_string()),
            message: Some(AUTH_EXPIRED_MESSAGE.to_string()),
        }
    }

    fn expired_state() -> AppState<MockSink> {
        test_state_with(Arc::new(MockMusicApi {
            auth: Some(expired_auth()),
            fail_playlists: Some(format!("load playlists failed: {AUTH_EXPIRED_MESSAGE}")),
            ..Default::default()
        }))
    }

    fn unavailable_expired_state() -> AppState<MockSink> {
        let artwork = Arc::new(ArtworkCache::with_fetcher(
            std::env::temp_dir().join("recvrd-test-covers"),
            0,
            Arc::new(FakeCovers::new()),
        ));
        test_state_with_auth(
            AuthStatus::expired("/tmp/headers.txt", AUTH_EXPIRED_MESSAGE),
            Arc::new(crate::music::UnavailableMusicApi),
            Arc::new(MockDownloads::default()),
            artwork,
        )
    }

    fn test_state_with(music: Arc<dyn MusicApi>) -> AppState<MockSink> {
        test_state_with_downloads(music, Arc::new(MockDownloads::default()))
    }

    fn test_state_with_downloads(
        music: Arc<dyn MusicApi>,
        downloads: Arc<dyn DownloadControl>,
    ) -> AppState<MockSink> {
        let artwork = Arc::new(ArtworkCache::with_fetcher(
            std::env::temp_dir().join("recvrd-test-covers"),
            0,
            Arc::new(FakeCovers::new()),
        ));
        test_state_with_downloads_and_artwork(music, downloads, artwork)
    }

    fn test_state_with_artwork(artwork: Arc<ArtworkCache>) -> AppState<MockSink> {
        test_state_with_downloads_and_artwork(
            Arc::new(MockMusicApi::default()),
            Arc::new(MockDownloads::default()),
            artwork,
        )
    }

    fn test_state_with_downloads_and_artwork(
        music: Arc<dyn MusicApi>,
        downloads: Arc<dyn DownloadControl>,
        artwork: Arc<ArtworkCache>,
    ) -> AppState<MockSink> {
        test_state_with_auth(
            AuthStatus::ok("/tmp/headers.txt"),
            music,
            downloads,
            artwork,
        )
    }

    fn test_state_with_auth(
        auth: AuthStatus,
        music: Arc<dyn MusicApi>,
        downloads: Arc<dyn DownloadControl>,
        artwork: Arc<ArtworkCache>,
    ) -> AppState<MockSink> {
        let settings = fresh_settings();
        let service = PlaybackService::with_streams(
            MockSink,
            "/tmp/recvrd-test",
            50,
            settings.clone(),
            Arc::new(recvrd_core::NoStreamFactory),
        );
        let events = service.events();
        let playback = Arc::new(Mutex::new(service));
        let cache = Arc::new(CacheService::new(
            PathBuf::from("/tmp/recvrd-test/downloads"),
            PathBuf::from("/tmp/recvrd-test/covers"),
        ));
        let rss = fresh_rss();
        AppState::new(
            auth,
            music,
            playback,
            events,
            downloads,
            artwork,
            cache,
            rss,
            None,
            fresh_local_playlists(),
            vec![ProviderId::Rss, ProviderId::Youtube],
            settings,
            None,
            None,
        )
    }

    /// Build a fresh settings store for one test.
    fn fresh_settings() -> Arc<PlaybackSettingsStore> {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = tempfile::Builder::new()
            .prefix(&format!(
                "recvrd-test-settings-{}-{id}-",
                std::process::id()
            ))
            .tempdir()
            .unwrap()
            .keep();
        Arc::new(PlaybackSettingsStore::load(dir.join("settings.toml")))
    }

    /// Build a fresh RSS provider with its own store file, so feed
    /// tests never share state with each other.
    fn fresh_rss() -> Arc<RssProvider> {
        static RSS_COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = RSS_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Arc::new(RssProvider::new(
            std::env::temp_dir().join(format!("recvrd-test-rss-{id}.json")),
        ))
    }

    /// Build an RSS provider with one stored feed.
    fn rss_with_feed(root: &Path, url: &str, title: &str) -> Arc<RssProvider> {
        let path = root.join("rss-feeds.json");
        let store = provider_rss::RssStore {
            version: 1,
            feeds: vec![provider_rss::StoredFeed {
                url: url.to_string(),
                etag: None,
                last_modified: None,
                title: title.to_string(),
                last_fetched: None,
            }],
            episodes: Vec::new(),
        };
        store.save(&path).unwrap();
        Arc::new(RssProvider::new(path))
    }

    /// Build a fresh local playlist store for one test.
    fn fresh_local_playlists() -> Arc<LocalPlaylistStore> {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = tempfile::Builder::new()
            .prefix(&format!(
                "recvrd-test-local-playlists-{}-{id}-",
                std::process::id()
            ))
            .tempdir()
            .unwrap()
            .keep();
        Arc::new(LocalPlaylistStore::new(dir.join("playlists.json")))
    }

    /// Build test state with the playback service and the cache
    /// service sharing one cache root, so the current track file
    /// and the cache directories agree.
    fn test_state_in(cache_root: &Path) -> AppState<MockSink> {
        test_state_in_with(
            cache_root,
            Arc::new(MockMusicApi::default()),
            Arc::new(MockDownloads::default()),
        )
    }

    fn test_state_in_with(
        cache_root: &Path,
        music: Arc<dyn MusicApi>,
        downloads: Arc<dyn DownloadControl>,
    ) -> AppState<MockSink> {
        test_state_in_with_providers(
            cache_root,
            music,
            downloads,
            vec![ProviderId::Rss, ProviderId::Youtube],
        )
    }

    fn test_state_in_with_providers(
        cache_root: &Path,
        music: Arc<dyn MusicApi>,
        downloads: Arc<dyn DownloadControl>,
        providers: Vec<ProviderId>,
    ) -> AppState<MockSink> {
        let artwork = Arc::new(ArtworkCache::with_fetcher(
            cache_root.join("covers"),
            0,
            Arc::new(FakeCovers::new()),
        ));
        let cache = Arc::new(CacheService::new(
            cache_root.join("downloads"),
            cache_root.join("covers"),
        ));
        let rss = fresh_rss();
        let settings = fresh_settings();
        let service = PlaybackService::with_streams(
            MockSink,
            cache_root.to_path_buf(),
            50,
            settings.clone(),
            Arc::new(recvrd_core::NoStreamFactory),
        );
        let events = service.events();
        let playback = Arc::new(Mutex::new(service));
        AppState::new(
            AuthStatus::ok("/tmp/headers.txt"),
            music,
            playback,
            events,
            downloads,
            artwork,
            cache,
            rss,
            None,
            fresh_local_playlists(),
            providers,
            settings,
            None,
            None,
        )
    }

    async fn read_until<B, S>(stream: &mut S, buffer: &mut String, needle: &str)
    where
        B: AsRef<[u8]>,
        S: futures_util::Stream<Item = Result<B, reqwest::Error>> + Unpin,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !buffer.contains(needle) {
            let chunk = tokio::time::timeout_at(deadline, stream.next())
                .await
                .expect("timed out waiting for SSE data")
                .expect("SSE stream ended")
                .expect("SSE stream error");
            buffer.push_str(&String::from_utf8_lossy(chunk.as_ref()));
        }
    }

    fn last_event_id(buffer: &str) -> u64 {
        buffer
            .lines()
            .filter_map(|line| line.strip_prefix("id:"))
            .filter_map(|id| id.trim().parse::<u64>().ok())
            .max()
            .expect("at least one SSE event id")
    }

    fn last_sse_payload(buffer: &str) -> serde_json::Value {
        let data = buffer
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .next_back()
            .expect("at least one SSE data line");
        serde_json::from_str(data.trim()).expect("SSE data is JSON")
    }

    async fn start_server(state: AppState<MockSink>) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        (format!("http://{addr}"), server)
    }

    #[test]
    fn bind_addr_accepts_ipv4_and_ipv6() {
        assert_eq!(
            bind_addr("127.0.0.1", 8080).unwrap(),
            "127.0.0.1:8080".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            bind_addr("::1", 8080).unwrap(),
            "[::1]:8080".parse::<SocketAddr>().unwrap()
        );
        assert!(bind_addr("localhost", 8080).is_err());
    }

    #[tokio::test]
    async fn status_reports_the_audio_output_format() {
        let mut state = test_state();
        state.audio = Some(AudioOutput {
            sample_rate: 96_000,
            format: common_structs::SampleFormat::S24,
        });
        let (base, server) = start_server(state).await;

        let status: serde_json::Value = reqwest::Client::new()
            .get(format!("{base}/api/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["audio_sample_rate"], 96_000);
        assert_eq!(status["audio_format"], "s24");
        server.abort();
    }

    #[tokio::test]
    async fn history_lists_finished_plays() {
        let state = test_state();
        let playback = state.playback.clone();
        let (base, _server) = start_server(state).await;
        let client = reqwest::Client::new();

        let empty: serde_json::Value = client
            .get(format!("{base}/api/history"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(empty.as_array().unwrap().len(), 0);

        {
            let mut service = playback.lock().await;
            service
                .play_playlist(vec![core_track(track("v1")), core_track(track("v2"))])
                .await
                .unwrap();
            service.seek(Duration::from_secs(45)).unwrap();
            service.on_track_finished().await.unwrap();
        }

        let history: serde_json::Value = client
            .get(format!("{base}/api/history"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(history.as_array().unwrap().len(), 1);
        assert_eq!(history[0]["track_id"], "v1");
        assert_eq!(history[0]["title"], "Track v1");
        assert_eq!(history[0]["artist"], "Artist");
        assert_eq!(history[0]["completed"], true);
    }

    #[tokio::test]
    async fn status_and_library_endpoints() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        let status: serde_json::Value = client
            .get(format!("{base}/api/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["auth"]["state"], "ok");
        assert_eq!(status["playback"]["state"], "stopped");
        assert_eq!(status["providers"], serde_json::json!(["rss", "youtube"]));
        assert_eq!(status["default_provider"], "rss");

        let playlists: serde_json::Value = client
            .get(format!("{base}/api/playlists"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(playlists[0]["id"], "p1");

        let detail: serde_json::Value = client
            .get(format!("{base}/api/playlists/p1"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["tracks"].as_array().unwrap().len(), 2);

        let search: serde_json::Value = client
            .get(format!("{base}/api/search?q=test"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(search["tracks"][0]["track_id"], "v3");
        server.abort();
    }

    #[tokio::test]
    async fn providers_endpoint_lists_rss_first_with_capabilities_and_auth() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        let providers: serde_json::Value = client
            .get(format!("{base}/api/providers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let list = providers.as_array().unwrap();
        assert_eq!(list.len(), 2);
        // RSS needs no auth, comes first, and supports no playlist edits.
        assert_eq!(list[0]["id"], "rss");
        assert_eq!(list[0]["name"], "RSS");
        assert_eq!(list[0]["default"], true);
        assert_eq!(list[0]["capabilities"]["search"], true);
        assert_eq!(list[0]["capabilities"]["playlist_edit"], false);
        assert_eq!(list[0]["capabilities"]["playlist_create"], false);
        assert_eq!(list[0]["capabilities"]["downloads"], true);
        assert_eq!(list[0]["auth"]["state"], "ok");
        assert!(list[0]["auth"]["source"].is_null());
        assert_eq!(list[1]["id"], "youtube");
        assert_eq!(list[1]["name"], "YouTube Music");
        assert_eq!(list[1]["default"], false);
        assert_eq!(list[1]["capabilities"]["search"], true);
        assert_eq!(list[1]["capabilities"]["playlist_edit"], true);
        assert_eq!(list[1]["capabilities"]["downloads"], true);
        assert_eq!(list[1]["auth"]["state"], "ok");
        assert_eq!(list[1]["auth"]["source"], "/tmp/headers.txt");
        server.abort();
    }

    #[tokio::test]
    async fn local_provider_is_first_when_configured() {
        let mut state = test_state();
        state.providers.insert(0, ProviderId::Local);
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();

        let providers: serde_json::Value = client
            .get(format!("{base}/api/providers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let list = providers.as_array().unwrap();
        assert_eq!(list[0]["id"], "local");
        assert_eq!(list[0]["name"], "Local files");
        assert_eq!(list[0]["default"], true);
        assert_eq!(list[0]["capabilities"]["library"], true);
        assert_eq!(list[0]["capabilities"]["playlist_edit"], false);
        assert_eq!(list[0]["capabilities"]["downloads"], false);

        let status: serde_json::Value = client
            .get(format!("{base}/api/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["default_provider"], "local");
        assert_eq!(
            status["providers"],
            serde_json::json!(["local", "rss", "youtube"])
        );
        server.abort();
    }

    #[tokio::test]
    async fn providers_endpoint_includes_a_configured_podverse() {
        let mut state = test_state();
        state.providers.insert(1, ProviderId::Podverse);
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();

        let providers: serde_json::Value = client
            .get(format!("{base}/api/providers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let list = providers.as_array().unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[1]["id"], "podverse");
        assert_eq!(list[1]["name"], "Podverse");
        assert_eq!(list[1]["capabilities"]["search"], true);
        assert_eq!(list[1]["capabilities"]["library"], false);
        assert_eq!(list[1]["capabilities"]["playlists"], true);
        assert_eq!(list[1]["capabilities"]["downloads"], true);
        assert_eq!(list[1]["capabilities"]["playlist_edit"], false);
        assert_eq!(list[1]["auth"]["state"], "ok");
        assert_eq!(list[2]["id"], "youtube");

        let status: serde_json::Value = client
            .get(format!("{base}/api/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            status["providers"],
            serde_json::json!(["rss", "podverse", "youtube"])
        );
        server.abort();
    }

    #[tokio::test]
    async fn track_detail_route_returns_the_description() {
        let mut track = track("YvIRJrjZVe");
        track.provider = ProviderId::Podverse;
        let music = Arc::new(MockMusicApi {
            track_detail: Some(Ok(TrackDetail {
                track,
                description: Some("A full description.".to_string()),
            })),
            ..Default::default()
        });
        let mut state = test_state_with(music);
        state.providers.push(ProviderId::Podverse);
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();

        let detail: serde_json::Value = client
            .get(format!("{base}/api/tracks/podverse/YvIRJrjZVe"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["track"]["provider"], "podverse");
        assert_eq!(detail["track"]["track_id"], "YvIRJrjZVe");
        assert_eq!(detail["description"], "A full description.");

        let unsupported = client
            .get(format!("{base}/api/tracks/youtube/v1"))
            .send()
            .await
            .unwrap();
        let status = unsupported.status();
        let body = unsupported.text().await.unwrap();
        assert_eq!(status, reqwest::StatusCode::NOT_FOUND, "{body}");
        server.abort();
    }

    #[tokio::test]
    async fn unconfigured_podverse_is_not_advertised_or_routed() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        let providers: serde_json::Value = client
            .get(format!("{base}/api/providers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(providers.as_array().unwrap().len(), 2);

        for path in [
            "/api/tracks/podverse/YvIRJrjZVe",
            "/api/tracks/podverse/YvIRJrjZVe/stats",
        ] {
            let response = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
            let body: serde_json::Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], "not_found");
            assert_eq!(
                body["error"]["message"],
                "provider podverse is not configured"
            );
        }

        let unknown = client
            .get(format!("{base}/api/tracks/spotify/YvIRJrjZVe/stats"))
            .send()
            .await
            .unwrap();
        assert_eq!(unknown.status(), reqwest::StatusCode::NOT_FOUND);
        let body: serde_json::Value = unknown.json().await.unwrap();
        assert_eq!(body["error"]["message"], "unknown provider spotify");

        let like = client
            .put(format!("{base}/api/tracks/podverse/YvIRJrjZVe/like"))
            .json(&serde_json::json!({"liked": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(like.status(), reqwest::StatusCode::NOT_FOUND);

        let unknown_mode = client
            .put(format!("{base}/api/providers/spotify/playback"))
            .json(&serde_json::json!({"mode": "stream"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unknown_mode.status(), reqwest::StatusCode::NOT_FOUND);
        let body: serde_json::Value = unknown_mode.json().await.unwrap();
        assert_eq!(body["error"]["message"], "unknown provider spotify");

        let mode = client
            .put(format!("{base}/api/providers/podverse/playback"))
            .json(&serde_json::json!({"mode": "stream"}))
            .send()
            .await
            .unwrap();
        assert_eq!(mode.status(), reqwest::StatusCode::NOT_FOUND);
        server.abort();
    }

    /// Serve the RSS fixture over HTTP for feed route tests.
    async fn start_feed_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = include_str!("../../provider-rss/fixtures/rss.xml").to_string();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buffer = [0u8; 4096];
                let _ = stream.read(&mut buffer).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        format!("http://{addr}/feed.xml")
    }

    #[tokio::test]
    async fn rss_feed_routes_add_list_refresh_and_remove() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        let empty: serde_json::Value = client
            .get(format!("{base}/api/rss/feeds"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(empty.as_array().unwrap().len(), 0);

        let bad = client
            .post(format!("{base}/api/rss/feeds"))
            .json(&serde_json::json!({ "url": "ftp://example.com/feed.xml" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status().as_u16(), 400);

        let url = start_feed_server().await;
        let added: serde_json::Value = client
            .post(format!("{base}/api/rss/feeds"))
            .json(&serde_json::json!({ "url": url }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(added["title"], "Test Tones");
        assert_eq!(added["episode_count"], 2);
        let id = added["id"].as_str().unwrap().to_string();

        let feeds: serde_json::Value = client
            .get(format!("{base}/api/rss/feeds"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(feeds.as_array().unwrap().len(), 1);

        let refreshed: serde_json::Value = client
            .post(format!("{base}/api/rss/feeds/{id}/refresh"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(refreshed["episode_count"], 2);

        let removed = client
            .delete(format!("{base}/api/rss/feeds/{id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(removed.status().as_u16(), 200);

        let missing = client
            .delete(format!("{base}/api/rss/feeds/{id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status().as_u16(), 404);

        let missing_refresh = client
            .post(format!("{base}/api/rss/feeds/{id}/refresh"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_refresh.status().as_u16(), 404);
        server.abort();
    }

    #[tokio::test]
    async fn tidal_is_hidden_without_credentials_and_streams_only() {
        // No TIDAL provider in state: login routes 404.
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();
        let login = client
            .get(format!("{base}/api/providers/tidal/login"))
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), reqwest::StatusCode::NOT_FOUND);
        let providers: serde_json::Value = client
            .get(format!("{base}/api/providers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            providers
                .as_array()
                .unwrap()
                .iter()
                .all(|provider| provider["id"] != "tidal")
        );
        server.abort();

        // With TIDAL in the provider list, download modes reject.
        let dir = tempfile::tempdir().unwrap();
        let state = test_state_in_with_providers(
            dir.path(),
            Arc::new(MockMusicApi::default()),
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Rss, ProviderId::Youtube, ProviderId::Tidal],
        );
        let (base, server) = start_server(state).await;
        for mode in ["download", "stream_then_download"] {
            let response = client
                .put(format!("{base}/api/providers/tidal/playback"))
                .json(&serde_json::json!({ "mode": mode }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        }
        let response = client
            .put(format!("{base}/api/providers/tidal/playback"))
            .json(&serde_json::json!({ "mode": "stream" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        server.abort();
    }

    #[tokio::test]
    async fn tidal_expired_auth_returns_401_on_search_and_detail() {
        let dir = tempfile::tempdir().unwrap();
        let expired = "The TIDAL session expired. Log in again from the web UI.".to_string();
        let music = Arc::new(MockMusicApi {
            auth: Some(ApiAuthStatus {
                state: AuthState::Expired,
                source: None,
                message: Some(expired.clone()),
            }),
            fail_search: Some(expired.clone()),
            track_detail: Some(Err(expired)),
            ..Default::default()
        });
        let state = test_state_in_with_providers(
            dir.path(),
            music,
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Rss, ProviderId::Youtube, ProviderId::Tidal],
        );
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();

        let search = client
            .get(format!("{base}/api/search?provider=tidal&q=test"))
            .send()
            .await
            .unwrap();
        assert_eq!(search.status(), reqwest::StatusCode::UNAUTHORIZED);
        let body: serde_json::Value = search.json().await.unwrap();
        assert_eq!(body["error"]["code"], "auth_expired");

        let detail = client
            .get(format!("{base}/api/tracks/tidal/123"))
            .send()
            .await
            .unwrap();
        assert_eq!(detail.status(), reqwest::StatusCode::UNAUTHORIZED);
        let body: serde_json::Value = detail.json().await.unwrap();
        assert_eq!(body["error"]["code"], "auth_expired");
        server.abort();
    }

    #[test]
    fn playback_auth_errors_return_401() {
        for message in [
            "The TIDAL session expired. Log in again from the web UI.",
            "TIDAL login is required. Log in from the web UI.",
        ] {
            let failure = playback_failure(PlaybackError::Sink(message.to_string()));
            assert_eq!(failure.status, StatusCode::UNAUTHORIZED);
            assert_eq!(failure.error.code, "auth_expired");
        }
        let failure = playback_failure(PlaybackError::Sink("audio device failed".to_string()));
        assert_eq!(failure.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(failure.error.code, "internal_error");
    }

    #[test]
    fn core_track_drops_a_tidal_source() {
        let mut tidal = track("123");
        tidal.provider = ProviderId::Tidal;
        tidal.source = Some(Box::new(recvrd_api::TrackSource {
            url: "https://example.com/signed".to_string(),
            mime: Some("audio/flac".to_string()),
            length: None,
            seekable: true,
            kind: recvrd_api::MediaKind::Audio,
        }));
        assert!(core_track(tidal).source.is_none());
    }

    #[tokio::test]
    async fn provider_query_param_scopes_library_and_search() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        let playlists: serde_json::Value = client
            .get(format!("{base}/api/playlists?provider=youtube"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(playlists[0]["id"], "p1");

        let search: serde_json::Value = client
            .get(format!("{base}/api/search?provider=youtube&q=test"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(search["tracks"][0]["track_id"], "v3");

        let unknown = client
            .get(format!("{base}/api/playlists?provider=spotify"))
            .send()
            .await
            .unwrap();
        assert_eq!(unknown.status().as_u16(), 400);
        let body: serde_json::Value = unknown.json().await.unwrap();
        assert_eq!(body["error"]["code"], "bad_request");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unknown provider spotify"),
            "{}",
            body["error"]["message"]
        );

        let unknown_search = client
            .get(format!("{base}/api/search?provider=spotify&q=test"))
            .send()
            .await
            .unwrap();
        assert_eq!(unknown_search.status().as_u16(), 400);
        server.abort();
    }

    fn write_cache_file(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn seed_cache(root: &Path) {
        write_cache_file(
            &root.join("downloads/youtube/abcdefghijk.mp4"),
            b"video-data",
        );
        write_cache_file(&root.join("downloads/youtube/abcdefghijk.json"), b"{}");
        write_cache_file(
            &root.join("downloads/youtube/zyxwvutsrqp.mp4"),
            b"other-video",
        );
        write_cache_file(&root.join("downloads/youtube/zyxwvutsrqp.json"), b"{}");
        write_cache_file(&root.join("covers/youtube/abcdefghijk.jpg"), b"jpeg-data");
        write_cache_file(&root.join("covers/youtube/zyxwvutsrqp.jpg"), b"other-jpeg");
    }

    async fn play_and_queue_tracks(base: &str) {
        let client = reqwest::Client::new();
        let first = serde_json::json!({"track": track("abcdefghijk")});
        client
            .post(format!("{base}/api/play/track"))
            .json(&first)
            .send()
            .await
            .unwrap();
        let second = serde_json::json!({"track": track("zyxwvutsrqp")});
        client
            .post(format!("{base}/api/queue/add"))
            .json(&second)
            .send()
            .await
            .unwrap();
    }

    async fn mark_downloaded(state: &AppState<MockSink>, ids: &[&str]) {
        let mut playback = state.playback.lock().await;
        for id in ids {
            playback
                .set_download_status(
                    &TrackKey::youtube(*id),
                    common_structs::MusicDownloadStatus::Downloaded,
                )
                .await;
        }
    }

    #[tokio::test]
    async fn stream_mode_skips_the_download_queue() {
        let downloads = Arc::new(MockDownloads::default());
        let state = test_state_with_downloads(Arc::new(MockMusicApi::default()), downloads.clone());
        state
            .settings
            .set_mode(ProviderId::Rss, PlaybackMode::Stream)
            .unwrap();
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();

        let mut rss_track = track("0123456789abcdef0123456789abcdef");
        rss_track.provider = ProviderId::Rss;
        client
            .post(format!("{base}/api/queue"))
            .json(&QueueRequest {
                track: rss_track,
                position: None,
            })
            .send()
            .await
            .unwrap();

        assert!(downloads.queued.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn stream_then_download_queues_the_cache() {
        let downloads = Arc::new(MockDownloads::default());
        let (base, server) = start_server(test_state_with_downloads(
            Arc::new(MockMusicApi::default()),
            downloads.clone(),
        ))
        .await;
        let client = reqwest::Client::new();

        let mut podverse_track = track("YvIRJrjZVe");
        podverse_track.provider = ProviderId::Podverse;
        client
            .post(format!("{base}/api/queue"))
            .json(&QueueRequest {
                track: podverse_track,
                position: None,
            })
            .send()
            .await
            .unwrap();

        assert_eq!(
            downloads.queued.lock().unwrap().as_slice(),
            &["YvIRJrjZVe".to_string()]
        );
        server.abort();
    }

    #[tokio::test]
    async fn playback_mode_route_validates_and_persists() {
        let state = test_state();
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();

        let changed: serde_json::Value = client
            .put(format!("{base}/api/providers/rss/playback"))
            .json(&PlaybackModeRequest {
                mode: PlaybackMode::Stream,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(changed["id"], "rss");
        assert_eq!(changed["playback"], "stream");
        assert_eq!(
            changed["playback_modes"],
            serde_json::json!(["download", "stream", "stream_then_download"])
        );

        let providers: serde_json::Value = client
            .get(format!("{base}/api/providers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let rss = providers
            .as_array()
            .unwrap()
            .iter()
            .find(|provider| provider["id"] == "rss")
            .unwrap();
        assert_eq!(rss["playback"], "stream");

        let unsupported = client
            .put(format!("{base}/api/providers/youtube/playback"))
            .json(&PlaybackModeRequest {
                mode: PlaybackMode::Stream,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(unsupported.status(), reqwest::StatusCode::BAD_REQUEST);

        let unconfigured = client
            .put(format!("{base}/api/providers/podverse/playback"))
            .json(&PlaybackModeRequest {
                mode: PlaybackMode::Stream,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(unconfigured.status(), reqwest::StatusCode::NOT_FOUND);
        server.abort();
    }

    #[tokio::test]
    async fn cache_status_reports_sizes_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        seed_cache(dir.path());
        let (base, server) = start_server(test_state_in(dir.path())).await;
        let client = reqwest::Client::new();

        let sizes: serde_json::Value = client
            .get(format!("{base}/api/cache"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(sizes["downloads_files"], 4);
        assert_eq!(sizes["downloads_bytes"], 10 + 2 + 11 + 2);
        assert_eq!(sizes["covers_files"], 2);
        assert_eq!(sizes["covers_bytes"], 9 + 10);
        server.abort();
    }

    fn seed_rss_track(root: &Path, id: &str, feed_url: &str, album: &str) {
        let track = CoreTrack {
            provider: ProviderId::Rss,
            track_id: id.to_string(),
            title: "RSS track".to_string(),
            author: "Artist".to_string(),
            album: album.to_string(),
            duration: "3:00".to_string(),
            source: None,
            formats: Vec::new(),
            metadata: Some(Box::new(common_structs::TrackMetadata {
                channel_title: Some(album.to_string()),
                feed_url: Some(feed_url.to_string()),
                ..Default::default()
            })),
            liked: None,
        };
        write_cache_file(&root.join(format!("downloads/rss/{id}.mp3")), b"audio-data");
        write_cache_file(
            &root.join(format!("downloads/rss/{id}.json")),
            serde_json::to_string(&track).unwrap().as_bytes(),
        );
    }

    fn seed_podverse_track(root: &Path, id: &str, title: &str, channel_id: &str, channel: &str) {
        let track = CoreTrack {
            provider: ProviderId::Podverse,
            track_id: id.to_string(),
            title: title.to_string(),
            author: "Artist".to_string(),
            album: channel.to_string(),
            duration: "3:00".to_string(),
            source: None,
            formats: Vec::new(),
            metadata: Some(Box::new(common_structs::TrackMetadata {
                channel_id: Some(channel_id.to_string()),
                channel_title: Some(channel.to_string()),
                ..Default::default()
            })),
            liked: None,
        };
        write_cache_file(
            &root.join(format!("downloads/podverse/{id}.mp3")),
            b"audio-data",
        );
        write_cache_file(
            &root.join(format!("downloads/podverse/{id}.json")),
            serde_json::to_string(&track).unwrap().as_bytes(),
        );
    }

    fn write_wav(path: &Path) {
        let data_len = 800u32 * 2;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&8000u32.to_le_bytes());
        bytes.extend_from_slice(&16000u32.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        bytes.resize(bytes.len() + data_len as usize, 0);
        write_cache_file(path, &bytes);
    }

    fn seed_podverse_cache(root: &Path) {
        seed_podverse_track(root, "1001", "Beta song", "42", "Channel One");
        seed_podverse_track(root, "1002", "Alpha song", "42", "Channel One");
        seed_podverse_track(root, "1003", "Other song", "43", "Channel Two");
        // A sidecar without audio is not a complete download.
        let orphan = CoreTrack {
            provider: ProviderId::Podverse,
            track_id: "1004".to_string(),
            title: "Orphan".to_string(),
            author: "Artist".to_string(),
            album: "Channel One".to_string(),
            duration: "3:00".to_string(),
            source: None,
            formats: Vec::new(),
            metadata: None,
            liked: None,
        };
        write_cache_file(
            &root.join("downloads/podverse/1004.json"),
            serde_json::to_string(&orphan).unwrap().as_bytes(),
        );
    }

    /// Start a server whose provider fails every call, so a 200
    /// from a cached endpoint proves it made no provider call.
    fn failing_music() -> Arc<MockMusicApi> {
        Arc::new(MockMusicApi {
            fail_playlists: Some("provider is down".to_string()),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn cached_tracks_lists_cached_podverse_tracks() {
        let dir = tempfile::tempdir().unwrap();
        seed_podverse_cache(dir.path());
        let (base, server) = start_server(test_state_in_with(
            dir.path(),
            failing_music(),
            Arc::new(MockDownloads::default()),
        ))
        .await;
        let client = reqwest::Client::new();

        let tracks: Vec<Track> = client
            .get(format!("{base}/api/library/cached?provider=podverse"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].title, "Alpha song");
        assert_eq!(tracks[0].provider, ProviderId::Podverse);
        assert_eq!(tracks[0].track_id, "1002");
        assert_eq!(tracks[1].title, "Beta song");
        assert_eq!(tracks[2].title, "Other song");
        server.abort();
    }

    #[tokio::test]
    async fn cached_playlists_groups_cached_tracks_by_channel() {
        let dir = tempfile::tempdir().unwrap();
        seed_podverse_cache(dir.path());
        let (base, server) = start_server(test_state_in_with(
            dir.path(),
            failing_music(),
            Arc::new(MockDownloads::default()),
        ))
        .await;
        let client = reqwest::Client::new();

        let playlists: Vec<PlaylistDetail> = client
            .get(format!(
                "{base}/api/library/cached/playlists?provider=podverse"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(playlists.len(), 2);
        assert_eq!(playlists[0].playlist.id, "42");
        assert_eq!(playlists[0].playlist.name, "Channel One");
        assert_eq!(playlists[0].playlist.item_count, Some(2));
        assert_eq!(playlists[0].tracks.len(), 2);
        assert_eq!(playlists[0].tracks[0].title, "Alpha song");
        assert_eq!(playlists[1].playlist.id, "43");
        assert_eq!(playlists[1].playlist.item_count, Some(1));
        server.abort();
    }

    #[tokio::test]
    async fn cached_playlist_list_links_each_group_to_its_rss_feed() {
        let dir = tempfile::tempdir().unwrap();
        let feed_url = "https://example.com/feed.xml";
        for (id, channel_id, channel_title) in [
            ("2001", "channel-a", "Channel A"),
            ("2002", "channel-b", "Channel B"),
        ] {
            let track = CoreTrack {
                provider: ProviderId::Podverse,
                track_id: id.to_string(),
                title: format!("Track {id}"),
                author: "Artist".to_string(),
                album: channel_title.to_string(),
                duration: "3:00".to_string(),
                source: None,
                formats: Vec::new(),
                metadata: Some(Box::new(common_structs::TrackMetadata {
                    channel_id: Some(channel_id.to_string()),
                    channel_title: Some(channel_title.to_string()),
                    feed_url: Some(feed_url.to_string()),
                    ..Default::default()
                })),
                liked: None,
            };
            write_cache_file(
                &dir.path().join(format!("downloads/podverse/{id}.mp3")),
                b"audio-data",
            );
            write_cache_file(
                &dir.path().join(format!("downloads/podverse/{id}.json")),
                serde_json::to_string(&track).unwrap().as_bytes(),
            );
        }
        let mut state = test_state_in_with_providers(
            dir.path(),
            failing_music(),
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Rss, ProviderId::Podverse],
        );
        state.rss = rss_with_feed(dir.path(), feed_url, "Test Feed");
        let (base, server) = start_server(state).await;

        let playlists: Vec<PlaylistDetail> = reqwest::Client::new()
            .get(format!(
                "{base}/api/library/cached/playlists?provider=podverse"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        assert_eq!(playlists.len(), 2);
        for playlist in &playlists {
            let link = &playlist.playlist.links.as_ref().unwrap()[0];
            assert_eq!(link.provider, ProviderId::Rss);
            assert_eq!(link.id, provider_rss::feed_id(feed_url));
            assert_eq!(link.name, "Test Feed");
        }
        server.abort();
    }

    #[tokio::test]
    async fn cached_rss_playlist_opens_by_feed_id_or_legacy_album() {
        let dir = tempfile::tempdir().unwrap();
        let feed_url = "https://example.com/feed.xml";
        seed_rss_track(dir.path(), &"1".repeat(32), feed_url, "TestFeed");
        let state = test_state_in_with(
            dir.path(),
            failing_music(),
            Arc::new(MockDownloads::default()),
        );
        state.settings.set_offline(true).unwrap();
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();

        for id in [provider_rss::feed_id(feed_url), "TestFeed".to_string()] {
            let detail: PlaylistDetail = client
                .get(format!("{base}/api/playlists/{id}?provider=rss"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(detail.playlist.id, provider_rss::feed_id(feed_url));
            assert_eq!(detail.tracks.len(), 1);
        }
        server.abort();
    }

    #[tokio::test]
    async fn offline_search_keeps_cached_groups_with_the_same_feed_url() {
        let dir = tempfile::tempdir().unwrap();
        let feed_url = "https://example.com/feed.xml";
        for (id, channel_id) in [("1001", "one"), ("1002", "two")] {
            let track = CoreTrack {
                provider: ProviderId::Podverse,
                track_id: id.to_string(),
                title: format!("Track {id}"),
                author: "Artist".to_string(),
                album: "Shared Feed".to_string(),
                duration: "3:00".to_string(),
                source: None,
                formats: Vec::new(),
                metadata: Some(Box::new(common_structs::TrackMetadata {
                    channel_id: Some(channel_id.to_string()),
                    channel_title: Some("Shared Feed".to_string()),
                    feed_url: Some(feed_url.to_string()),
                    ..Default::default()
                })),
                liked: None,
            };
            write_cache_file(
                &dir.path().join(format!("downloads/podverse/{id}.mp3")),
                b"audio-data",
            );
            write_cache_file(
                &dir.path().join(format!("downloads/podverse/{id}.json")),
                serde_json::to_string(&track).unwrap().as_bytes(),
            );
        }
        let state = test_state_in_with(
            dir.path(),
            failing_music(),
            Arc::new(MockDownloads::default()),
        );
        state.settings.set_offline(true).unwrap();
        let (base, server) = start_server(state).await;

        let results: SearchResults = reqwest::Client::new()
            .get(format!("{base}/api/search?provider=podverse&q=Shared"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(results.playlists.len(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn cached_library_rejects_an_unknown_provider() {
        let dir = tempfile::tempdir().unwrap();
        seed_podverse_cache(dir.path());
        let (base, server) = start_server(test_state_in(dir.path())).await;
        let client = reqwest::Client::new();

        let response = client
            .get(format!("{base}/api/library/cached?provider=nope"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "bad_request");
        server.abort();
    }

    #[tokio::test]
    async fn a_cached_track_from_the_index_plays() {
        let dir = tempfile::tempdir().unwrap();
        seed_podverse_cache(dir.path());
        let (base, server) = start_server(test_state_in(dir.path())).await;
        let client = reqwest::Client::new();

        let tracks: Vec<Track> = client
            .get(format!("{base}/api/library/cached?provider=podverse"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let started: serde_json::Value = client
            .post(format!("{base}/api/play/track"))
            .json(&PlayTrackRequest {
                track: tracks[0].clone(),
                play: None,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(started["playback"]["state"], "playing");
        assert_eq!(started["playback"]["current"]["track_id"], "1002");
        server.abort();
    }

    #[tokio::test]
    async fn cache_clean_deletes_downloads_and_resets_queue_statuses() {
        let dir = tempfile::tempdir().unwrap();
        seed_cache(dir.path());
        let downloads = Arc::new(MockDownloads::default());
        let state = test_state_in_with(
            dir.path(),
            Arc::new(MockMusicApi::default()),
            downloads.clone(),
        );
        let (base, server) = start_server(state.clone()).await;
        play_and_queue_tracks(&base).await;
        mark_downloaded(&state, &["abcdefghijk", "zyxwvutsrqp"]).await;
        downloads.queued.lock().unwrap().clear();

        let client = reqwest::Client::new();
        let result: serde_json::Value = client
            .post(format!("{base}/api/cache/clean"))
            .json(&serde_json::json!({"scope": "downloads"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["scope"], "downloads");
        assert_eq!(result["downloads_deleted_files"], 2);
        assert_eq!(result["downloads_freed_bytes"], 11 + 2);
        assert_eq!(result["covers_deleted_files"], 0);
        assert_eq!(result["freed_bytes"], 13);
        assert!(
            dir.path()
                .join("downloads/youtube/abcdefghijk.mp4")
                .exists()
        );
        assert!(
            !dir.path()
                .join("downloads/youtube/zyxwvutsrqp.mp4")
                .exists()
        );
        assert!(dir.path().join("covers/youtube/abcdefghijk.jpg").exists());

        assert!(downloads.stopped());
        assert_eq!(downloads.resets(), 1);
        assert!(
            downloads.queued.lock().unwrap().is_empty(),
            "a cached current track stays cached after the clean"
        );

        let queue: serde_json::Value = client
            .get(format!("{base}/api/queue"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(queue["items"][0]["download"]["state"], "downloaded");
        assert_eq!(queue["items"][1]["download"]["state"], "not_downloaded");
        server.abort();
    }

    #[tokio::test]
    async fn cache_clean_queues_a_missing_current_track() {
        let dir = tempfile::tempdir().unwrap();
        seed_cache(dir.path());
        let downloads = Arc::new(MockDownloads::default());
        let state = test_state_in_with(
            dir.path(),
            Arc::new(MockMusicApi::default()),
            downloads.clone(),
        );
        let (base, server) = start_server(state).await;
        play_and_queue_tracks(&base).await;
        std::fs::remove_file(dir.path().join("downloads/youtube/abcdefghijk.mp4")).unwrap();
        std::fs::remove_file(dir.path().join("downloads/youtube/abcdefghijk.json")).unwrap();
        downloads.queued.lock().unwrap().clear();

        let response = reqwest::Client::new()
            .post(format!("{base}/api/cache/clean"))
            .json(&serde_json::json!({"scope": "downloads"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            *downloads.queued.lock().unwrap(),
            vec!["abcdefghijk".to_string()]
        );
        server.abort();
    }

    #[tokio::test]
    async fn cache_clean_does_not_queue_a_streamed_current_track() {
        let dir = tempfile::tempdir().unwrap();
        let downloads = Arc::new(MockDownloads::default());
        let state = test_state_in_with(
            dir.path(),
            Arc::new(MockMusicApi::default()),
            downloads.clone(),
        );
        state
            .settings
            .set_mode(ProviderId::Rss, PlaybackMode::Stream)
            .unwrap();
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();
        let mut rss_track = track("0123456789abcdef0123456789abcdef");
        rss_track.provider = ProviderId::Rss;
        client
            .post(format!("{base}/api/queue"))
            .json(&QueueRequest {
                track: rss_track,
                position: None,
            })
            .send()
            .await
            .unwrap();
        downloads.queued.lock().unwrap().clear();

        let response = client
            .post(format!("{base}/api/cache/clean"))
            .json(&serde_json::json!({"scope": "downloads"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert!(
            downloads.queued.lock().unwrap().is_empty(),
            "a streamed track must not be queued for download"
        );
        server.abort();
    }

    #[tokio::test]
    async fn cache_clean_keeps_the_current_track_file() {
        let dir = tempfile::tempdir().unwrap();
        seed_cache(dir.path());
        let state = test_state_in(dir.path());
        let (base, server) = start_server(state.clone()).await;
        play_and_queue_tracks(&base).await;

        let client = reqwest::Client::new();
        let result: serde_json::Value = client
            .post(format!("{base}/api/cache/clean"))
            .json(&serde_json::json!({"scope": "all"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["downloads_deleted_files"], 2);
        assert_eq!(result["covers_deleted_files"], 1);
        assert!(
            dir.path()
                .join("downloads/youtube/abcdefghijk.mp4")
                .exists()
        );
        assert!(
            dir.path()
                .join("downloads/youtube/abcdefghijk.json")
                .exists()
        );
        assert!(dir.path().join("covers/youtube/abcdefghijk.jpg").exists());
        assert!(
            !dir.path()
                .join("downloads/youtube/zyxwvutsrqp.mp4")
                .exists()
        );
        assert!(!dir.path().join("covers/youtube/zyxwvutsrqp.jpg").exists());
        server.abort();
    }

    #[tokio::test]
    async fn cache_clean_covers_only_leaves_downloads() {
        let dir = tempfile::tempdir().unwrap();
        seed_cache(dir.path());
        let downloads = Arc::new(MockDownloads::default());
        let state = test_state_in_with(
            dir.path(),
            Arc::new(MockMusicApi::default()),
            downloads.clone(),
        );
        let (base, server) = start_server(state).await;

        let client = reqwest::Client::new();
        let result: serde_json::Value = client
            .post(format!("{base}/api/cache/clean"))
            .json(&serde_json::json!({"scope": "covers"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["covers_deleted_files"], 2);
        assert_eq!(result["downloads_deleted_files"], 0);
        assert!(
            dir.path()
                .join("downloads/youtube/abcdefghijk.mp4")
                .exists()
        );
        assert!(!dir.path().join("covers/youtube").exists());
        assert!(!downloads.stopped());
        assert_eq!(downloads.resets(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn playback_and_queue_commands() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        let started: serde_json::Value = client
            .post(format!("{base}/api/play/playlist"))
            .json(&PlayPlaylistRequest {
                playlist_id: "p1".to_string(),
                provider: ProviderId::Youtube,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(started["playback"]["state"], "playing");
        assert_eq!(started["playback"]["current"]["track_id"], "v1");
        assert_eq!(started["queue_length"], 2);

        let volume: serde_json::Value = client
            .post(format!("{base}/api/volume"))
            .json(&VolumeRequest { volume: 80 })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(volume["playback"]["volume"], 80);

        let clamped: serde_json::Value = client
            .post(format!("{base}/api/volume"))
            .json(&VolumeRequest { volume: 255 })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(clamped["playback"]["volume"], 100);

        let paused: serde_json::Value = client
            .post(format!("{base}/api/pause"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(paused["playback"]["state"], "paused");

        let next: serde_json::Value = client
            .post(format!("{base}/api/next"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(next["playback"]["current"]["track_id"], "v2");

        let previous: serde_json::Value = client
            .post(format!("{base}/api/previous"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(previous["playback"]["current"]["track_id"], "v1");

        let queue: serde_json::Value = client
            .get(format!("{base}/api/queue"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(queue["items"].as_array().unwrap().len(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn queue_next_inserts_after_the_current_track() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();
        for id in ["aaaaaaaaaaa", "bbbbbbbbbbb", "ccccccccccc"] {
            client
                .post(format!("{base}/api/queue"))
                .json(&QueueRequest {
                    track: track(id),
                    position: None,
                })
                .send()
                .await
                .unwrap();
        }
        let body: serde_json::Value = client
            .post(format!("{base}/api/queue"))
            .json(&QueueRequest {
                track: track("ddddddddddd"),
                position: Some(QueuePosition::Next),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids: Vec<_> = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["track"]["track_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec!["aaaaaaaaaaa", "ddddddddddd", "bbbbbbbbbbb", "ccccccccccc"]
        );
        assert_eq!(body["current"], 0);
        server.abort();
    }

    #[tokio::test]
    async fn queue_mutations() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();
        client
            .post(format!("{base}/api/play/playlist"))
            .json(&PlayPlaylistRequest {
                playlist_id: "p1".to_string(),
                provider: ProviderId::Youtube,
            })
            .send()
            .await
            .unwrap();
        let added: serde_json::Value = client
            .post(format!("{base}/api/queue"))
            .json(&QueueRequest {
                track: track("9bZkp7q19f0"),
                position: None,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(added["items"].as_array().unwrap().len(), 3);

        let played_next: serde_json::Value = client
            .post(format!("{base}/api/queue/play-next"))
            .json(&PlayNextRequest { index: 2 })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(played_next["items"][1]["track"]["track_id"], "9bZkp7q19f0");

        let reordered: serde_json::Value = client
            .post(format!("{base}/api/queue/reorder"))
            .json(&ReorderQueueRequest { from: 0, to: 1 })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(reordered["items"][0]["track"]["track_id"], "9bZkp7q19f0");

        let removed: serde_json::Value = client
            .post(format!("{base}/api/queue/remove"))
            .json(&RemoveQueueRequest { index: 0 })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(removed["items"].as_array().unwrap().len(), 2);

        let cleared: serde_json::Value = client
            .delete(format!("{base}/api/queue"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cleared["items"].as_array().unwrap().len(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn play_format_switches_the_current_track_in_place() {
        let downloads = Arc::new(MockDownloads::default());
        let (base, server) = start_server(test_state_with_downloads(
            Arc::new(MockMusicApi::default()),
            downloads.clone(),
        ))
        .await;
        let client = reqwest::Client::new();
        let track = formatted_media_track(ProviderId::Youtube, "dQw4w9WgXcQ");

        let started: serde_json::Value = client
            .post(format!("{base}/api/play/track"))
            .json(&PlayTrackRequest {
                track: track.clone(),
                play: None,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(started["playback"]["state"], "playing");
        client
            .post(format!("{base}/api/seek"))
            .json(&SeekRequest {
                position_secs: 42.5,
            })
            .send()
            .await
            .unwrap();

        let video_position = client
            .post(format!("{base}/api/play/format"))
            .json(&PlayFormatRequest {
                format_id: "video-1080p".to_string(),
                position_secs: Some(42.5),
                play: Some(false),
            })
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        assert_eq!(video_position["playback"]["state"], "paused");
        assert_eq!(
            video_position["playback"]["current"]["track_id"],
            "dQw4w9WgXcQ"
        );
        assert_eq!(
            video_position["playback"]["current"]["source"]["url"],
            "https://example.com/video.mp4"
        );
        assert_eq!(
            video_position["playback"]["current"]["source"]["kind"],
            "video"
        );
        assert_eq!(
            video_position["playback"]["current"]["formats"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let position = video_position["playback"]["position_secs"]
            .as_f64()
            .unwrap();
        assert!((position - 42.5).abs() < 1.0, "position was {position}");
        assert_eq!(video_position["queue_length"], 1);
        assert_eq!(
            downloads
                .queued_tracks
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .source
                .as_deref()
                .unwrap()
                .kind,
            recvrd_api::MediaKind::Audio
        );

        let switched_audio: serde_json::Value = client
            .post(format!("{base}/api/play/format"))
            .json(&PlayFormatRequest {
                format_id: "audio".to_string(),
                position_secs: Some(50.0),
                play: Some(true),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(switched_audio["playback"]["state"], "playing");
        assert_eq!(
            switched_audio["playback"]["current"]["source"]["url"],
            "https://example.com/audio.mp3"
        );
        let position = switched_audio["playback"]["position_secs"]
            .as_f64()
            .unwrap();
        assert!((position - 50.0).abs() < 1.0, "position was {position}");

        let paused: serde_json::Value = client
            .post(format!("{base}/api/pause"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(paused["playback"]["state"], "paused");
        let paused_position = paused["playback"]["position_secs"].as_f64().unwrap();
        let paused_audio: serde_json::Value = client
            .post(format!("{base}/api/play/format"))
            .json(&PlayFormatRequest {
                format_id: "video-1080p".to_string(),
                position_secs: None,
                play: None,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(paused_audio["playback"]["state"], "paused");
        assert_eq!(
            paused_audio["playback"]["current"]["source"]["url"],
            "https://example.com/video.mp4"
        );
        let position = paused_audio["playback"]["position_secs"].as_f64().unwrap();
        assert!(
            (position - paused_position).abs() < 0.5,
            "position was {position}, expected {paused_position}"
        );

        let unknown = client
            .post(format!("{base}/api/play/format"))
            .json(&PlayFormatRequest {
                format_id: "missing".to_string(),
                position_secs: None,
                play: None,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(unknown.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: serde_json::Value = unknown.json().await.unwrap();
        assert_eq!(body["error"]["code"], "bad_request");
        server.abort();
    }

    #[tokio::test]
    async fn play_track_without_play_prepares_a_video_track() {
        let downloads = Arc::new(MockDownloads::default());
        let (base, server) = start_server(test_state_with_downloads(
            Arc::new(MockMusicApi::default()),
            downloads.clone(),
        ))
        .await;
        let mut track = formatted_media_track(ProviderId::Youtube, "dQw4w9WgXcQ");
        track.source = Some(Box::new(
            track
                .formats
                .iter()
                .find(|format| format.source.kind == recvrd_api::MediaKind::Video)
                .unwrap()
                .source
                .clone(),
        ));
        let prepared: serde_json::Value = reqwest::Client::new()
            .post(format!("{base}/api/play/track"))
            .json(&PlayTrackRequest {
                track,
                play: Some(false),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(prepared["playback"]["state"], "paused");
        assert_eq!(prepared["playback"]["current"]["source"]["kind"], "video");
        assert_eq!(prepared["playback"]["position_secs"], 0.0);
        assert!(downloads.queued.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn mute_output_route_keeps_playback_and_volume() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();
        client
            .post(format!("{base}/api/play/track"))
            .json(&PlayTrackRequest {
                track: track("dQw4w9WgXcQ"),
                play: None,
            })
            .send()
            .await
            .unwrap();
        for muted in [true, false] {
            let response = client
                .post(format!("{base}/api/mute"))
                .json(&MuteRequest { muted })
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            let status: serde_json::Value = response.json().await.unwrap();
            assert_eq!(status["playback"]["state"], "playing");
            assert_eq!(status["playback"]["volume"], 50);
        }
        server.abort();
    }

    #[tokio::test]
    async fn play_track_transport_and_modes() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        let started: serde_json::Value = client
            .post(format!("{base}/api/play/track"))
            .json(&PlayTrackRequest {
                track: track("dQw4w9WgXcQ"),
                play: None,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(started["playback"]["state"], "playing");
        assert_eq!(started["playback"]["current"]["track_id"], "dQw4w9WgXcQ");

        let seeked: serde_json::Value = client
            .post(format!("{base}/api/seek"))
            .json(&SeekRequest {
                position_secs: 42.5,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(seeked["playback"]["state"], "playing");
        let position = seeked["playback"]["position_secs"].as_f64().unwrap();
        assert!((position - 42.5).abs() < 1.0, "position was {position}");

        let shuffled: serde_json::Value = client
            .post(format!("{base}/api/shuffle"))
            .json(&ShuffleRequest { enabled: true })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(shuffled["playback"]["shuffle"], true);

        let repeated: serde_json::Value = client
            .post(format!("{base}/api/repeat"))
            .json(&RepeatRequest {
                repeat: ApiRepeatMode::All,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(repeated["playback"]["repeat"], "all");

        let paused: serde_json::Value = client
            .post(format!("{base}/api/pause"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(paused["playback"]["state"], "paused");

        let resumed: serde_json::Value = client
            .post(format!("{base}/api/resume"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(resumed["playback"]["state"], "playing");
        server.abort();
    }

    #[tokio::test]
    async fn play_track_and_queue_add_reject_invalid_track_ids() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        for track_id in ["../../x", "too-short", ""] {
            let response = client
                .post(format!("{base}/api/play/track"))
                .json(&PlayTrackRequest {
                    track: track(track_id),
                    play: None,
                })
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
            let body: serde_json::Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], "bad_request");

            let response = client
                .post(format!("{base}/api/queue"))
                .json(&QueueRequest {
                    track: track(track_id),
                    position: None,
                })
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
            let body: serde_json::Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], "bad_request");
        }
        server.abort();
    }

    #[tokio::test]
    async fn invalid_requests_are_rejected() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        let empty_search = client
            .get(format!("{base}/api/search?q="))
            .send()
            .await
            .unwrap();
        assert_eq!(empty_search.status(), reqwest::StatusCode::BAD_REQUEST);

        let bad_seek = client
            .post(format!("{base}/api/seek"))
            .json(&SeekRequest {
                position_secs: -1.0,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(bad_seek.status(), reqwest::StatusCode::BAD_REQUEST);

        let bad_remove = client
            .post(format!("{base}/api/queue/remove"))
            .json(&RemoveQueueRequest { index: 99 })
            .send()
            .await
            .unwrap();
        assert_eq!(bad_remove.status(), reqwest::StatusCode::BAD_REQUEST);

        let bad_reorder = client
            .post(format!("{base}/api/queue/reorder"))
            .json(&ReorderQueueRequest { from: 99, to: 0 })
            .send()
            .await
            .unwrap();
        assert_eq!(bad_reorder.status(), reqwest::StatusCode::BAD_REQUEST);

        // Pause/resume are idempotent even when nothing is playing.
        let idle_pause = client
            .post(format!("{base}/api/pause"))
            .send()
            .await
            .unwrap();
        assert_eq!(idle_pause.status(), reqwest::StatusCode::OK);
        let idle_status: serde_json::Value = idle_pause.json().await.unwrap();
        assert_eq!(idle_status["playback"]["state"], "stopped");
        server.abort();
    }

    #[tokio::test]
    async fn seek_rejects_non_finite_and_overflowing_positions() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        // 1e999 parses to positive infinity, and 1e300 is finite but
        // overflows a Duration. Both panicked the handler before the fix.
        // A raw body is needed here: a typed SeekRequest cannot hold
        // either value through serde_json.
        // 1e999 never reaches the handler: serde_json rejects the
        // out-of-range number during extraction, so the daemon answers
        // a bare 400. That is still a 400, not a panic.
        let response = client
            .post(format!("{base}/api/seek"))
            .header("Content-Type", "application/json")
            .body("{\"position_secs\":1e999}")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

        let response = client
            .post(format!("{base}/api/seek"))
            .header("Content-Type", "application/json")
            .body("{\"position_secs\":1e300}")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "bad_request");

        let valid = client
            .post(format!("{base}/api/seek"))
            .header("Content-Type", "application/json")
            .body("{\"position_secs\":42.5}")
            .send()
            .await
            .unwrap();
        assert_eq!(valid.status(), reqwest::StatusCode::OK);
        server.abort();
    }

    #[tokio::test]
    async fn upstream_failures_are_502_with_envelope() {
        let (base, server) = start_server(test_state_with(Arc::new(FailingMusicApi))).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/playlists"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "upstream_error");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("upstream unavailable")
        );
        server.abort();
    }

    #[tokio::test]
    async fn expired_session_returns_401_and_reports_the_state() {
        let (base, server) = start_server(expired_state()).await;
        let client = reqwest::Client::new();

        let response = client
            .get(format!("{base}/api/playlists?provider=youtube"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "auth_expired");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("session expired"), "{message}");
        assert!(message.contains("headers.txt"), "{message}");
        assert!(message.contains("restart the daemon"), "{message}");

        let status: serde_json::Value = client
            .get(format!("{base}/api/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        // The default provider is RSS, so the status auth is OK. The
        // expired YouTube session still appears on its provider entry.
        assert_eq!(status["auth"]["state"], "ok");

        let providers: serde_json::Value = client
            .get(format!("{base}/api/providers"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(providers[0]["auth"]["state"], "ok");
        assert_eq!(providers[1]["auth"]["state"], "expired");
        server.abort();
    }

    #[tokio::test]
    async fn expired_session_play_playlist_returns_401() {
        let music = Arc::new(MockMusicApi {
            auth: Some(expired_auth()),
            fail_playlist: Some(format!("load playlist failed: {AUTH_EXPIRED_MESSAGE}")),
            ..Default::default()
        });
        let (base, server) = start_server(test_state_with(music)).await;
        let response = reqwest::Client::new()
            .post(format!("{base}/api/play/playlist"))
            .json(&PlayPlaylistRequest {
                playlist_id: "p1".to_string(),
                provider: ProviderId::Youtube,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "auth_expired");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("restart the daemon"), "{message}");
        server.abort();
    }

    #[tokio::test]
    async fn expired_session_plays_a_public_playlist_with_tracks() {
        // A public playlist still returns tracks without a session.
        // The expired state must not block that playback.
        let music = Arc::new(MockMusicApi {
            auth: Some(expired_auth()),
            ..Default::default()
        });
        let (base, server) = start_server(test_state_with(music)).await;
        let response = reqwest::Client::new()
            .post(format!("{base}/api/play/playlist"))
            .json(&PlayPlaylistRequest {
                playlist_id: "MPREb_public".to_string(),
                provider: ProviderId::Youtube,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let status: Status = response.json().await.unwrap();
        // Public playback works even with an expired YouTube session.
        // The default provider is RSS, so the status auth is OK.
        assert_eq!(status.auth.state, AuthState::Ok);
        assert_eq!(status.queue_length, 2);
        server.abort();
    }

    #[tokio::test]
    async fn playlist_detail_loads_direct_without_the_library() {
        // The detail route reads the playlist direct. The library
        // load fails here, so a route that used it would return 401.
        let music = Arc::new(MockMusicApi {
            auth: Some(expired_auth()),
            fail_playlists: Some(format!("load playlists failed: {AUTH_EXPIRED_MESSAGE}")),
            playlist_detail: Some(Ok(PlaylistDetail {
                playlist: Playlist {
                    id: "p1".to_string(),
                    name: "Playlist One".to_string(),
                    subtitle: "Artist".to_string(),
                    ..Default::default()
                },
                tracks: vec![track("v1"), track("v2")],
            })),
            ..Default::default()
        });
        let (base, server) = start_server(test_state_with(music)).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/playlists/p1"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let detail: PlaylistDetail = response.json().await.unwrap();
        assert_eq!(detail.playlist.name, "Playlist One");
        assert_eq!(detail.tracks.len(), 2);
        server.abort();
    }

    #[tokio::test]
    async fn playlist_detail_marks_cached_tracks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("downloads/youtube")).unwrap();
        std::fs::write(
            dir.path().join("downloads/youtube/dQw4w9WgXcQ.mp4"),
            b"audio",
        )
        .unwrap();
        let detail = PlaylistDetail {
            playlist: Playlist {
                id: "p1".to_string(),
                name: "Playlist One".to_string(),
                subtitle: "Artist".to_string(),
                ..Default::default()
            },
            tracks: vec![
                Track {
                    provider: ProviderId::Youtube,
                    track_id: "dQw4w9WgXcQ".to_string(),
                    title: "Track one".to_string(),
                    artist: "Artist".to_string(),
                    album: "Album".to_string(),
                    duration: "3:00".to_string(),
                    ..Default::default()
                },
                Track {
                    provider: ProviderId::Youtube,
                    track_id: "abcdefghijk".to_string(),
                    title: "Track two".to_string(),
                    artist: "Artist".to_string(),
                    album: "Album".to_string(),
                    duration: "3:00".to_string(),
                    ..Default::default()
                },
            ],
        };
        let music = Arc::new(MockMusicApi {
            playlist_detail: Some(Ok(detail)),
            ..Default::default()
        });
        let state = test_state_in_with(dir.path(), music, Arc::new(MockDownloads::default()));
        let (base, server) = start_server(state).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/playlists/p1"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        let tracks = body["tracks"].as_array().unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0]["cached"], true);
        assert!(tracks[1].get("cached").is_none());
        server.abort();
    }

    #[tokio::test]
    async fn search_marks_cached_tracks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("downloads/youtube")).unwrap();
        std::fs::write(
            dir.path().join("downloads/youtube/dQw4w9WgXcQ.mp4"),
            b"audio",
        )
        .unwrap();
        let music = Arc::new(MockMusicApi {
            search: Some(SearchResults {
                tracks: vec![
                    Track {
                        provider: ProviderId::Youtube,
                        track_id: "dQw4w9WgXcQ".to_string(),
                        title: "Track one".to_string(),
                        artist: "Artist".to_string(),
                        album: "Album".to_string(),
                        duration: "3:00".to_string(),
                        ..Default::default()
                    },
                    Track {
                        provider: ProviderId::Youtube,
                        track_id: "abcdefghijk".to_string(),
                        title: "Track two".to_string(),
                        artist: "Artist".to_string(),
                        album: "Album".to_string(),
                        duration: "3:00".to_string(),
                        ..Default::default()
                    },
                ],
                playlists: vec![],
            }),
            ..Default::default()
        });
        let state = test_state_in_with(dir.path(), music, Arc::new(MockDownloads::default()));
        let (base, server) = start_server(state).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/search?q=test"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        let tracks = body["tracks"].as_array().unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0]["cached"], true);
        assert!(tracks[1].get("cached").is_none());
        server.abort();
    }

    #[tokio::test]
    async fn online_search_includes_cached_tracks() {
        let dir = tempfile::tempdir().unwrap();
        seed_podverse_cache(dir.path());
        let music = Arc::new(MockMusicApi {
            search: Some(SearchResults {
                tracks: vec![],
                playlists: vec![],
            }),
            ..Default::default()
        });
        let state = test_state_in_with(dir.path(), music, Arc::new(MockDownloads::default()));
        let (base, server) = start_server(state).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/search?provider=podverse&q=Alpha"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        let tracks = body["tracks"].as_array().unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0]["provider"], "podverse");
        assert_eq!(tracks[0]["track_id"], "1002");
        assert_eq!(tracks[0]["title"], "Alpha song");
        assert_eq!(tracks[0]["cached"], true);
        server.abort();
    }

    #[tokio::test]
    async fn online_search_does_not_duplicate_cached_tracks() {
        let dir = tempfile::tempdir().unwrap();
        seed_podverse_cache(dir.path());
        let music = Arc::new(MockMusicApi {
            search: Some(SearchResults {
                tracks: vec![Track {
                    provider: ProviderId::Podverse,
                    track_id: "1002".to_string(),
                    title: "Alpha song".to_string(),
                    artist: "Artist".to_string(),
                    album: "Channel One".to_string(),
                    duration: "3:00".to_string(),
                    ..Default::default()
                }],
                playlists: vec![],
            }),
            ..Default::default()
        });
        let state = test_state_in_with(dir.path(), music, Arc::new(MockDownloads::default()));
        let (base, server) = start_server(state).await;
        let body: serde_json::Value = reqwest::Client::new()
            .get(format!("{base}/api/search?provider=podverse&q=Alpha"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let tracks = body["tracks"].as_array().unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0]["track_id"], "1002");
        assert_eq!(tracks[0]["cached"], true);
        server.abort();
    }

    #[tokio::test]
    async fn online_search_includes_cached_playlists() {
        let dir = tempfile::tempdir().unwrap();
        seed_podverse_cache(dir.path());
        let music = Arc::new(MockMusicApi {
            search: Some(SearchResults {
                tracks: vec![],
                playlists: vec![Playlist {
                    id: "42".to_string(),
                    name: "Channel One".to_string(),
                    ..Default::default()
                }],
            }),
            ..Default::default()
        });
        let state = test_state_in_with(dir.path(), music, Arc::new(MockDownloads::default()));
        let (base, server) = start_server(state).await;
        let body: serde_json::Value = reqwest::Client::new()
            .get(format!("{base}/api/search?provider=podverse&q=Channel"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let playlists = body["playlists"].as_array().unwrap();
        assert_eq!(playlists.len(), 2);
        assert_eq!(playlists[0]["id"], "42");
        assert_eq!(playlists[0]["name"], "Channel One");
        assert_eq!(playlists[1]["id"], "43");
        assert_eq!(playlists[1]["name"], "Channel Two");
        assert_eq!(playlists[1]["item_count"], 1);
        server.abort();
    }

    #[tokio::test]
    async fn online_search_matches_a_cached_playlist_name_only() {
        let dir = tempfile::tempdir().unwrap();
        let track = CoreTrack {
            provider: ProviderId::Podverse,
            track_id: "2001".to_string(),
            title: "Song".to_string(),
            author: "Artist".to_string(),
            album: "Album".to_string(),
            duration: "3:00".to_string(),
            source: None,
            formats: Vec::new(),
            metadata: Some(Box::new(common_structs::TrackMetadata {
                channel_id: Some("77".to_string()),
                channel_title: Some("Hidden Channel".to_string()),
                ..Default::default()
            })),
            liked: None,
        };
        write_cache_file(
            &dir.path().join("downloads/podverse/2001.mp3"),
            b"audio-data",
        );
        write_cache_file(
            &dir.path().join("downloads/podverse/2001.json"),
            serde_json::to_string(&track).unwrap().as_bytes(),
        );
        let music = Arc::new(MockMusicApi {
            search: Some(SearchResults {
                tracks: vec![],
                playlists: vec![],
            }),
            ..Default::default()
        });
        let state = test_state_in_with(dir.path(), music, Arc::new(MockDownloads::default()));
        let (base, server) = start_server(state).await;
        let body: serde_json::Value = reqwest::Client::new()
            .get(format!("{base}/api/search?provider=podverse&q=Hidden"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(body["tracks"].as_array().unwrap().is_empty());
        let playlists = body["playlists"].as_array().unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0]["id"], "77");
        assert_eq!(playlists[0]["name"], "Hidden Channel");
        assert_eq!(playlists[0]["item_count"], 1);
        server.abort();
    }

    #[test]
    fn merge_cached_search_results_deduplicates_feed_urls() {
        let online = Playlist {
            id: "channel-text-id".to_string(),
            name: "Feed".to_string(),
            feed_url: Some("https://Example.COM:443/feed.xml#latest".to_string()),
            ..Default::default()
        };
        let cached = Playlist {
            id: "357".to_string(),
            name: "Feed".to_string(),
            feed_url: Some("https://example.com/feed.xml".to_string()),
            ..Default::default()
        };
        let other = Playlist {
            id: "other".to_string(),
            name: "Other".to_string(),
            feed_url: Some("https://example.com/other.xml".to_string()),
            ..Default::default()
        };
        let merged = merge_cached_search_results(
            SearchResults {
                tracks: Vec::new(),
                playlists: vec![online],
            },
            SearchResults {
                tracks: Vec::new(),
                playlists: vec![cached, other],
            },
        );
        assert_eq!(merged.playlists.len(), 2);
        assert_eq!(merged.playlists[0].id, "channel-text-id");
        assert_eq!(merged.playlists[1].id, "other");
    }

    #[test]
    fn canonical_feed_url_removes_userinfo_default_port_and_fragment() {
        assert_eq!(
            canonical_feed_url("https://user:pass@Example.COM:443/feed.xml?key=value#latest")
                .as_deref(),
            Some("https://example.com/feed.xml?key=value")
        );
    }

    #[tokio::test]
    async fn podverse_playlists_link_matching_rss_feeds() {
        let dir = tempfile::tempdir().unwrap();
        let feed_url = "https://example.com/feed.xml";
        let rss = rss_with_feed(dir.path(), feed_url, "Test Feed");
        let playlist = Playlist {
            id: "channel-text-id".to_string(),
            name: "Podverse Feed".to_string(),
            feed_url: Some("https://Example.COM:443/feed.xml#latest".to_string()),
            ..Default::default()
        };
        let music = Arc::new(MockMusicApi {
            search: Some(SearchResults {
                tracks: Vec::new(),
                playlists: vec![playlist.clone()],
            }),
            playlist_detail: Some(Ok(PlaylistDetail {
                playlist,
                tracks: Vec::new(),
            })),
            ..Default::default()
        });
        let mut state = test_state_in_with_providers(
            dir.path(),
            music,
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Rss, ProviderId::Podverse, ProviderId::Youtube],
        );
        state.rss = rss;
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();

        let search: serde_json::Value = client
            .get(format!("{base}/api/search?provider=podverse&q=feed"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let link = &search["playlists"][0]["links"][0];
        assert_eq!(link["provider"], "rss");
        assert_eq!(link["id"], provider_rss::feed_id(feed_url));
        assert_eq!(link["name"], "Test Feed");

        let detail: serde_json::Value = client
            .get(format!(
                "{base}/api/playlists/channel-text-id?provider=podverse"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["playlist"]["links"][0]["provider"], "rss");
        assert_eq!(
            detail["playlist"]["links"][0]["id"],
            provider_rss::feed_id(feed_url)
        );
        server.abort();
    }

    #[tokio::test]
    async fn track_detail_marks_a_cached_track() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("downloads/podverse")).unwrap();
        std::fs::write(dir.path().join("downloads/podverse/52369.mp3"), b"audio").unwrap();
        let music = Arc::new(MockMusicApi {
            track_detail: Some(Ok(TrackDetail {
                track: Track {
                    provider: ProviderId::Podverse,
                    track_id: "52369".to_string(),
                    title: "Episode".to_string(),
                    artist: "Channel".to_string(),
                    album: "Show".to_string(),
                    duration: "30:00".to_string(),
                    ..Default::default()
                },
                description: None,
            })),
            ..Default::default()
        });
        let state = test_state_in_with_providers(
            dir.path(),
            music,
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Rss, ProviderId::Podverse, ProviderId::Youtube],
        );
        let (base, server) = start_server(state).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/tracks/podverse/52369"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["track"]["cached"], true);
        server.abort();
    }

    #[tokio::test]
    async fn track_stats_reports_a_cached_file() {
        let dir = tempfile::tempdir().unwrap();
        seed_podverse_cache(dir.path());
        let (base, server) = start_server(test_state_in_with_providers(
            dir.path(),
            Arc::new(MockMusicApi::default()),
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Rss, ProviderId::Podverse, ProviderId::Youtube],
        ))
        .await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/tracks/podverse/1002/stats"))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert_eq!(status, reqwest::StatusCode::OK, "{text}");
        let body: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(body["track"]["title"], "Alpha song");
        assert_eq!(body["file"]["cached"], true);
        assert_eq!(body["file"]["size_bytes"], 10);
        assert!(body["file"]["path"].as_str().unwrap().ends_with("1002.mp3"));
        assert_eq!(body["history"]["play_count"], 0);
        assert!(body["playback"]["mode"].is_string());
        server.abort();
    }

    #[tokio::test]
    async fn track_stats_probes_a_local_audio_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("song.wav");
        write_wav(&path);
        let music = Arc::new(MockMusicApi {
            track_detail: Some(Ok(TrackDetail {
                track: Track {
                    provider: ProviderId::Local,
                    track_id: "0123456789abcdef0123456789abcdef".to_string(),
                    title: "Wav song".to_string(),
                    artist: "Artist".to_string(),
                    album: "Local files".to_string(),
                    duration: "0:01".to_string(),
                    source: Some(Box::new(common_structs::TrackSource {
                        url: format!("file://{}", path.display()),
                        mime: Some("audio/wav".to_string()),
                        length: None,
                        seekable: true,
                        kind: common_structs::MediaKind::Audio,
                    })),
                    ..Default::default()
                },
                description: None,
            })),
            ..Default::default()
        });
        let state = test_state_in_with_providers(
            dir.path(),
            music,
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Local],
        );
        let (base, server) = start_server(state).await;
        let body: serde_json::Value = reqwest::Client::new()
            .get(format!(
                "{base}/api/tracks/local/0123456789abcdef0123456789abcdef/stats"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["file"]["cached"], true);
        assert_eq!(body["audio"]["container"], "wav");
        assert_eq!(body["audio"]["sample_rate"], 8000);
        assert_eq!(body["audio"]["channels"], 1);
        assert_eq!(body["audio"]["bits_per_sample"], 16);
        server.abort();
    }

    #[tokio::test]
    async fn track_stats_redacts_a_source_url() {
        let dir = tempfile::tempdir().unwrap();
        let track = CoreTrack {
            provider: ProviderId::Podverse,
            track_id: "3003".to_string(),
            title: "Remote".to_string(),
            author: "Artist".to_string(),
            album: "Channel One".to_string(),
            duration: "3:00".to_string(),
            source: Some(Box::new(common_structs::TrackSource {
                url: "https://example.com/song.mp3?token=secret".to_string(),
                mime: Some("audio/mpeg".to_string()),
                length: Some(10),
                seekable: true,
                kind: common_structs::MediaKind::Audio,
            })),
            formats: Vec::new(),
            metadata: None,
            liked: None,
        };
        write_cache_file(
            &dir.path().join("downloads/podverse/3003.mp3"),
            b"audio-data",
        );
        write_cache_file(
            &dir.path().join("downloads/podverse/3003.json"),
            serde_json::to_string(&track).unwrap().as_bytes(),
        );
        let (base, server) = start_server(test_state_in_with_providers(
            dir.path(),
            Arc::new(MockMusicApi::default()),
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Rss, ProviderId::Podverse, ProviderId::Youtube],
        ))
        .await;
        let body: serde_json::Value = reqwest::Client::new()
            .get(format!("{base}/api/tracks/podverse/3003/stats"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["source"]["url"], "https://example.com/song.mp3");
        assert_eq!(body["file"]["cached"], true);
        server.abort();
    }

    #[tokio::test]
    async fn rss_playlist_detail_with_an_expired_youtube_file_returns_502() {
        // An expired YouTube file must not turn an RSS failure into
        // an auth error. RSS needs no auth.
        let artwork = Arc::new(ArtworkCache::with_fetcher(
            std::env::temp_dir().join("recvrd-test-covers"),
            0,
            Arc::new(FakeCovers::new()),
        ));
        let state = test_state_with_auth(
            AuthStatus::expired("/tmp/headers.txt", AUTH_EXPIRED_MESSAGE),
            Arc::new(FailingMusicApi),
            Arc::new(MockDownloads::default()),
            artwork,
        );
        let (base, server) = start_server(state).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/playlists/p1?provider=rss"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "upstream_error");
        server.abort();
    }

    #[tokio::test]
    async fn rss_play_playlist_with_an_expired_youtube_file_returns_502() {
        // The play route uses the same provider check as the detail
        // route. An RSS failure stays a 502.
        let artwork = Arc::new(ArtworkCache::with_fetcher(
            std::env::temp_dir().join("recvrd-test-covers"),
            0,
            Arc::new(FakeCovers::new()),
        ));
        let state = test_state_with_auth(
            AuthStatus::expired("/tmp/headers.txt", AUTH_EXPIRED_MESSAGE),
            Arc::new(FailingMusicApi),
            Arc::new(MockDownloads::default()),
            artwork,
        );
        let (base, server) = start_server(state).await;
        let response = reqwest::Client::new()
            .post(format!("{base}/api/play/playlist"))
            .json(&PlayPlaylistRequest {
                playlist_id: "p1".to_string(),
                provider: ProviderId::Rss,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "upstream_error");
        server.abort();
    }

    #[tokio::test]
    async fn transient_failure_while_expired_returns_502() {
        // The state is Expired, but the error is a network failure, not
        // an expiry. It must stay a 502.
        let music = Arc::new(MockMusicApi {
            auth: Some(expired_auth()),
            fail_playlists: Some("upstream unavailable".to_string()),
            ..Default::default()
        });
        let (base, server) = start_server(test_state_with(music)).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/playlists"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "upstream_error");
        server.abort();
    }

    #[tokio::test]
    async fn unavailable_client_with_an_expired_file_returns_502() {
        // With no live client, the daemon cannot tell a network failure
        // from an expiry. A provider error stays a 502 instead of
        // guessing auth_expired.
        let (base, server) = start_server(unavailable_expired_state()).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/playlists"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "upstream_error");
        server.abort();
    }

    #[tokio::test]
    async fn unavailable_client_with_a_valid_file_returns_502() {
        let (base, server) =
            start_server(test_state_with(Arc::new(crate::music::UnavailableMusicApi))).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/playlists"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "upstream_error");
        server.abort();
    }

    #[tokio::test]
    async fn unavailable_client_with_an_expired_file_returns_401_for_edits() {
        // The edit path uses the same no-live-state rule as the
        // read paths. An expired file owns the failure.
        let (base, server) = start_server(unavailable_expired_state()).await;
        let response = reqwest::Client::new()
            .post(format!("{base}/api/playlists"))
            .json(&CreatePlaylistRequest {
                title: "Mix".to_string(),
                description: String::new(),
                privacy: recvrd_api::PlaylistPrivacy::Private,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "auth_expired");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("restart the daemon"), "{message}");
        server.abort();
    }

    #[tokio::test]
    async fn unavailable_client_with_a_valid_file_returns_502_for_edits() {
        let (base, server) =
            start_server(test_state_with(Arc::new(crate::music::UnavailableMusicApi))).await;
        let response = reqwest::Client::new()
            .post(format!("{base}/api/playlists"))
            .json(&CreatePlaylistRequest {
                title: "Mix".to_string(),
                description: String::new(),
                privacy: recvrd_api::PlaylistPrivacy::Private,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "upstream_error");
        server.abort();
    }

    #[tokio::test]
    async fn rss_failure_with_an_expired_youtube_file_returns_502() {
        // An expired YouTube file must not turn an RSS failure into
        // an auth error. RSS needs no auth.
        let artwork = Arc::new(ArtworkCache::with_fetcher(
            std::env::temp_dir().join("recvrd-test-covers"),
            0,
            Arc::new(FakeCovers::new()),
        ));
        let state = test_state_with_auth(
            AuthStatus::expired("/tmp/headers.txt", AUTH_EXPIRED_MESSAGE),
            Arc::new(FailingMusicApi),
            Arc::new(MockDownloads::default()),
            artwork,
        );
        let (base, server) = start_server(state).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/playlists?provider=rss"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "upstream_error");
        server.abort();
    }

    #[tokio::test]
    async fn commands_queue_downloads() {
        let downloads = Arc::new(MockDownloads::default());
        let (base, server) = start_server(test_state_with_downloads(
            Arc::new(MockMusicApi::default()),
            downloads.clone(),
        ))
        .await;
        let client = reqwest::Client::new();

        client
            .post(format!("{base}/api/play/playlist"))
            .json(&PlayPlaylistRequest {
                playlist_id: "p1".to_string(),
                provider: ProviderId::Youtube,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(
            downloads.playlists.lock().unwrap()[0],
            vec!["v1".to_string(), "v2".to_string()]
        );

        client
            .post(format!("{base}/api/queue"))
            .json(&QueueRequest {
                track: track("9bZkp7q19f0"),
                position: None,
            })
            .send()
            .await
            .unwrap();
        client
            .post(format!("{base}/api/play/track"))
            .json(&PlayTrackRequest {
                track: track("dQw4w9WgXcQ"),
                play: None,
            })
            .send()
            .await
            .unwrap();

        let queued = downloads.queued.lock().unwrap().clone();
        assert!(queued.contains(&"9bZkp7q19f0".to_string()));
        assert!(queued.contains(&"dQw4w9WgXcQ".to_string()));
        server.abort();
    }

    #[tokio::test]
    async fn play_playlist_queues_only_a_bounded_download_window() {
        let downloads = Arc::new(MockDownloads::default());
        let music = Arc::new(MockMusicApi {
            playlist_tracks: Some(
                (1..=5)
                    .map(|index| track(&format!("video-{index}")))
                    .collect(),
            ),
            ..Default::default()
        });
        let (base, server) =
            start_server(test_state_with_downloads(music, downloads.clone())).await;
        let response = reqwest::Client::new()
            .post(format!("{base}/api/play/playlist"))
            .json(&PlayPlaylistRequest {
                playlist_id: "p1".to_string(),
                provider: ProviderId::Youtube,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let status: serde_json::Value = response.json().await.unwrap();
        assert_eq!(status["queue_length"], 5);
        assert_eq!(
            downloads.playlists.lock().unwrap()[0],
            vec!["video-1".to_string(), "video-2".to_string()]
        );
        server.abort();
    }

    #[tokio::test]
    async fn retry_download_accepts_known_tracks_and_rejects_unknown() {
        let downloads = Arc::new(MockDownloads {
            retryable: true,
            ..MockDownloads::default()
        });
        let (base, server) = start_server(test_state_with_downloads(
            Arc::new(MockMusicApi::default()),
            downloads,
        ))
        .await;
        let client = reqwest::Client::new();

        let accepted = client
            .post(format!("{base}/api/downloads/retry"))
            .json(&RetryDownloadRequest {
                provider: ProviderId::Youtube,
                track_id: "v1".to_string(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(accepted.status(), reqwest::StatusCode::ACCEPTED);
        server.abort();

        let (base, server) = start_server(test_state()).await;
        let missing = client
            .post(format!("{base}/api/downloads/retry"))
            .json(&RetryDownloadRequest {
                provider: ProviderId::Youtube,
                track_id: "missing".to_string(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
        server.abort();
    }

    #[tokio::test]
    async fn shutdown_ends_an_open_event_stream() {
        let mut state = test_state();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        state.shutdown = Some(shutdown_rx.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut shutdown_rx = shutdown_rx;
            axum::serve(listener, router(state))
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.changed().await;
                })
                .await
                .unwrap();
        });
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();
        let response = client
            .get(format!("{base}/api/events"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let mut stream = Box::pin(response.bytes_stream());
        let mut buffer = String::new();
        read_until(&mut stream, &mut buffer, "\n\n").await;
        assert!(buffer.contains("event: snapshot"));

        shutdown_tx.send(true).unwrap();

        let stopped = tokio::time::timeout(Duration::from_secs(2), server).await;
        assert!(
            stopped.is_ok(),
            "the server must stop with an open SSE stream"
        );
        assert!(stopped.unwrap().is_ok(), "the server task must not panic");
    }

    #[tokio::test]
    async fn visualizer_events_requires_a_pipewire_output() {
        let (base, server) = start_server(test_state()).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/visualizer/events"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn server_keeps_running_without_a_shutdown_signal() {
        let server = tokio::spawn(serve_until_shutdown(
            std::future::pending::<io::Result<()>>(),
            std::future::pending::<()>(),
        ));

        tokio::task::yield_now().await;
        tokio::time::advance(SHUTDOWN_TIMEOUT + Duration::from_secs(1)).await;
        tokio::task::yield_now().await;

        assert!(
            !server.is_finished(),
            "the daemon must not stop without a shutdown signal"
        );
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_gives_open_connections_a_bounded_wait() {
        let (signal_tx, signal_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve_until_shutdown(
            std::future::pending::<io::Result<()>>(),
            async move {
                let _ = signal_rx.await;
            },
        ));

        signal_tx.send(()).unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(SHUTDOWN_TIMEOUT + Duration::from_secs(1)).await;

        let result = server.await.unwrap();
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn sse_sends_snapshot_then_live_updates() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();
        let response = client
            .get(format!("{base}/api/events"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(
            response.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/event-stream")
        );
        assert_eq!(response.headers()["cache-control"], "no-cache");
        assert_eq!(response.headers()["x-accel-buffering"], "no");

        let mut stream = Box::pin(response.bytes_stream());
        let mut buffer = String::new();
        read_until(&mut stream, &mut buffer, "\n\n").await;
        let snapshot = last_sse_payload(&buffer);
        assert_eq!(snapshot["event"]["type"], "snapshot");
        assert_eq!(snapshot["event"]["status"]["playback"]["state"], "stopped");

        client
            .post(format!("{base}/api/volume"))
            .json(&VolumeRequest { volume: 80 })
            .send()
            .await
            .unwrap();
        read_until(
            &mut stream,
            &mut buffer,
            "\"volume\":80,\"repeat\":\"off\",\"shuffle\":false}}}",
        )
        .await;
        let live = last_sse_payload(&buffer);
        assert_eq!(live["id"].as_u64(), Some(last_event_id(&buffer)));
        assert_eq!(live["event"]["type"], "playback");
        assert_eq!(live["event"]["playback"]["volume"], 80);
        server.abort();
    }

    #[test]
    fn snapshot_backoff_spaces_lag_resends() {
        let start = Instant::now();
        let mut backoff = SnapshotBackoff::default();
        assert_eq!(backoff.reserve(start), Duration::ZERO);
        assert_eq!(
            backoff.reserve(start + Duration::from_millis(100)),
            Duration::from_millis(900)
        );
        assert_eq!(
            backoff.reserve(start + Duration::from_millis(500)),
            Duration::from_millis(1500)
        );
        assert_eq!(
            backoff.reserve(start + Duration::from_secs(5)),
            Duration::ZERO
        );
    }

    #[tokio::test]
    async fn sse_sends_heartbeat_without_event_id() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();
        let response = client
            .get(format!("{base}/api/events"))
            .send()
            .await
            .unwrap();
        let mut stream = Box::pin(response.bytes_stream());
        let mut buffer = String::new();
        // The first heartbeat arrives 15 s after the stream starts; the
        // shared read_until helper only waits 5 s, so wait here directly.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while !buffer.contains("event: heartbeat") {
            let chunk = tokio::time::timeout_at(deadline, stream.next())
                .await
                .expect("timed out waiting for SSE heartbeat")
                .expect("SSE stream ended")
                .expect("SSE stream error");
            buffer.push_str(&String::from_utf8_lossy(chunk.as_ref()));
        }
        let heartbeat_block = buffer
            .split("\n\n")
            .find(|block| block.contains("event: heartbeat"))
            .expect("heartbeat block");
        assert!(
            !heartbeat_block.lines().any(|line| line.starts_with("id:")),
            "heartbeat must not carry an id: {heartbeat_block}"
        );
        // Only the snapshot's id 0 is present: the heartbeat must not
        // advance Last-Event-ID, so replay after a reconnect is unchanged.
        assert_eq!(last_event_id(&buffer), 0);
        server.abort();
    }

    #[tokio::test]
    async fn sse_replays_events_after_last_event_id() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        let response = client
            .get(format!("{base}/api/events"))
            .send()
            .await
            .unwrap();
        let mut stream = Box::pin(response.bytes_stream());
        let mut buffer = String::new();
        read_until(&mut stream, &mut buffer, "\n\n").await;

        client
            .post(format!("{base}/api/volume"))
            .json(&VolumeRequest { volume: 80 })
            .send()
            .await
            .unwrap();
        read_until(
            &mut stream,
            &mut buffer,
            "\"volume\":80,\"repeat\":\"off\",\"shuffle\":false}}}",
        )
        .await;
        let resume_from = last_event_id(&buffer);
        drop(stream);

        // This update happens while the client is disconnected.
        client
            .post(format!("{base}/api/volume"))
            .json(&VolumeRequest { volume: 60 })
            .send()
            .await
            .unwrap();

        let response = client
            .get(format!("{base}/api/events"))
            .header("Last-Event-ID", resume_from.to_string())
            .send()
            .await
            .unwrap();
        let mut stream = Box::pin(response.bytes_stream());
        let mut replay = String::new();
        read_until(
            &mut stream,
            &mut replay,
            "\"volume\":60,\"repeat\":\"off\",\"shuffle\":false}}}",
        )
        .await;
        assert!(!replay.contains("event: snapshot"));
        assert!(last_event_id(&replay) > resume_from);
        let replayed = last_sse_payload(&replay);
        assert_eq!(replayed["id"].as_u64(), Some(last_event_id(&replay)));
        assert_eq!(replayed["event"]["type"], "playback");
        assert_eq!(replayed["event"]["playback"]["volume"], 60);
        server.abort();
    }

    #[tokio::test]
    async fn sse_replays_events_from_the_query_parameter() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        let response = client
            .get(format!("{base}/api/events"))
            .send()
            .await
            .unwrap();
        let mut stream = Box::pin(response.bytes_stream());
        let mut buffer = String::new();
        read_until(&mut stream, &mut buffer, "\n\n").await;

        client
            .post(format!("{base}/api/volume"))
            .json(&VolumeRequest { volume: 80 })
            .send()
            .await
            .unwrap();
        read_until(
            &mut stream,
            &mut buffer,
            "\"volume\":80,\"repeat\":\"off\",\"shuffle\":false}}}",
        )
        .await;
        let resume_from = last_event_id(&buffer);
        drop(stream);

        client
            .post(format!("{base}/api/volume"))
            .json(&VolumeRequest { volume: 60 })
            .send()
            .await
            .unwrap();

        let response = client
            .get(format!("{base}/api/events?last_event_id={resume_from}"))
            .send()
            .await
            .unwrap();
        let mut stream = Box::pin(response.bytes_stream());
        let mut replay = String::new();
        read_until(
            &mut stream,
            &mut replay,
            "\"volume\":60,\"repeat\":\"off\",\"shuffle\":false}}}",
        )
        .await;
        assert!(!replay.contains("event: snapshot"));
        server.abort();
    }

    #[tokio::test]
    async fn sse_unknown_last_event_id_resyncs_with_snapshot() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();
        let response = client
            .get(format!("{base}/api/events"))
            .header("Last-Event-ID", "9999")
            .send()
            .await
            .unwrap();
        let mut stream = Box::pin(response.bytes_stream());
        let mut buffer = String::new();
        read_until(&mut stream, &mut buffer, "\n\n").await;
        assert_eq!(last_event_id(&buffer), 0);
        server.abort();
    }

    #[tokio::test]
    async fn serves_web_ui_and_spa_fallback() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        let root = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(root.status(), 200);
        assert!(
            root.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/html")
        );
        assert!(root.text().await.unwrap().contains("id=\"app\""));

        let deep = client
            .get(format!("{base}/library/playlist"))
            .send()
            .await
            .unwrap();
        assert_eq!(deep.status(), 200);
        assert!(deep.text().await.unwrap().contains("id=\"app\""));

        let missing_asset = client
            .get(format!("{base}/assets/missing.js"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_asset.status(), reqwest::StatusCode::NOT_FOUND);

        let missing_api = client
            .get(format!("{base}/api/missing"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_api.status(), reqwest::StatusCode::NOT_FOUND);
        server.abort();
    }

    #[tokio::test]
    async fn serves_cached_cover_art_with_headers() {
        let dir = tempfile::tempdir().unwrap();
        let covers = Arc::new(FakeCovers::new());
        let artwork = Arc::new(ArtworkCache::with_fetcher(
            dir.path().join("covers"),
            0,
            covers.clone(),
        ));
        let (base, server) = start_server(test_state_with_artwork(artwork)).await;
        let client = reqwest::Client::new();

        let response = client
            .get(format!("{base}/api/tracks/youtube/abcdefghijk/cover"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "image/jpeg");
        assert_eq!(
            response.headers()["cache-control"],
            "public, max-age=604800, immutable"
        );
        let etag = response.headers()["etag"].to_str().unwrap().to_string();
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            b"\xFF\xD8\xFFfake-jpeg-data"
        );

        let cached = client
            .get(format!("{base}/api/tracks/youtube/abcdefghijk/cover"))
            .header("If-None-Match", etag)
            .send()
            .await
            .unwrap();
        assert_eq!(cached.status(), reqwest::StatusCode::NOT_MODIFIED);
        assert_eq!(covers.calls(), 1);
        assert!(
            std::fs::read_dir(dir.path().join("covers"))
                .unwrap()
                .filter_map(Result::ok)
                .all(|entry| entry
                    .path()
                    .extension()
                    .is_none_or(|extension| extension != "tmp"))
        );
        server.abort();
    }

    #[tokio::test]
    async fn serves_png_cover_art_with_the_png_content_type() {
        let dir = tempfile::tempdir().unwrap();
        let covers = Arc::new(FakeCovers::new());
        let artwork = Arc::new(ArtworkCache::with_fetcher(
            dir.path().join("covers"),
            0,
            covers.clone(),
        ));
        let (base, server) = start_server(test_state_with_artwork(artwork)).await;
        let client = reqwest::Client::new();

        let response = client
            .get(format!("{base}/api/tracks/youtube/pngcover123/cover"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "image/png");
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            b"\x89PNG\r\n\x1a\nfake-png-data"
        );
        server.abort();
    }

    #[test]
    fn detects_cover_content_types() {
        assert_eq!(cover_content_type(b"\x89PNG\r\n\x1a\nrest"), "image/png");
        assert_eq!(cover_content_type(b"\xFF\xD8\xFFrest"), "image/jpeg");
        assert_eq!(
            cover_content_type(b"RIFF\x00\x00\x00\x00WEBPrest"),
            "image/webp"
        );
        assert_eq!(cover_content_type(b"GIF89arest"), "image/gif");
        assert_eq!(
            cover_content_type(b"not an image"),
            "application/octet-stream"
        );
    }

    fn playlist_track(provider: ProviderId, track_id: &str, title: &str) -> Track {
        Track {
            provider,
            track_id: track_id.to_string(),
            title: title.to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            duration: "3:00".to_string(),
            ..Default::default()
        }
    }

    fn local_playlist_track(track_id: &str, path: &Path, title: &str) -> Track {
        Track {
            provider: ProviderId::Local,
            track_id: track_id.to_string(),
            title: title.to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            duration: "3:00".to_string(),
            source: Some(Box::new(common_structs::TrackSource {
                url: format!("file://{}", path.display()),
                mime: None,
                length: None,
                seekable: true,
                kind: common_structs::MediaKind::Audio,
            })),
            ..Default::default()
        }
    }

    async fn create_test_local_playlist(base: &str, client: &reqwest::Client) -> String {
        client
            .post(format!("{base}/api/local-playlists"))
            .json(&LocalPlaylistNameRequest {
                name: "Mix".to_string(),
            })
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn add_test_local_playlist_track(
        base: &str,
        client: &reqwest::Client,
        id: &str,
        track: Track,
    ) {
        let response = client
            .post(format!("{base}/api/local-playlists/{id}/tracks"))
            .json(&AddLocalPlaylistTrackRequest { track })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }

    #[tokio::test]
    async fn local_playlist_play_skips_unavailable_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let playable_path = dir.path().join("playable.mp3");
        std::fs::write(&playable_path, b"audio").unwrap();
        let downloads = Arc::new(MockDownloads::default());
        let state = test_state_in_with_providers(
            dir.path(),
            Arc::new(MockMusicApi::default()),
            downloads.clone(),
            vec![ProviderId::Local, ProviderId::Rss, ProviderId::Youtube],
        );
        state
            .settings
            .set_mode(ProviderId::Rss, PlaybackMode::Stream)
            .unwrap();
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();
        let id = create_test_local_playlist(&base, &client).await;
        let local_id = "b".repeat(32);
        let rss_id = "1".repeat(32);

        for track in [
            playlist_track(ProviderId::Podverse, "YvIRJrjZVe", "Unconfigured"),
            local_playlist_track(&"a".repeat(32), &dir.path().join("missing.mp3"), "Missing"),
            local_playlist_track(&local_id, &playable_path, "Playable"),
            playlist_track(ProviderId::Youtube, "abcdefghijk", "YouTube"),
            playlist_track(ProviderId::Rss, &rss_id, "RSS"),
        ] {
            add_test_local_playlist_track(&base, &client, &id, track).await;
        }

        let response = client
            .post(format!("{base}/api/local-playlists/{id}/play"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let started: serde_json::Value = response.json().await.unwrap();
        assert_eq!(started["playback"]["state"], "playing");
        assert_eq!(started["playback"]["current"]["track_id"], local_id);
        assert_eq!(started["queue_length"], 3);

        let queue: serde_json::Value = client
            .get(format!("{base}/api/queue"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ids: Vec<_> = queue["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["track"]["track_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![local_id, "abcdefghijk".to_string(), rss_id.clone()]
        );
        assert_eq!(
            *downloads.playlists.lock().unwrap(),
            vec![vec!["abcdefghijk".to_string()]]
        );
        server.abort();
    }

    #[tokio::test]
    async fn local_playlist_play_skips_uncached_tracks_offline() {
        let dir = tempfile::tempdir().unwrap();
        let cached_id = "cached12345";
        std::fs::create_dir_all(dir.path().join("downloads/youtube")).unwrap();
        std::fs::write(
            dir.path()
                .join(format!("downloads/youtube/{cached_id}.mp4")),
            b"audio",
        )
        .unwrap();
        let downloads = Arc::new(MockDownloads::default());
        let state = test_state_in_with_providers(
            dir.path(),
            Arc::new(MockMusicApi::default()),
            downloads.clone(),
            vec![ProviderId::Local, ProviderId::Youtube],
        );
        state.settings.set_offline(true).unwrap();
        state.playback.lock().await.set_offline(true).await.unwrap();
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();
        let id = create_test_local_playlist(&base, &client).await;

        add_test_local_playlist_track(
            &base,
            &client,
            &id,
            playlist_track(ProviderId::Youtube, "uncached123", "Uncached"),
        )
        .await;
        add_test_local_playlist_track(
            &base,
            &client,
            &id,
            playlist_track(ProviderId::Youtube, cached_id, "Cached"),
        )
        .await;

        let response = client
            .post(format!("{base}/api/local-playlists/{id}/play"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let started: serde_json::Value = response.json().await.unwrap();
        assert_eq!(started["playback"]["current"]["track_id"], cached_id);
        assert_eq!(started["queue_length"], 1);
        assert!(downloads.playlists.lock().unwrap().is_empty());

        let uncached_id = create_test_local_playlist(&base, &client).await;
        add_test_local_playlist_track(
            &base,
            &client,
            &uncached_id,
            playlist_track(ProviderId::Youtube, "uncached456", "Uncached"),
        )
        .await;
        let rejected = client
            .post(format!("{base}/api/local-playlists/{uncached_id}/play"))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
        server.abort();
    }

    #[tokio::test]
    async fn local_playlists_create_add_reorder_and_delete() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        let created = client
            .post(format!("{base}/api/local-playlists"))
            .json(&LocalPlaylistNameRequest {
                name: "  Mix  ".to_string(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), reqwest::StatusCode::CREATED);
        let created: serde_json::Value = created.json().await.unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        assert_eq!(id.len(), 32);
        assert_eq!(created["name"], "Mix");
        assert_eq!(created["subtitle"], "Local playlist");
        assert_eq!(created["item_count"], 0);

        let list: serde_json::Value = client
            .get(format!("{base}/api/local-playlists"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["id"], id);

        let tracks = [
            (
                ProviderId::Youtube,
                "abcdefghijk".to_string(),
                "YouTube track",
            ),
            (ProviderId::Rss, "1".repeat(32), "RSS track"),
            (
                ProviderId::Podverse,
                "YvIRJrjZVe".to_string(),
                "Podverse track",
            ),
            (ProviderId::Local, "2".repeat(32), "Local track"),
        ];
        for (provider, track_id, title) in tracks {
            let added = client
                .post(format!("{base}/api/local-playlists/{id}/tracks"))
                .json(&AddLocalPlaylistTrackRequest {
                    track: Track {
                        provider,
                        track_id,
                        title: title.to_string(),
                        artist: "Artist".to_string(),
                        album: "Album".to_string(),
                        duration: "3:00".to_string(),
                        ..Default::default()
                    },
                })
                .send()
                .await
                .unwrap();
            assert_eq!(added.status(), reqwest::StatusCode::OK);
        }

        let detail: serde_json::Value = client
            .get(format!("{base}/api/local-playlists/{id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["playlist"]["item_count"], 4);
        assert_eq!(detail["tracks"].as_array().unwrap().len(), 4);
        assert!(
            detail["tracks"][3].get("cached").is_none(),
            "a local track without a file is not cached"
        );

        let removed = client
            .post(format!("{base}/api/local-playlists/{id}/tracks/remove"))
            .json(&RemoveLocalPlaylistTrackRequest { index: 1 })
            .send()
            .await
            .unwrap();
        assert_eq!(removed.status(), reqwest::StatusCode::OK);
        let removed: serde_json::Value = removed.json().await.unwrap();
        assert_eq!(removed["tracks"].as_array().unwrap().len(), 3);

        let reordered = client
            .post(format!("{base}/api/local-playlists/{id}/tracks/reorder"))
            .json(&ReorderLocalPlaylistTrackRequest { from: 0, to: 2 })
            .send()
            .await
            .unwrap();
        assert_eq!(reordered.status(), reqwest::StatusCode::OK);
        let reordered: serde_json::Value = reordered.json().await.unwrap();
        assert_eq!(reordered["tracks"][0]["title"], "Podverse track");
        assert_eq!(reordered["tracks"][2]["title"], "YouTube track");

        let renamed = client
            .put(format!("{base}/api/local-playlists/{id}"))
            .json(&LocalPlaylistNameRequest {
                name: "  Road trip  ".to_string(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(renamed.status(), reqwest::StatusCode::OK);
        let renamed: serde_json::Value = renamed.json().await.unwrap();
        assert_eq!(renamed["name"], "Road trip");

        let deleted = client
            .delete(format!("{base}/api/local-playlists/{id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(deleted.status(), reqwest::StatusCode::OK);
        assert_eq!(
            deleted.json::<serde_json::Value>().await.unwrap()["ok"],
            true
        );

        let missing = client
            .get(format!("{base}/api/local-playlists/{id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
        server.abort();
    }

    #[tokio::test]
    async fn local_playlist_exports_opml_without_url_queries() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();
        let id = create_test_local_playlist(&base, &client).await;
        let mut track = playlist_track(ProviderId::Youtube, "abcdefghijk", "Song");
        track.source = Some(Box::new(common_structs::TrackSource {
            url: "https://example.com/audio.mp3?token=secret#part".to_string(),
            mime: Some("audio/mpeg".to_string()),
            length: None,
            seekable: true,
            kind: common_structs::MediaKind::Audio,
        }));
        add_test_local_playlist_track(&base, &client, &id, track).await;

        let response = client
            .get(format!("{base}/api/local-playlists/{id}/opml"))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert!(
            response.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("application/xml")
        );
        let disposition = response.headers()["content-disposition"].to_str().unwrap();
        assert_eq!(disposition, "attachment; filename=\"mix.opml\"");
        let body = response.text().await.unwrap();
        assert!(body.contains("type=\"track\""));
        assert!(body.contains("trackId=\"abcdefghijk\""));
        assert!(body.contains("url=\"https://example.com/audio.mp3\""));
        assert!(!body.contains("secret"));
        server.abort();
    }

    #[tokio::test]
    async fn local_playlist_import_reports_skipped_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let local_path = dir.path().join("song.mp3");
        std::fs::write(&local_path, b"audio").unwrap();
        let state = test_state_in_with_providers(
            dir.path(),
            Arc::new(MockMusicApi::default()),
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Local, ProviderId::Rss, ProviderId::Youtube],
        );
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();
        let opml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <opml version="2.0">
              <head><title>Imported Mix</title></head>
              <body>
                <outline text="Imported Mix">
                  <outline type="track" text="YouTube Song" provider="youtube" trackId="abcdefghijk" artist="Artist" album="Album" duration="3:24" url="https://example.com/song.mp3?token=hidden"/>
                  <outline type="track" text="Local Song" provider="local" trackId="{}" path="{}"/>
                  <outline type="track" text="Unknown Provider" provider="spotify" trackId="abc"/>
                  <outline type="track" text="Bad Track" provider="youtube" trackId="short"/>
                  <outline type="track" text="Missing Local" provider="local" trackId="{}" path="{}"/>
                </outline>
              </body>
            </opml>"#,
            "b".repeat(32),
            local_path.display(),
            "c".repeat(32),
            dir.path().join("missing.mp3").display(),
        );

        let response = client
            .post(format!("{base}/api/local-playlists/import"))
            .json(&OpmlImportRequest { opml })
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), reqwest::StatusCode::CREATED);
        let result: OpmlImportResult = response.json().await.unwrap();
        assert_eq!(result.imported, 2);
        assert_eq!(result.skipped.len(), 3);
        assert_eq!(result.skipped[0].reason, "unknown provider spotify");
        assert_eq!(result.skipped[1].reason, "unknown track youtube:short");
        assert_eq!(result.skipped[2].reason, "local file is missing");
        assert_eq!(result.playlist.playlist.name, "Imported Mix");
        assert_eq!(result.playlist.tracks.len(), 2);
        assert_eq!(result.playlist.tracks[0].provider, ProviderId::Youtube);
        assert_eq!(result.playlist.tracks[0].title, "YouTube Song");
        assert_eq!(result.playlist.tracks[1].provider, ProviderId::Local);
        assert!(result.playlist.tracks[1].cached);
        assert!(result.playlist.tracks[0].source.is_some());
        server.abort();
    }

    #[tokio::test]
    async fn local_playlist_import_rejects_dtds() {
        let (base, server) = start_server(test_state()).await;
        let response = reqwest::Client::new()
            .post(format!("{base}/api/local-playlists/import"))
            .json(&OpmlImportRequest {
                opml: r#"<!DOCTYPE opml [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><opml version="2.0"><body/></opml>"#.to_string(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "bad_request");
        server.abort();
    }

    #[tokio::test]
    async fn local_playlists_reject_invalid_input() {
        let (base, server) = start_server(test_state()).await;
        let client = reqwest::Client::new();

        let empty_name = client
            .post(format!("{base}/api/local-playlists"))
            .json(&LocalPlaylistNameRequest {
                name: "   ".to_string(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(empty_name.status(), reqwest::StatusCode::BAD_REQUEST);

        let created: serde_json::Value = client
            .post(format!("{base}/api/local-playlists"))
            .json(&LocalPlaylistNameRequest {
                name: "Mix".to_string(),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = created["id"].as_str().unwrap();

        let bad_track = client
            .post(format!("{base}/api/local-playlists/{id}/tracks"))
            .json(&AddLocalPlaylistTrackRequest {
                track: Track {
                    provider: ProviderId::Youtube,
                    track_id: "short".to_string(),
                    title: "Bad track".to_string(),
                    artist: String::new(),
                    album: String::new(),
                    duration: String::new(),
                    ..Default::default()
                },
            })
            .send()
            .await
            .unwrap();
        assert_eq!(bad_track.status(), reqwest::StatusCode::BAD_REQUEST);

        let bad_remove = client
            .post(format!("{base}/api/local-playlists/{id}/tracks/remove"))
            .json(&RemoveLocalPlaylistTrackRequest { index: 0 })
            .send()
            .await
            .unwrap();
        assert_eq!(bad_remove.status(), reqwest::StatusCode::BAD_REQUEST);

        let bad_reorder = client
            .post(format!("{base}/api/local-playlists/{id}/tracks/reorder"))
            .json(&ReorderLocalPlaylistTrackRequest { from: 0, to: 1 })
            .send()
            .await
            .unwrap();
        assert_eq!(bad_reorder.status(), reqwest::StatusCode::BAD_REQUEST);

        for response in [
            client
                .get(format!("{base}/api/local-playlists/missing"))
                .send()
                .await
                .unwrap(),
            client
                .put(format!("{base}/api/local-playlists/missing"))
                .json(&LocalPlaylistNameRequest {
                    name: "Name".to_string(),
                })
                .send()
                .await
                .unwrap(),
            client
                .delete(format!("{base}/api/local-playlists/missing"))
                .send()
                .await
                .unwrap(),
            client
                .post(format!("{base}/api/local-playlists/missing/play"))
                .send()
                .await
                .unwrap(),
        ] {
            assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
        }
        server.abort();
    }

    #[tokio::test]
    async fn playlist_mutations_forward_validated_requests() {
        let music = Arc::new(MockMusicApi::default());
        let (base, server) = start_server(test_state_with(music.clone())).await;
        let client = reqwest::Client::new();

        let created = client
            .post(format!("{base}/api/playlists"))
            .json(&serde_json::json!({
                "title": "  New Mix  ",
                "description": "  mix  ",
                "privacy": "unlisted"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), reqwest::StatusCode::CREATED);
        let created: serde_json::Value = created.json().await.unwrap();
        assert_eq!(created["id"], "VLnew");
        assert_eq!(created["name"], "New Mix");

        let renamed = client
            .patch(format!("{base}/api/playlists/VLnew"))
            .json(&UpdatePlaylistRequest {
                title: "  Renamed  ".to_string(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(renamed.status(), reqwest::StatusCode::OK);
        let renamed: serde_json::Value = renamed.json().await.unwrap();
        assert_eq!(renamed["name"], "Renamed");

        let deleted = client
            .delete(format!("{base}/api/playlists/VLnew"))
            .send()
            .await
            .unwrap();
        assert_eq!(deleted.status(), reqwest::StatusCode::OK);
        assert_eq!(
            deleted.json::<serde_json::Value>().await.unwrap()["ok"],
            true
        );

        let added = client
            .post(format!("{base}/api/playlists/VLnew/tracks"))
            .json(&AddPlaylistTracksRequest {
                provider: ProviderId::Youtube,
                track_ids: vec!["abcdefghijk".to_string()],
            })
            .send()
            .await
            .unwrap();
        assert_eq!(added.status(), reqwest::StatusCode::OK);
        assert_eq!(added.json::<Vec<Track>>().await.unwrap().len(), 1);

        let removed = client
            .post(format!("{base}/api/playlists/VLnew/tracks/remove"))
            .json(&RemovePlaylistTracksRequest { indices: vec![0] })
            .send()
            .await
            .unwrap();
        assert_eq!(removed.status(), reqwest::StatusCode::OK);

        let moved = client
            .post(format!("{base}/api/playlists/VLnew/tracks/move"))
            .json(&MovePlaylistTrackRequest { from: 0, to: 1 })
            .send()
            .await
            .unwrap();
        assert_eq!(moved.status(), reqwest::StatusCode::OK);

        let calls = music.edits.lock().unwrap().clone();
        assert!(calls.contains(&"create New Mix".to_string()));
        assert!(calls.contains(&"rename VLnew Renamed".to_string()));
        assert!(calls.contains(&"delete VLnew".to_string()));
        assert!(calls.contains(&"add VLnew abcdefghijk".to_string()));
        assert!(calls.contains(&"remove VLnew [0]".to_string()));
        assert!(calls.contains(&"move VLnew 0 1".to_string()));
        server.abort();
    }

    #[tokio::test]
    async fn like_route_sets_the_track_like_state() {
        let music = Arc::new(MockMusicApi::default());
        let state = test_state_with(music.clone());
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();

        let liked = client
            .put(format!("{base}/api/tracks/youtube/abcdefghijk/like"))
            .json(&SetTrackLikeRequest { liked: true })
            .send()
            .await
            .unwrap();
        assert_eq!(liked.status(), reqwest::StatusCode::OK);
        assert_eq!(liked.json::<serde_json::Value>().await.unwrap()["ok"], true);

        let unliked = client
            .put(format!("{base}/api/tracks/youtube/abcdefghijk/like"))
            .json(&SetTrackLikeRequest { liked: false })
            .send()
            .await
            .unwrap();
        assert_eq!(unliked.status(), reqwest::StatusCode::OK);

        let calls = music.edits.lock().unwrap().clone();
        assert!(calls.contains(&"like youtube:abcdefghijk true".to_string()));
        assert!(calls.contains(&"like youtube:abcdefghijk false".to_string()));

        let invalid = client
            .put(format!("{base}/api/tracks/youtube/short/like"))
            .json(&SetTrackLikeRequest { liked: true })
            .send()
            .await
            .unwrap();
        assert_eq!(invalid.status(), reqwest::StatusCode::BAD_REQUEST);

        let unsupported = client
            .put(format!(
                "{base}/api/tracks/rss/0123456789abcdef0123456789abcdef/like"
            ))
            .json(&SetTrackLikeRequest { liked: true })
            .send()
            .await
            .unwrap();
        assert_eq!(unsupported.status(), reqwest::StatusCode::BAD_REQUEST);
        server.abort();
    }

    #[tokio::test]
    async fn rejects_invalid_and_unavailable_covers() {
        let dir = tempfile::tempdir().unwrap();
        let covers = Arc::new(FakeCovers::new());
        let artwork = Arc::new(ArtworkCache::with_fetcher(
            dir.path().join("covers"),
            0,
            covers.clone(),
        ));
        let (base, server) = start_server(test_state_with_artwork(artwork)).await;
        let client = reqwest::Client::new();

        let invalid = client
            .get(format!("{base}/api/tracks/youtube/short/cover"))
            .send()
            .await
            .unwrap();
        assert_eq!(invalid.status(), reqwest::StatusCode::NOT_FOUND);
        let body: serde_json::Value = invalid.json().await.unwrap();
        assert_eq!(body["error"]["code"], "not_found");
        assert_eq!(covers.calls(), 0);

        let missing = client
            .get(format!("{base}/api/tracks/youtube/zzzzzzzzzzz/cover"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
        assert_eq!(covers.calls(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn playlist_mutations_reject_invalid_input() {
        let music = Arc::new(MockMusicApi::default());
        let (base, server) = start_server(test_state_with(music.clone())).await;
        let client = reqwest::Client::new();

        for body in [
            serde_json::json!({"title": "   "}),
            serde_json::json!({"title": "Bad <name>"}),
            serde_json::json!({"title": "x".repeat(151)}),
            serde_json::json!({"title": "ok", "description": "x".repeat(5001)}),
        ] {
            let response = client
                .post(format!("{base}/api/playlists"))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                reqwest::StatusCode::BAD_REQUEST,
                "{body}"
            );
        }

        let bad_video = client
            .post(format!("{base}/api/playlists/VL1/tracks"))
            .json(&AddPlaylistTracksRequest {
                provider: ProviderId::Youtube,
                track_ids: vec!["short".to_string()],
            })
            .send()
            .await
            .unwrap();
        assert_eq!(bad_video.status(), reqwest::StatusCode::BAD_REQUEST);

        let duplicate_video = client
            .post(format!("{base}/api/playlists/VL1/tracks"))
            .json(&AddPlaylistTracksRequest {
                provider: ProviderId::Youtube,
                track_ids: vec!["abcdefghijk".to_string(), "abcdefghijk".to_string()],
            })
            .send()
            .await
            .unwrap();
        assert_eq!(duplicate_video.status(), reqwest::StatusCode::BAD_REQUEST);

        let empty_remove = client
            .post(format!("{base}/api/playlists/VL1/tracks/remove"))
            .json(&RemovePlaylistTracksRequest { indices: vec![] })
            .send()
            .await
            .unwrap();
        assert_eq!(empty_remove.status(), reqwest::StatusCode::BAD_REQUEST);

        let duplicate_remove = client
            .post(format!("{base}/api/playlists/VL1/tracks/remove"))
            .json(&RemovePlaylistTracksRequest {
                indices: vec![0, 0],
            })
            .send()
            .await
            .unwrap();
        assert_eq!(duplicate_remove.status(), reqwest::StatusCode::BAD_REQUEST);

        let bad_id = client
            .patch(format!("{base}/api/playlists/bad!id"))
            .json(&UpdatePlaylistRequest {
                title: "ok".to_string(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(bad_id.status(), reqwest::StatusCode::BAD_REQUEST);

        assert!(music.edits.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn playlist_edit_upstream_failures_are_502() {
        let (base, server) = start_server(test_state_with(Arc::new(FailingMusicApi))).await;
        let response = reqwest::Client::new()
            .post(format!("{base}/api/playlists"))
            .json(&CreatePlaylistRequest {
                title: "Mix".to_string(),
                description: String::new(),
                privacy: Default::default(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "upstream_error");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("upstream unavailable")
        );
        server.abort();
    }

    #[tokio::test]
    async fn offline_switch_persists_and_cancels_downloads() {
        let downloads = Arc::new(MockDownloads::default());
        let state = test_state_with_downloads(Arc::new(MockMusicApi::default()), downloads.clone());
        let settings_path = state.settings.path().to_path_buf();
        let playback = state.playback.clone();
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();

        client
            .post(format!("{base}/api/queue"))
            .json(&QueueRequest {
                track: track("dQw4w9WgXcQ"),
                position: None,
            })
            .send()
            .await
            .unwrap();
        playback
            .lock()
            .await
            .set_download_status(
                &TrackKey::youtube("dQw4w9WgXcQ"),
                common_structs::MusicDownloadStatus::Downloading(10),
            )
            .await;

        let status: serde_json::Value = client
            .put(format!("{base}/api/offline"))
            .json(&OfflineRequest { enabled: true })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["offline"], true);
        assert!(downloads.stopped());
        assert!(downloads.resets() > 0);
        assert!(PlaybackSettingsStore::load(settings_path).offline());

        let queue: ApiQueue = client
            .get(format!("{base}/api/queue"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            queue.items[0].download,
            recvrd_api::DownloadStatus::NotDownloaded
        );

        let current: serde_json::Value = client
            .get(format!("{base}/api/offline"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(current["enabled"], true);

        let status: serde_json::Value = client
            .put(format!("{base}/api/offline"))
            .json(&OfflineRequest { enabled: false })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status["offline"], false);
        server.abort();
    }

    #[tokio::test]
    async fn offline_library_serves_cached_content_without_provider_calls() {
        let dir = tempfile::tempdir().unwrap();
        seed_podverse_cache(dir.path());
        let music = Arc::new(MockMusicApi {
            fail_playlists: Some("provider is down".to_string()),
            fail_playlist: Some("provider is down".to_string()),
            ..Default::default()
        });
        let state = test_state_in_with_providers(
            dir.path(),
            music,
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Rss, ProviderId::Podverse, ProviderId::Youtube],
        );
        state.settings.set_offline(true).unwrap();
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();

        let playlists: Vec<Playlist> = client
            .get(format!("{base}/api/playlists?provider=podverse"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(playlists.len(), 2);
        assert_eq!(playlists[0].id, "42");
        assert_eq!(playlists[0].item_count, Some(2));

        let detail: PlaylistDetail = client
            .get(format!("{base}/api/playlists/42?provider=podverse"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail.tracks.len(), 2);
        assert!(detail.tracks.iter().all(|track| track.cached));

        let found: SearchResults = client
            .get(format!("{base}/api/search?provider=podverse&q=alpha"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(found.tracks.len(), 1);
        assert_eq!(found.tracks[0].track_id, "1002");
        assert!(found.tracks[0].cached);

        let track: TrackDetail = client
            .get(format!("{base}/api/tracks/podverse/1002"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(track.track.track_id, "1002");
        assert!(track.track.cached);

        let missing = client
            .get(format!("{base}/api/playlists/999?provider=podverse"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), reqwest::StatusCode::CONFLICT);
        let body: serde_json::Value = missing.json().await.unwrap();
        assert_eq!(body["error"]["code"], "offline_unavailable");
        server.abort();
    }

    #[tokio::test]
    async fn offline_local_provider_keeps_library_search_and_playback() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("local-song.flac");
        std::fs::write(&audio, b"audio").unwrap();
        let local_id = "0123456789abcdef0123456789abcdef";
        let local = Track {
            provider: ProviderId::Local,
            track_id: local_id.to_string(),
            title: "Local Song".to_string(),
            artist: "Local Artist".to_string(),
            album: "Local Album".to_string(),
            duration: "0:03".to_string(),
            source: Some(Box::new(recvrd_api::TrackSource {
                url: format!("file://{}", audio.display()),
                mime: None,
                length: None,
                seekable: true,
                kind: recvrd_api::MediaKind::Audio,
            })),
            formats: Vec::new(),
            metadata: None,
            cached: true,
            liked: None,
        };
        let playlist = Playlist {
            id: "p1".to_string(),
            name: "Local files".to_string(),
            subtitle: dir.path().display().to_string(),
            ..Default::default()
        };
        let music = Arc::new(MockMusicApi {
            playlist_tracks: Some(vec![local.clone()]),
            playlist_detail: Some(Ok(PlaylistDetail {
                playlist: playlist.clone(),
                tracks: vec![local.clone()],
            })),
            track_detail: Some(Ok(TrackDetail {
                track: local.clone(),
                description: None,
            })),
            search: Some(SearchResults {
                tracks: vec![local.clone()],
                playlists: vec![playlist.clone()],
            }),
            ..Default::default()
        });
        let state = test_state_in_with_providers(
            dir.path(),
            music,
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Local, ProviderId::Rss, ProviderId::Youtube],
        );
        state.settings.set_offline(true).unwrap();
        state.playback.lock().await.set_offline(true).await.unwrap();
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();

        // The local provider keeps its own library instead of the empty
        // download-cache index.
        let playlists: Vec<Playlist> = client
            .get(format!("{base}/api/playlists?provider=local"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].id, "p1");

        let detail: PlaylistDetail = client
            .get(format!("{base}/api/playlists/p1?provider=local"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail.tracks.len(), 1);
        assert_eq!(detail.tracks[0].provider, ProviderId::Local);
        assert!(detail.tracks[0].cached);

        let found: SearchResults = client
            .get(format!("{base}/api/search?provider=local&q=local"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(found.tracks.len(), 1);
        assert_eq!(found.tracks[0].provider, ProviderId::Local);

        let track: TrackDetail = client
            .get(format!("{base}/api/tracks/local/{local_id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(track.track.provider, ProviderId::Local);
        assert!(track.track.cached);

        let stats: TrackStats = client
            .get(format!("{base}/api/tracks/local/{local_id}/stats"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(stats.track.provider, ProviderId::Local);

        let status: Status = client
            .post(format!("{base}/api/play/playlist"))
            .json(&PlayPlaylistRequest {
                playlist_id: "p1".to_string(),
                provider: ProviderId::Local,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status.playback.state, PlaybackState::Playing);
        assert_eq!(
            status.playback.current.as_ref().map(|track| track.provider),
            Some(ProviderId::Local)
        );
        server.abort();
    }

    #[tokio::test]
    async fn offline_rejects_uncached_playback_and_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state_in_with_providers(
            dir.path(),
            Arc::new(MockMusicApi::default()),
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Rss, ProviderId::Podverse, ProviderId::Youtube],
        );
        state.settings.set_offline(true).unwrap();
        state.playback.lock().await.set_offline(true).await.unwrap();
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();

        let play = client
            .post(format!("{base}/api/play/track"))
            .json(&PlayTrackRequest {
                track: track("dQw4w9WgXcQ"),
                play: None,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(play.status(), reqwest::StatusCode::CONFLICT);
        let body: serde_json::Value = play.json().await.unwrap();
        assert_eq!(body["error"]["code"], "offline_unavailable");

        for path in ["/api/downloads/retry", "/api/rss/feeds/refresh"] {
            let response = client
                .post(format!("{base}{path}"))
                .json(&serde_json::json!({
                    "provider": "youtube",
                    "track_id": "dQw4w9WgXcQ"
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::CONFLICT, "{path}");
        }
        server.abort();
    }

    #[test]
    fn playlist_failures_map_to_http_statuses() {
        let invalid = playlist_failure(PlaylistEditError::Invalid("bad".to_string()));
        assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
        assert_eq!(invalid.error.code, "bad_request");

        let expired = playlist_failure(PlaylistEditError::AuthExpired("expired".to_string()));
        assert_eq!(expired.status, StatusCode::UNAUTHORIZED);
        assert_eq!(expired.error.code, "auth_expired");

        let upstream = playlist_failure(PlaylistEditError::Upstream("down".to_string()));
        assert_eq!(upstream.status, StatusCode::BAD_GATEWAY);
        assert_eq!(upstream.error.code, "upstream_error");
    }

    #[tokio::test]
    async fn missing_playlist_is_404() {
        let (base, server) = start_server(test_state()).await;
        let response = reqwest::Client::new()
            .get(format!("{base}/api/playlists/missing"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
        server.abort();
    }

    fn formatted_media_track(provider: ProviderId, id: &str) -> Track {
        let audio = recvrd_api::MediaFormat {
            id: "audio".to_string(),
            label: "Audio (MP3)".to_string(),
            source: recvrd_api::TrackSource {
                url: "https://example.com/audio.mp3".to_string(),
                mime: Some("audio/mpeg".to_string()),
                length: Some(1024),
                seekable: true,
                kind: recvrd_api::MediaKind::Audio,
            },
            bitrate: None,
            height: None,
            codecs: None,
        };
        let video = recvrd_api::MediaFormat {
            id: "video-1080p".to_string(),
            label: "Full HD Video".to_string(),
            source: recvrd_api::TrackSource {
                url: "https://example.com/video.mp4".to_string(),
                mime: Some("video/mp4".to_string()),
                length: Some(4096),
                seekable: true,
                kind: recvrd_api::MediaKind::Video,
            },
            bitrate: Some(2_190_000),
            height: Some(1080),
            codecs: Some("avc1.640028,mp4a.40.2".to_string()),
        };
        Track {
            provider,
            track_id: id.to_string(),
            title: "Episode".to_string(),
            artist: "Host".to_string(),
            album: "Show".to_string(),
            duration: "3:00".to_string(),
            source: Some(Box::new(audio.source.clone())),
            formats: vec![audio, video],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn media_route_serves_cached_video_with_range() {
        let dir = tempfile::tempdir().unwrap();
        let track = formatted_media_track(ProviderId::Podverse, "1001");
        write_cache_file(
            &dir.path().join("downloads/podverse/1001.mp4"),
            b"0123456789",
        );
        write_cache_file(
            &dir.path().join("downloads/podverse/1001.json"),
            serde_json::to_string(&core_track(track.clone()))
                .unwrap()
                .as_bytes(),
        );
        let state = test_state_in_with_providers(
            dir.path(),
            failing_music(),
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Podverse],
        );
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();
        let url = format!("{base}/api/tracks/podverse/1001/media?format=video-1080p");

        let partial = client
            .get(&url)
            .header("range", "bytes=2-5")
            .send()
            .await
            .unwrap();
        assert_eq!(partial.status(), reqwest::StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            partial.headers().get("content-range").unwrap(),
            "bytes 2-5/10"
        );
        assert_eq!(partial.headers().get("accept-ranges").unwrap(), "bytes");
        assert_eq!(partial.headers().get("content-length").unwrap(), "4");
        assert_eq!(partial.headers().get("content-type").unwrap(), "video/mp4");
        assert_eq!(partial.bytes().await.unwrap(), "2345");

        let full = client.get(&url).send().await.unwrap();
        assert_eq!(full.status(), reqwest::StatusCode::OK);
        assert_eq!(full.headers().get("content-type").unwrap(), "video/mp4");
        assert_eq!(full.bytes().await.unwrap(), "0123456789");

        let invalid = client
            .get(&url)
            .header("range", "bytes=99-100")
            .send()
            .await
            .unwrap();
        assert_eq!(invalid.status(), reqwest::StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            invalid.headers().get("content-range").unwrap(),
            "bytes */10"
        );

        let unknown = client
            .get(format!(
                "{base}/api/tracks/podverse/1001/media?format=missing"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(unknown.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: serde_json::Value = unknown.json().await.unwrap();
        assert_eq!(body["error"]["code"], "bad_request");
        server.abort();
    }

    #[tokio::test]
    async fn media_route_redirects_remote_video_and_respects_offline() {
        let dir = tempfile::tempdir().unwrap();
        let track = formatted_media_track(ProviderId::Podverse, "1002");
        let music = Arc::new(MockMusicApi {
            track_detail: Some(Ok(TrackDetail {
                track,
                description: None,
            })),
            ..Default::default()
        });
        let state = test_state_in_with_providers(
            dir.path(),
            music,
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Podverse],
        );
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let url = format!("{base}/api/tracks/podverse/1002/media?format=video-1080p");

        let response = client.get(&url).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        assert_eq!(
            response.headers().get("location").unwrap(),
            "https://example.com/video.mp4"
        );
        server.abort();

        let dir = tempfile::tempdir().unwrap();
        let music = Arc::new(MockMusicApi {
            track_detail: Some(Ok(TrackDetail {
                track: formatted_media_track(ProviderId::Podverse, "1002"),
                description: None,
            })),
            ..Default::default()
        });
        let state = test_state_in_with_providers(
            dir.path(),
            music,
            Arc::new(MockDownloads::default()),
            vec![ProviderId::Podverse],
        );
        state.settings.set_offline(true).unwrap();
        let (base, server) = start_server(state).await;
        let response = reqwest::Client::new()
            .get(format!(
                "{base}/api/tracks/podverse/1002/media?format=video-1080p"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "offline_unavailable");
        server.abort();
    }

    #[tokio::test]
    async fn cache_media_queues_the_selected_video_format() {
        let dir = tempfile::tempdir().unwrap();
        let downloads = Arc::new(MockDownloads::default());
        let music = Arc::new(MockMusicApi {
            track_detail: Some(Ok(TrackDetail {
                track: formatted_media_track(ProviderId::Podverse, "1002"),
                description: None,
            })),
            ..Default::default()
        });
        let state = test_state_in_with_providers(
            dir.path(),
            music,
            downloads.clone(),
            vec![ProviderId::Podverse, ProviderId::Local],
        );
        let (base, server) = start_server(state).await;
        let client = reqwest::Client::new();
        let response = client
            .post(format!(
                "{base}/api/tracks/podverse/1002/cache?format=video-1080p"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        {
            let queued = downloads.queued_tracks.lock().unwrap();
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0].track_id, "1002");
            let source = queued[0].source.as_deref().unwrap();
            assert_eq!(source.url, "https://example.com/video.mp4");
            assert_eq!(source.kind, recvrd_api::MediaKind::Video);
            assert_eq!(queued[0].formats.len(), 2);
        }

        let unknown = client
            .post(format!(
                "{base}/api/tracks/podverse/1002/cache?format=missing"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(unknown.status(), reqwest::StatusCode::BAD_REQUEST);

        let local = client
            .post(format!(
                "{base}/api/tracks/local/0123456789abcdef0123456789abcdef/cache"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(local.status(), reqwest::StatusCode::BAD_REQUEST);
        server.abort();
    }
}
